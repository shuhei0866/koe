use anyhow::{Context, Result};
use std::sync::mpsc;
use std::time::Duration;
use tokio::task::JoinHandle;

use crate::ipc;
use crate::{
    ai, audio, config, context, corrections, dbus, dictionary, history::History, hotkey, input,
    meeting, memory, recognition, sound, vad,
};
use std::sync::Arc;

#[cfg(feature = "gui")]
mod indicator_bridge {
    use crate::ui::indicator::IndicatorWindow;

    pub enum IndicatorMsg {
        StateChanged(String),
        AudioLevel(f32),
        Shutdown,
    }

    /// Spawn a dedicated GTK thread for the indicator window.
    ///
    /// Returns a Sender to communicate with the GTK thread, or None if
    /// the indicator is disabled or GTK init fails.
    pub fn start_indicator_thread(enabled: bool) -> Option<async_channel::Sender<IndicatorMsg>> {
        if !enabled {
            return None;
        }
        // GNOME has no layer-shell protocol for a non-activating overlay.
        // A normal Wayland toplevel can take focus from the intended input.
        if crate::portal::is_wayland() {
            let is_gnome = std::env::var("XDG_CURRENT_DESKTOP")
                .map(|d| d.split(':').any(|s| s.eq_ignore_ascii_case("GNOME")))
                .unwrap_or(false);
            if is_gnome {
                tracing::info!(
                    "Wayland: GTK indicator disabled to preserve input focus; use the GNOME Shell extension in gnome-extension/ for an overlay"
                );
            } else {
                tracing::info!(
                    "Wayland: GTK indicator disabled to preserve input focus; no on-screen indicator is available on this desktop"
                );
            }
            return None;
        }
        let (tx, rx) = async_channel::bounded::<IndicatorMsg>(64);
        std::thread::Builder::new()
            .name("indicator-gtk".into())
            .spawn(move || {
                if gtk4::init().is_err() {
                    tracing::warn!("GTK init failed for indicator thread");
                    return;
                }
                tracing::info!("Indicator thread started");
                let ctx = gtk4::glib::MainContext::default();
                let main_loop = gtk4::glib::MainLoop::new(None, false);
                let main_loop_clone = main_loop.clone();
                let indicator = IndicatorWindow::new();
                ctx.spawn_local(async move {
                    tracing::debug!("Indicator receiver loop started");
                    while let Ok(msg) = rx.recv().await {
                        match msg {
                            IndicatorMsg::StateChanged(state) => {
                                tracing::debug!("Indicator: state → {}", state);
                                indicator.show_state(&state);
                            }
                            IndicatorMsg::AudioLevel(level) => {
                                indicator.update_audio_level(level);
                            }
                            IndicatorMsg::Shutdown => {
                                main_loop_clone.quit();
                                break;
                            }
                        }
                    }
                });
                main_loop.run();
            })
            .ok()?;
        Some(tx)
    }
}

/// Application state machine.
#[derive(Debug, Clone, PartialEq)]
pub enum AppState {
    Idle,
    Recording,
    Processing,
    Typing,
    MeetingRecording,
}

impl std::fmt::Display for AppState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AppState::Idle => write!(f, "Idle"),
            AppState::Recording => write!(f, "Recording"),
            AppState::Processing => write!(f, "Processing"),
            AppState::Typing => write!(f, "Typing"),
            AppState::MeetingRecording => write!(f, "MeetingRecording"),
        }
    }
}

/// Load the VAD model. On failure, log and continue without VAD so a missing
/// model never stops voice input.
fn load_vad(config: &config::VadConfig) -> Option<Arc<vad::VoiceActivityDetector>> {
    match vad::VoiceActivityDetector::new(config) {
        Ok(Some(detector)) => Some(Arc::new(detector)),
        Ok(None) => {
            tracing::info!("VAD disabled");
            None
        }
        Err(e) => {
            tracing::warn!("VAD unavailable, transcribing whole recordings: {:#}", e);
            None
        }
    }
}

/// Live transcripts cover at most this much of the end of the recording, so
/// each pass stays short on long recordings. The overlay shows the tail anyway.
const LIVE_MAX_SECS: usize = 25;

/// Lower bound for `[live] interval_ms`, so the GPU is not busy the whole
/// recording.
const LIVE_MIN_INTERVAL_MS: u64 = 200;

/// Recordings shorter than this are not live-transcribed yet.
const LIVE_MIN_SECS: f32 = 1.0;

/// Background task that repeatedly transcribes the recording in progress and
/// sends the text to the overlay as `LiveTranscript` D-Bus signals.
struct LiveTranscriptTask {
    stop: Arc<std::sync::atomic::AtomicBool>,
    /// Wakes the task from its pause so stopping does not wait for it.
    wake: Arc<tokio::sync::Notify>,
    handle: JoinHandle<()>,
}

impl LiveTranscriptTask {
    fn spawn(
        audio: audio::LiveAudio,
        recognizer: Arc<dyn recognition::SpeechRecognizer>,
        detector: Option<Arc<vad::VoiceActivityDetector>>,
        emitter: dbus::DbusEmitter,
        interval: Duration,
        ignore_leading_ms: u32,
    ) -> Self {
        use std::sync::atomic::Ordering;
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let wake = Arc::new(tokio::sync::Notify::new());
        let wake_rx = Arc::clone(&wake);
        let handle = tokio::spawn(async move {
            let mut last = String::new();
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(interval) => {}
                    _ = wake_rx.notified() => {}
                }
                if stop_flag.load(Ordering::Relaxed) {
                    break;
                }
                // Bound by recording time (before VAD), so a long pause does
                // not bring back speech from minutes ago.
                let snapshot = audio.snapshot_tail(LIVE_MAX_SECS);
                let secs = snapshot.samples.len() as f32 / snapshot.sample_rate.max(1) as f32;
                if secs < LIVE_MIN_SECS {
                    continue;
                }
                let speech = match &detector {
                    Some(d) => {
                        let d = Arc::clone(d);
                        match tokio::task::spawn_blocking(move || {
                            d.extract_speech(&snapshot, ignore_leading_ms)
                        })
                        .await
                        {
                            Ok(Ok(speech)) => speech,
                            _ => continue,
                        }
                    }
                    None => snapshot,
                };
                if speech.samples.is_empty() || stop_flag.load(Ordering::Relaxed) {
                    continue;
                }
                match recognizer.transcribe(&speech).await {
                    // Skip punctuation-only output (e.g. "、" from a short noise).
                    Ok(text) if text != last && has_words(&text) => {
                        emitter.emit_live_transcript(&text).await;
                        last = text;
                    }
                    Ok(_) => {}
                    Err(e) => tracing::debug!("Live transcription failed: {:#}", e),
                }
            }
        });
        Self { stop, wake, handle }
    }

    /// Ask the task to stop and wait for an in-flight transcription to end.
    async fn stop(self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        self.wake.notify_one();
        let started = std::time::Instant::now();
        if tokio::time::timeout(Duration::from_secs(3), self.handle)
            .await
            .is_err()
        {
            tracing::warn!("Live transcription did not stop within 3s");
        }
        tracing::info!("Live transcription stopped in {:?}", started.elapsed());
    }
}

/// Whether `text` contains any letter or digit (kana and kanji count).
fn has_words(text: &str) -> bool {
    text.chars().any(char::is_alphanumeric)
}

/// How long the start cue (`message-new-instant`, about 0.43 s) can be heard
/// by the microphone after recording starts. Short sounds that end within this
/// window are dropped by VAD so the cue is not transcribed.
const START_CUE_GUARD_MS: u32 = 600;

/// Drop silence from the recording. If VAD fails, keep the original audio.
async fn keep_speech(
    detector: &Arc<vad::VoiceActivityDetector>,
    audio_data: audio::AudioData,
    start_cue_played: bool,
) -> audio::AudioData {
    if audio_data.samples.is_empty() {
        return audio_data;
    }
    let detector = Arc::clone(detector);
    let original_secs = audio_data.samples.len() as f32 / audio_data.sample_rate as f32;
    let ignore_leading_ms = if start_cue_played {
        START_CUE_GUARD_MS
    } else {
        0
    };
    let result = tokio::task::spawn_blocking(move || {
        let speech = detector.extract_speech(&audio_data, ignore_leading_ms);
        (audio_data, speech)
    })
    .await;

    match result {
        Ok((_, Ok(speech))) => {
            let speech_secs = speech.samples.len() as f32 / speech.sample_rate as f32;
            if speech.samples.is_empty() {
                tracing::info!("VAD: no speech in {:.1}s recording", original_secs);
            } else {
                tracing::info!(
                    "VAD: kept {:.1}s of speech from {:.1}s recording",
                    speech_secs,
                    original_secs
                );
            }
            speech
        }
        Ok((audio_data, Err(e))) => {
            tracing::warn!("VAD failed, using the whole recording: {:#}", e);
            audio_data
        }
        Err(e) => {
            tracing::error!("VAD task panicked: {}", e);
            audio::AudioData {
                samples: Vec::new(),
                sample_rate: 16_000,
            }
        }
    }
}

/// Notify D-Bus, tray icon, and indicator window of a state change.
/// The focused app reported by the GNOME Shell extension, used on Wayland to
/// choose the paste shortcut. None without D-Bus or before the first report.
async fn wayland_focused_app(dbus_emitter: &Option<dbus::DbusEmitter>) -> Option<String> {
    match dbus_emitter {
        Some(emitter) if crate::portal::is_wayland() => emitter.focused_app().await,
        _ => None,
    }
}

async fn notify_state_change(
    state: &AppState,
    dbus_emitter: &Option<dbus::DbusEmitter>,
    #[cfg(feature = "gui")] tray_handle: &Option<ksni::Handle<crate::ui::tray::KoeTray>>,
    #[cfg(feature = "gui")] indicator_tx: &Option<
        async_channel::Sender<indicator_bridge::IndicatorMsg>,
    >,
) {
    if let Some(ref emitter) = dbus_emitter {
        emitter.emit_state_changed(&state.to_string()).await;
    }
    #[cfg(feature = "gui")]
    if let Some(ref handle) = tray_handle {
        crate::ui::tray::update_tray_icon(handle, &state.to_string()).await;
    }
    #[cfg(feature = "gui")]
    if let Some(ref tx) = indicator_tx {
        let _ = tx.try_send(indicator_bridge::IndicatorMsg::StateChanged(
            state.to_string(),
        ));
    }
}

pub(crate) struct FinalTranscript {
    pub text: String,
    pub learnings: Vec<ai::Learning>,
    pub fallback: Option<anyhow::Error>,
}

fn chatgpt_processing_permission(
    saved: anyhow::Result<config::Config>,
    active_recognizer: &config::RecognitionEngine,
) -> Result<(), ai::chatgpt::Problem> {
    use ai::chatgpt::Problem;
    let saved = saved.map_err(|_| Problem::SettingsChanged)?;
    if saved.ai.engine != config::AiEngine::Chatgpt {
        return Err(Problem::SettingsChanged);
    }
    if matches!(
        saved.recognition.engine,
        config::RecognitionEngine::WhisperLocal
    ) && matches!(active_recognizer, config::RecognitionEngine::WhisperLocal)
    {
        Ok(())
    } else {
        Err(Problem::LocalWhisperRequired)
    }
}

pub(crate) async fn format_transcript(
    raw: &str,
    processor: &dyn ai::TextProcessor,
    window: &context::WindowContext,
    dictionary: &dictionary::Dictionary,
    memory: &str,
    permission: Result<(), ai::chatgpt::Problem>,
) -> FinalTranscript {
    let corrected = dictionary.apply_terms(raw);
    let result = match permission {
        Ok(()) => {
            processor
                .process(&corrected, window, dictionary, memory)
                .await
        }
        Err(problem) => Err(problem.into()),
    };
    match result {
        Ok(result) => FinalTranscript {
            text: result.text,
            learnings: result.learnings,
            fallback: None,
        },
        Err(error) => FinalTranscript {
            text: corrected,
            learnings: Vec::new(),
            fallback: Some(error),
        },
    }
}

impl FinalTranscript {
    /// The text split at its corrected words, or None when there are none.
    /// Call this before the learnings are added to `memory`; `remembers` tells
    /// whether they will be.
    fn corrections(
        &self,
        raw: &str,
        dictionary: &dictionary::Dictionary,
        memory: &memory::Memory,
        remembers: bool,
    ) -> Option<Vec<corrections::Segment>> {
        let known = dictionary
            .terms
            .iter()
            .chain(&memory.terms)
            .map(|(from, to)| (from.as_str(), to.as_str()));
        let learned = self.learnings.iter().filter_map(|learning| match learning {
            ai::Learning::Term { from, to } => Some((from.as_str(), to.as_str())),
            ai::Learning::Context { .. } => None,
        });
        if remembers {
            corrections::find(raw, &self.text, known, learned)
        } else {
            corrections::find(raw, &self.text, known.chain(learned), [])
        }
    }

    pub(crate) async fn paste(
        &self,
        window: Option<&str>,
        focused_app: Option<&str>,
        options: &config::InputConfig,
        allow_direct_type: bool,
    ) -> Result<()> {
        match input::paste_text(&self.text, window, focused_app, options).await {
            Err(_)
                if self.fallback.is_none() && allow_direct_type && !crate::portal::is_wayland() =>
            {
                input::type_text(&self.text).await
            }
            result => result,
        }
    }
}

pub async fn run_daemon(mut config: config::Config, cli_no_context: bool) -> Result<()> {
    // Load memory (auto-learned data)
    let memory_dir = config.memory_dir();
    let mut mem = if config.memory.enabled {
        memory::Memory::load(&memory_dir, config.limits.max_file_size_bytes as u64)
            .context("loading memory")?
    } else {
        memory::Memory::default()
    };
    tracing::info!(
        "Memory loaded: {} terms, {} context sections",
        mem.terms.len(),
        mem.context.sections.len()
    );

    // Load history (transcription log)
    let mut history: Option<History> = if config.history.enabled {
        match History::load(
            &config.history_dir(),
            config.history.max_entries,
            config.limits.max_file_size_bytes as u64,
        ) {
            Ok(h) => {
                tracing::info!("History loaded: {} entries", h.entries.len());
                Some(h)
            }
            Err(e) => {
                tracing::warn!("Failed to load history (non-fatal): {}", e);
                None
            }
        }
    } else {
        tracing::info!("History disabled");
        None
    };

    // Load dictionaries
    let dict_paths = config.dictionary_paths();
    let mut dictionary =
        dictionary::Dictionary::load(&dict_paths, config.limits.max_file_size_bytes as u64)
            .context("loading dictionaries")?;

    // Initialize speech recognizer
    let mut recognizer =
        recognition::create_recognizer(&config.recognition).context("creating recognizer")?;
    let mut recognition_engine = config.recognition.engine.clone();
    tracing::info!("Speech recognizer ready: {:?}", recognition_engine);

    // Initialize voice activity detection (optional; falls back to no VAD)
    let mut vad = load_vad(&config.vad);

    // Initialize AI processor
    // Without an API key Koe still types what was recognized. The key may also
    // become readable later (keyring unlocked, key added), so retry after each
    // input. The keyring can wait for the user, so never look it up in the loop.
    let mut ai_retry: Option<std::thread::JoinHandle<Result<Box<dyn ai::TextProcessor>>>> = None;
    let (mut processor, mut ai_ready): (Box<dyn ai::TextProcessor>, bool) =
        match ai::create_processor(&config.ai, config.limits.max_api_response_bytes) {
            Ok(processor) => {
                tracing::info!("AI processor ready: {:?}", config.ai.engine);
                (processor, true)
            }
            Err(e) => {
                tracing::warn!("AI formatting is off until it is set up: {:#}", e);
                (Box::new(ai::Unconfigured(format!("{e:#}"))), false)
            }
        };
    let mut processing_engine = config.ai.engine.clone();

    // Initialize audio recorder
    let mut recorder = audio::AudioRecorder::new().context("creating audio recorder")?;
    let rms_rx = recorder.rms_receiver();

    // Create shutdown channel
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

    // Spawn signal handler (SIGTERM + SIGINT)
    {
        let shutdown_tx = shutdown_tx.clone();
        tokio::spawn(async move {
            let mut sigterm =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("failed to register SIGTERM handler");

            tokio::select! {
                _ = sigterm.recv() => {
                    tracing::info!("Received SIGTERM, shutting down...");
                }
                result = tokio::signal::ctrl_c() => {
                    if let Err(e) = result {
                        tracing::error!("Failed to listen for SIGINT: {}", e);
                        return;
                    }
                    tracing::info!("Received SIGINT, shutting down...");
                }
            }

            let _ = shutdown_tx.send(true);
        });
    }

    // Start IPC server
    let (ipc_tx, ipc_rx) =
        ipc::server::start(shutdown_rx.clone(), config.limits.max_ipc_message_bytes)
            .await
            .context("starting IPC server")?;

    // Start hotkey listener
    let hotkey_rx = hotkey::start_hotkey_listener(config.hotkey.mode.clone(), &config.hotkey.key)
        .context("starting hotkey listener")?;

    // Initialize D-Bus emitter for state notifications
    let dbus_emitter = match dbus::DbusEmitter::new(Some(ipc_tx)).await {
        Ok(emitter) => {
            tracing::info!("D-Bus emitter ready");
            Some(emitter)
        }
        Err(e) => {
            tracing::warn!("D-Bus emitter unavailable (non-fatal): {}", e);
            None
        }
    };

    // Start system tray (if gui feature enabled)
    #[cfg(feature = "gui")]
    let tray_handle = {
        match crate::ui::tray::start_tray(shutdown_tx.clone()).await {
            Ok(handle) => {
                tracing::info!("System tray started");
                Some(handle)
            }
            Err(e) => {
                tracing::error!("Failed to start system tray: {}", e);
                None
            }
        }
    };
    #[cfg(not(feature = "gui"))]
    let _tray_handle: Option<()> = None;

    // Start indicator window thread (if gui feature enabled)
    #[cfg(feature = "gui")]
    let indicator_tx = indicator_bridge::start_indicator_thread(config.feedback.indicator_enabled);

    // Audio level forwarding task handle (active only during Recording)
    let mut audio_level_handle: Option<JoinHandle<()>> = None;
    let mut live_task: Option<LiveTranscriptTask> = None;
    let mut active_window_id: Option<String> = None;

    // Set initial Whisper hint from memory
    if config.memory.enabled && !mem.terms.is_empty() {
        let hint = mem.format_for_whisper_hint();
        recognizer.set_prompt_hint(&hint);
        tracing::info!("Whisper hint set: {} terms", mem.terms.len());
    }

    if crate::portal::is_wayland() {
        tracing::info!("Daemon running; waiting for Wayland shortcut authorization");
    } else {
        tracing::info!(
            "Ready! Press {} to start/stop recording (mode: {:?})",
            config.hotkey.key,
            config.hotkey.mode
        );
    }

    let mut state = AppState::Idle;
    let mut meeting_session: Option<meeting::MeetingSession> = None;
    let mut meeting_auto_started = false;
    let mut meeting_detector = meeting::detector::MeetingDetector::new(
        config.meeting.watch_apps.clone(),
        std::process::id(),
        config.meeting.detect_debounce_sec,
        config.meeting.end_grace_sec,
    );
    let (notif_action_tx, mut notif_action_rx) =
        tokio::sync::mpsc::unbounded_channel::<dbus::MeetingNotificationAction>();

    // Background PipeWire poller feeding running input streams into MeetingDetector.
    let (pw_poll_tx, mut pw_poll_rx) =
        tokio::sync::mpsc::channel::<Vec<meeting::detector::DetectedStream>>(4);
    {
        let mut poll_shutdown_rx = shutdown_rx.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(3));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = poll_shutdown_rx.changed() => {
                        if *poll_shutdown_rx.borrow() {
                            break;
                        }
                    }
                    _ = interval.tick() => {
                        match meeting::detector::poll_running_input_streams().await {
                            Ok(streams) => {
                                let _ = pw_poll_tx.try_send(streams);
                            }
                            Err(e) => {
                                tracing::debug!("pw-dump poll failed: {:#}", e);
                            }
                        }
                    }
                }
            }
        });
    }
    let mut last_consolidation_entry_count: usize = 0;
    let mut last_chatgpt_problem = None;
    let mut reload_pending = false;

    // Main event loop
    loop {
        // Check for shutdown signal (from SIGTERM/SIGINT/tray).
        // Worst-case latency is ~100ms (hotkey recv_timeout below).
        if *shutdown_rx.borrow() {
            tracing::info!("Shutdown signal received, exiting main loop");
            break;
        }

        let hotkey_event = hotkey_rx.recv_timeout(Duration::from_millis(100));
        if state == AppState::MeetingRecording {
            if let Some(reason) = meeting_session
                .as_ref()
                .and_then(|s| s.unexpected_capture_failure())
            {
                tracing::error!("Meeting capture exited unexpectedly: {}", reason);
                if let Some(session) = meeting_session.take() {
                    let res = session.stop().await;
                    meeting_auto_started = false;
                    meeting_detector.reset();
                    state = AppState::Idle;
                    notify_state_change(
                        &state,
                        &dbus_emitter,
                        #[cfg(feature = "gui")]
                        &tray_handle,
                        #[cfg(feature = "gui")]
                        &indicator_tx,
                    )
                    .await;
                    let saved_path = res.as_ref().ok().map(|s| s.markdown_path.as_path());
                    if let Some(ref emitter) = dbus_emitter {
                        emitter.notify_meeting_error(&reason, saved_path);
                    }
                }
            }
        }

        // Process user clicks on meeting detection desktop notifications.
        while let Ok(action) = notif_action_rx.try_recv() {
            match action {
                dbus::MeetingNotificationAction::Start { source_app } => {
                    if !meeting_detector.is_tracking(&source_app) {
                        tracing::info!(
                            "Ignoring stale meeting Start notification for {} (stream already ended)",
                            source_app
                        );
                    } else if config.meeting.enabled
                        && state == AppState::Idle
                        && meeting_session.is_none()
                    {
                        match meeting::MeetingSession::start(
                            &config,
                            Arc::clone(&recognizer),
                            vad.clone(),
                            dictionary.clone(),
                            None,
                            Some(source_app.clone()),
                        ) {
                            Ok(session) => {
                                let title = session.title.clone();
                                meeting_session = Some(session);
                                meeting_auto_started = true;
                                state = AppState::MeetingRecording;
                                notify_state_change(
                                    &state,
                                    &dbus_emitter,
                                    #[cfg(feature = "gui")]
                                    &tray_handle,
                                    #[cfg(feature = "gui")]
                                    &indicator_tx,
                                )
                                .await;
                                if let Some(ref emitter) = dbus_emitter {
                                    emitter.notify_meeting_started(&title);
                                }
                            }
                            Err(e) => {
                                tracing::error!(
                                    "Failed to start meeting from notification: {:#}",
                                    e
                                );
                                meeting_detector
                                    .mark_dismissed(&source_app, std::time::Instant::now());
                                if let Some(ref emitter) = dbus_emitter {
                                    emitter.notify_meeting_error(&format!("{:#}", e), None);
                                }
                            }
                        }
                    }
                }
                dbus::MeetingNotificationAction::Dismiss { source_app } => {
                    tracing::info!("Meeting notification dismissed for {}", source_app);
                    meeting_detector.mark_dismissed(&source_app, std::time::Instant::now());
                }
            }
        }

        // Advance PipeWire meeting detector on latest polled stream snapshot.
        let mut latest_streams = None;
        while let Ok(streams) = pw_poll_rx.try_recv() {
            latest_streams = Some(streams);
        }
        if let Some(streams) = latest_streams {
            if config.meeting.enabled && config.meeting.auto_detect {
                let is_auto_rec = state == AppState::MeetingRecording && meeting_auto_started;
                let can_notify =
                    state == AppState::Idle && meeting_session.is_none() && dbus_emitter.is_some();
                if let Some(event) = meeting_detector.tick(
                    &streams,
                    std::time::Instant::now(),
                    is_auto_rec,
                    can_notify,
                ) {
                    match event {
                        meeting::detector::DetectorEvent::MeetingDetected { source_app } => {
                            if state == AppState::Idle && meeting_session.is_none() {
                                tracing::info!(
                                    "Detected active meeting stream from {}; prompting user",
                                    source_app
                                );
                                if let Some(ref emitter) = dbus_emitter {
                                    emitter.notify_meeting_detected(
                                        source_app,
                                        notif_action_tx.clone(),
                                    );
                                }
                            }
                        }
                        meeting::detector::DetectorEvent::MeetingEnded { source_app } => {
                            if is_auto_rec {
                                tracing::info!(
                                    "Meeting stream ended for {}; finalizing transcript",
                                    source_app
                                );
                                if let Some(session) = meeting_session.take() {
                                    let res = session.stop().await;
                                    meeting_auto_started = false;
                                    state = AppState::Idle;
                                    notify_state_change(
                                        &state,
                                        &dbus_emitter,
                                        #[cfg(feature = "gui")]
                                        &tray_handle,
                                        #[cfg(feature = "gui")]
                                        &indicator_tx,
                                    )
                                    .await;
                                    match res {
                                        Ok(saved) => {
                                            if let Some(ref emitter) = dbus_emitter {
                                                emitter.notify_meeting_saved(
                                                    &saved.markdown_path,
                                                    saved.segment_count,
                                                );
                                            }
                                        }
                                        Err(e) => {
                                            tracing::error!(
                                                "Failed to save auto-ended meeting: {:#}",
                                                e
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        while let Ok(envelope) = ipc_rx.try_recv() {
            let ipc::IpcEnvelope { request, reply } = envelope;
            if reply.is_closed() {
                tracing::warn!(
                    "Skipping expired IPC request {:?} (client already timed out)",
                    request
                );
                continue;
            }
            match request {
                ipc::IpcRequest::GetStatus => {
                    tracing::info!("IPC: GetStatus request (state={})", state);
                    let _ = reply.send(ipc::IpcResponse::Status {
                        state: state.to_string(),
                        is_recording: matches!(
                            state,
                            AppState::Recording | AppState::MeetingRecording
                        ),
                    });
                }
                ipc::IpcRequest::ReloadConfig => {
                    reload_pending = true;
                    let _ = reply.send(ipc::IpcResponse::Ok);
                }
                ipc::IpcRequest::Shutdown => {
                    tracing::info!("IPC: Shutdown request received");
                    let _ = reply.send(ipc::IpcResponse::Ok);
                    let _ = shutdown_tx.send(true);
                    break;
                }
                ipc::IpcRequest::MeetingStart { title, source_app } => {
                    if !config.meeting.enabled {
                        let _ = reply.send(ipc::IpcResponse::Error {
                            message: "meeting recording is disabled in config.toml".to_string(),
                        });
                    } else if state != AppState::Idle || meeting_session.is_some() {
                        let _ = reply.send(ipc::IpcResponse::Error {
                            message: format!(
                                "cannot start meeting while daemon state is {}",
                                state
                            ),
                        });
                    } else {
                        match meeting::MeetingSession::start(
                            &config,
                            Arc::clone(&recognizer),
                            vad.clone(),
                            dictionary.clone(),
                            title,
                            source_app,
                        ) {
                            Ok(session) => {
                                let id = session.id.clone();
                                let title = session.title.clone();
                                meeting_session = Some(session);
                                state = AppState::MeetingRecording;
                                notify_state_change(
                                    &state,
                                    &dbus_emitter,
                                    #[cfg(feature = "gui")]
                                    &tray_handle,
                                    #[cfg(feature = "gui")]
                                    &indicator_tx,
                                )
                                .await;
                                if let Some(ref emitter) = dbus_emitter {
                                    emitter.notify_meeting_started(&title);
                                }
                                let _ = reply.send(ipc::IpcResponse::MeetingStarted { id, title });
                            }
                            Err(e) => {
                                tracing::error!("Failed to start meeting session: {:#}", e);
                                let _ = reply.send(ipc::IpcResponse::Error {
                                    message: format!("{:#}", e),
                                });
                            }
                        }
                    }
                }
                ipc::IpcRequest::MeetingStop => {
                    if let Some(session) = meeting_session.take() {
                        let res = session.stop().await;
                        meeting_auto_started = false;
                        meeting_detector.reset();
                        state = AppState::Idle;
                        notify_state_change(
                            &state,
                            &dbus_emitter,
                            #[cfg(feature = "gui")]
                            &tray_handle,
                            #[cfg(feature = "gui")]
                            &indicator_tx,
                        )
                        .await;
                        match res {
                            Ok(saved) => {
                                if let Some(ref emitter) = dbus_emitter {
                                    emitter.notify_meeting_saved(
                                        &saved.markdown_path,
                                        saved.segment_count,
                                    );
                                }
                                let _ = reply.send(ipc::IpcResponse::MeetingStopped {
                                    id: saved.id,
                                    markdown_path: saved.markdown_path.display().to_string(),
                                    segment_count: saved.segment_count,
                                    duration_sec: saved.duration_sec,
                                    incomplete: saved.incomplete,
                                });
                            }
                            Err(e) => {
                                tracing::error!("Failed to stop meeting session: {:#}", e);
                                let _ = reply.send(ipc::IpcResponse::Error {
                                    message: format!("{:#}", e),
                                });
                            }
                        }
                    } else {
                        let _ = reply.send(ipc::IpcResponse::Error {
                            message: "no active meeting session".to_string(),
                        });
                    }
                }
                ipc::IpcRequest::MeetingStatus => {
                    let resp = match &meeting_session {
                        Some(session) => {
                            let info = session.info();
                            ipc::IpcResponse::MeetingStatus {
                                active: true,
                                id: Some(info.id),
                                title: Some(info.title),
                                source_app: Some(info.source_app),
                                elapsed_sec: info.elapsed_sec,
                                segment_count: info.segment_count,
                            }
                        }
                        None => ipc::IpcResponse::MeetingStatus {
                            active: false,
                            id: None,
                            title: None,
                            source_app: None,
                            elapsed_sec: 0,
                            segment_count: 0,
                        },
                    };
                    let _ = reply.send(resp);
                }
            }
        }
        if *shutdown_rx.borrow() {
            break;
        }

        if reload_pending && state == AppState::Idle {
            reload_pending = false;
            match config::Config::load() {
                Ok(mut new_config) => {
                    // Preserve CLI --no-context override
                    if cli_no_context {
                        new_config.ai.context_enabled = false;
                    }

                    // Reload dictionary
                    let dict_paths = new_config.dictionary_paths();
                    match dictionary::Dictionary::load(
                        &dict_paths,
                        new_config.limits.max_file_size_bytes as u64,
                    ) {
                        Ok(new_dict) => {
                            dictionary = new_dict;
                            tracing::info!("Dictionary reloaded");
                        }
                        Err(e) => {
                            tracing::error!("Failed to reload dictionary: {}", e);
                        }
                    }

                    // Reload recognizer
                    match recognition::create_recognizer(&new_config.recognition) {
                        Ok(new_recognizer) => {
                            recognizer = new_recognizer;
                            recognition_engine = new_config.recognition.engine.clone();
                            tracing::info!(
                                "Recognizer reloaded: {:?}",
                                new_config.recognition.engine
                            );
                        }
                        Err(e) => {
                            tracing::error!("Failed to reload recognizer: {}", e);
                        }
                    }

                    // Reload VAD
                    vad = load_vad(&new_config.vad);

                    // Reload AI processor. A lookup for the old settings no longer counts.
                    ai_retry = None;
                    match ai::create_processor(
                        &new_config.ai,
                        new_config.limits.max_api_response_bytes,
                    ) {
                        Ok(new_processor) => {
                            processor = new_processor;
                            ai_ready = true;
                            processing_engine = new_config.ai.engine.clone();
                            tracing::info!("AI processor reloaded: {:?}", new_config.ai.engine);
                        }
                        Err(e) => {
                            tracing::error!("Failed to reload AI processor: {}", e);
                        }
                    }

                    // Reload memory
                    if new_config.memory.enabled {
                        let new_memory_dir = new_config.memory_dir();
                        match memory::Memory::load(
                            &new_memory_dir,
                            new_config.limits.max_file_size_bytes as u64,
                        ) {
                            Ok(new_mem) => {
                                mem = new_mem;
                                tracing::info!("Memory reloaded");
                            }
                            Err(e) => {
                                tracing::error!("Failed to reload memory: {}", e);
                            }
                        }
                    }

                    // Re-apply Whisper hint after reload
                    if new_config.memory.enabled && !mem.terms.is_empty() {
                        let hint = mem.format_for_whisper_hint();
                        recognizer.set_prompt_hint(&hint);
                        tracing::info!("Whisper hint restored: {} terms", mem.terms.len());
                    }

                    meeting_detector.update_config(
                        new_config.meeting.watch_apps.clone(),
                        new_config.meeting.detect_debounce_sec,
                        new_config.meeting.end_grace_sec,
                    );
                    config = new_config;
                    tracing::info!("Config reloaded successfully");
                }
                Err(e) => {
                    tracing::error!("Failed to load config: {}", e);
                }
            }
        }

        match hotkey_event {
            Ok(hotkey::HotkeyEvent::RecordStart) => {
                if state == AppState::MeetingRecording {
                    tracing::debug!(
                        "Ignoring hotkey RecordStart while meeting recording is active"
                    );
                } else if state == AppState::Idle {
                    tracing::info!(">>> Recording started");
                    // Capture the active window before showing indicator overlay
                    active_window_id = input::capture_active_window();
                    state = AppState::Recording;
                    if let Err(e) = recorder.start() {
                        tracing::error!("Failed to start recording: {}", e);
                        state = AppState::Idle;
                        notify_state_change(
                            &state,
                            &dbus_emitter,
                            #[cfg(feature = "gui")]
                            &tray_handle,
                            #[cfg(feature = "gui")]
                            &indicator_tx,
                        )
                        .await;
                    } else {
                        // Recording started successfully
                        sound::play_if_enabled(
                            "message-new-instant",
                            config.feedback.sound_enabled,
                        );
                        notify_state_change(
                            &state,
                            &dbus_emitter,
                            #[cfg(feature = "gui")]
                            &tray_handle,
                            #[cfg(feature = "gui")]
                            &indicator_tx,
                        )
                        .await;

                        // Spawn audio level forwarding task (~30fps)
                        let mut rms_rx_clone = rms_rx.clone();
                        let dbus_emitter_clone = dbus_emitter.clone();
                        #[cfg(feature = "gui")]
                        let indicator_tx_clone = indicator_tx.clone();
                        audio_level_handle = Some(tokio::spawn(async move {
                            loop {
                                if rms_rx_clone.changed().await.is_err() {
                                    break;
                                }
                                let level =
                                    crate::audio::display_level(*rms_rx_clone.borrow_and_update());
                                if let Some(ref emitter) = dbus_emitter_clone {
                                    emitter.emit_audio_level(level as f64).await;
                                }
                                #[cfg(feature = "gui")]
                                if let Some(ref tx) = indicator_tx_clone {
                                    let _ = tx.try_send(
                                        indicator_bridge::IndicatorMsg::AudioLevel(level),
                                    );
                                }
                                tokio::time::sleep(Duration::from_millis(33)).await;
                            }
                        }));

                        // Live transcript for the overlay (local recognition only)
                        if config.live.enabled && recognizer.supports_live() {
                            if let Some(ref emitter) = dbus_emitter {
                                live_task = Some(LiveTranscriptTask::spawn(
                                    recorder.live_audio(),
                                    Arc::clone(&recognizer),
                                    vad.clone(),
                                    emitter.clone(),
                                    Duration::from_millis(
                                        config.live.interval_ms.max(LIVE_MIN_INTERVAL_MS),
                                    ),
                                    if config.feedback.sound_enabled {
                                        START_CUE_GUARD_MS
                                    } else {
                                        0
                                    },
                                ));
                            }
                        }
                    }
                }
            }
            Ok(hotkey::HotkeyEvent::RecordStop) => {
                if state == AppState::Recording {
                    // Stop audio level forwarding task
                    if let Some(handle) = audio_level_handle.take() {
                        handle.abort();
                    }
                    // Stop the microphone first, so nothing said after the
                    // stop key ends up in the recording.
                    let stopped = recorder.stop();

                    tracing::info!("<<< Recording stopped, processing...");
                    state = AppState::Processing;
                    sound::play_if_enabled("complete", config.feedback.sound_enabled);
                    notify_state_change(
                        &state,
                        &dbus_emitter,
                        #[cfg(feature = "gui")]
                        &tray_handle,
                        #[cfg(feature = "gui")]
                        &indicator_tx,
                    )
                    .await;

                    // Let an in-flight live transcription finish so it does
                    // not compete with the final one for the GPU.
                    if let Some(live) = live_task.take() {
                        live.stop().await;
                    }

                    match stopped {
                        Ok(audio_data) => {
                            let audio_data = match &vad {
                                Some(vad) => {
                                    keep_speech(vad, audio_data, config.feedback.sound_enabled)
                                        .await
                                }
                                None => audio_data,
                            };
                            if audio_data.samples.is_empty() {
                                tracing::warn!("No speech to transcribe");
                                state = AppState::Idle;
                                notify_state_change(
                                    &state,
                                    &dbus_emitter,
                                    #[cfg(feature = "gui")]
                                    &tray_handle,
                                    #[cfg(feature = "gui")]
                                    &indicator_tx,
                                )
                                .await;
                                continue;
                            }

                            // Get window context before processing
                            let use_chatgpt = processing_engine == config::AiEngine::Chatgpt;
                            let window_ctx = if config.ai.context_enabled && !use_chatgpt {
                                context::get_active_window_context().unwrap_or_default()
                            } else {
                                context::WindowContext::default()
                            };

                            // Speech recognition
                            let transcription_started = std::time::Instant::now();
                            let transcription = recognizer.transcribe(&audio_data).await;
                            if use_chatgpt {
                                tracing::info!(
                                    elapsed_ms = transcription_started.elapsed().as_millis(),
                                    "Speech recognition finished"
                                );
                            }
                            match transcription {
                                Ok(raw_text) => {
                                    if raw_text.is_empty() {
                                        tracing::warn!("Empty transcription");
                                        state = AppState::Idle;
                                        notify_state_change(
                                            &state,
                                            &dbus_emitter,
                                            #[cfg(feature = "gui")]
                                            &tray_handle,
                                            #[cfg(feature = "gui")]
                                            &indicator_tx,
                                        )
                                        .await;
                                        continue;
                                    }

                                    if !use_chatgpt {
                                        tracing::info!("Raw transcription: {}", raw_text);
                                    }
                                    if let Some(emitter) = &dbus_emitter {
                                        emitter.emit_heard(&raw_text).await;
                                    }

                                    let memory_context = if use_chatgpt {
                                        String::new()
                                    } else {
                                        mem.format_for_prompt()
                                    };
                                    // A saved opt-out must take effect even if a
                                    // processor reload is pending or failed.
                                    let permission = if use_chatgpt {
                                        chatgpt_processing_permission(
                                            config::Config::load(),
                                            &recognition_engine,
                                        )
                                    } else {
                                        Ok(())
                                    };
                                    if let Some(Ok(Ok(ready))) = ai_retry
                                        .take_if(|retry| retry.is_finished())
                                        .map(|retry| retry.join())
                                    {
                                        tracing::info!("AI processor ready");
                                        processor = ready;
                                        processing_engine = config.ai.engine.clone();
                                        ai_ready = true;
                                    }
                                    let result = format_transcript(
                                        &raw_text,
                                        processor.as_ref(),
                                        &window_ctx,
                                        &dictionary,
                                        &memory_context,
                                        permission,
                                    )
                                    .await;

                                    if let Some(error) = &result.fallback {
                                        tracing::warn!("AI processing failed; using dictionary-corrected text: {error}");
                                    } else if !use_chatgpt {
                                        tracing::info!(
                                            "Processed text: {} (learnings: {})",
                                            result.text,
                                            result.learnings.len()
                                        );
                                    }
                                    let corrections = result.corrections(
                                        &raw_text,
                                        &dictionary,
                                        &mem,
                                        config.memory.enabled,
                                    );
                                    if config.memory.enabled && !result.learnings.is_empty() {
                                        for learning in &result.learnings {
                                            match learning {
                                                ai::Learning::Term { from, to } => {
                                                    tracing::info!(
                                                        "Learned term: {} → {}",
                                                        from,
                                                        to
                                                    );
                                                    mem.add_term(from, to);
                                                }
                                                ai::Learning::Context { category, content } => {
                                                    tracing::info!(
                                                        "Learned context [{}]: {}",
                                                        category,
                                                        content
                                                    );
                                                    mem.add_context(category, content);
                                                }
                                            }
                                        }
                                        if let Err(e) = mem.save() {
                                            tracing::error!("Failed to save memory: {}", e);
                                        }

                                        let hint = mem.format_for_whisper_hint();
                                        recognizer.set_prompt_hint(&hint);
                                        tracing::debug!(
                                            "Whisper hint updated: {} terms",
                                            mem.terms.len()
                                        );
                                    }

                                    if let Some(hist) = &mut history {
                                        if let Err(e) = hist.add_entry(&raw_text, &result.text) {
                                            tracing::warn!("Failed to save history entry: {}", e);
                                        }
                                    }

                                    if let (Some(emitter), Some(segments)) =
                                        (&dbus_emitter, &corrections)
                                    {
                                        emitter.emit_corrected(segments).await;
                                    }
                                    state = AppState::Typing;
                                    notify_state_change(
                                        &state,
                                        &dbus_emitter,
                                        #[cfg(feature = "gui")]
                                        &tray_handle,
                                        #[cfg(feature = "gui")]
                                        &indicator_tx,
                                    )
                                    .await;
                                    let focused_app = wayland_focused_app(&dbus_emitter).await;
                                    let paste = result
                                        .paste(
                                            active_window_id.as_deref(),
                                            focused_app.as_deref(),
                                            &config.input,
                                            !use_chatgpt,
                                        )
                                        .await;
                                    if let Err(e) = &paste {
                                        tracing::error!("Failed to insert text: {}", e);
                                    }

                                    let problem = result.fallback.as_ref().and_then(|error| {
                                        error.downcast_ref::<ai::chatgpt::Problem>().copied()
                                    });
                                    let notice = problem.map(|problem| (problem, paste.is_ok()));
                                    if notice != last_chatgpt_problem {
                                        if let (Some((problem, pasted)), Some(emitter)) =
                                            (notice, &dbus_emitter)
                                        {
                                            emitter.notify_chatgpt_fallback(problem, pasted);
                                        }
                                        last_chatgpt_problem = notice;
                                    }
                                }
                                Err(e) => {
                                    tracing::error!("Transcription failed: {}", e);
                                }
                            }
                        }
                        Err(e) => {
                            tracing::error!("Failed to stop recording: {}", e);
                        }
                    }

                    state = AppState::Idle;
                    notify_state_change(
                        &state,
                        &dbus_emitter,
                        #[cfg(feature = "gui")]
                        &tray_handle,
                        #[cfg(feature = "gui")]
                        &indicator_tx,
                    )
                    .await;
                    tracing::info!("Ready for next input");

                    if !ai_ready && ai_retry.is_none() {
                        let ai_config = config.ai.clone();
                        let max_bytes = config.limits.max_api_response_bytes;
                        ai_retry = Some(std::thread::spawn(move || {
                            ai::create_processor(&ai_config, max_bytes)
                        }));
                    }

                    // Check if memory needs consolidation
                    // Only trigger if entries grew since last consolidation
                    let current_entries = mem.total_entries();
                    if processing_engine != config::AiEngine::Chatgpt
                        && config.memory.enabled
                        && mem.needs_consolidation(config.memory.consolidation_threshold)
                        && current_entries > last_consolidation_entry_count
                    {
                        tracing::info!(
                            "Memory has {} entries (threshold: {}), starting consolidation...",
                            current_entries,
                            config.memory.consolidation_threshold
                        );
                        match processor.consolidate_memory(&mem.format_for_prompt()).await {
                            Ok(Some(result)) => {
                                // Guard: reject consolidation results that would lose data
                                let would_lose_terms =
                                    result.terms.is_empty() && !mem.terms.is_empty();
                                if (result.terms.is_empty()
                                    && result.context_markdown.trim().is_empty())
                                    || would_lose_terms
                                {
                                    tracing::warn!(
                                        "Consolidation result rejected (terms: {} → {}, context empty: {})",
                                        mem.terms.len(),
                                        result.terms.len(),
                                        result.context_markdown.trim().is_empty()
                                    );
                                } else {
                                    let old_terms = std::mem::take(&mut mem.terms);
                                    let old_context = std::mem::take(&mut mem.context);
                                    // Only replace terms if consolidation produced non-empty terms;
                                    // an empty map likely means the LLM omitted the terms JSON.
                                    if result.terms.is_empty() {
                                        tracing::warn!("Consolidation returned empty terms, keeping existing {} terms", old_terms.len());
                                        mem.terms = old_terms.clone();
                                    } else {
                                        mem.terms = result.terms;
                                    }
                                    mem.context = memory::Memory::parse_context_markdown(
                                        &result.context_markdown,
                                    );
                                    if let Err(e) = mem.save() {
                                        tracing::error!(
                                            "Failed to save consolidated memory, rolling back: {}",
                                            e
                                        );
                                        mem.terms = old_terms;
                                        mem.context = old_context;
                                    } else {
                                        tracing::info!(
                                            "Memory consolidated: {} → {} entries",
                                            current_entries,
                                            mem.total_entries()
                                        );
                                    }
                                    // Update Whisper hint after consolidation
                                    let hint = mem.format_for_whisper_hint();
                                    recognizer.set_prompt_hint(&hint);
                                }
                                last_consolidation_entry_count = mem.total_entries();
                            }
                            Ok(None) => {
                                tracing::debug!("Consolidation skipped (processor returned None)");
                            }
                            Err(e) => {
                                tracing::error!("Memory consolidation failed: {}", e);
                            }
                        }
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                tracing::error!("Hotkey listener disconnected");
                break;
            }
        }
    }

    // Gracefully finalize any active meeting session so transcripts are not lost
    if let Some(session) = meeting_session.take() {
        tracing::info!("Finalizing active meeting session before shutdown...");
        match session.stop().await {
            Ok(saved) => tracing::info!(
                "Saved meeting on shutdown: {} ({} segments)",
                saved.markdown_path.display(),
                saved.segment_count
            ),
            Err(e) => tracing::error!("Failed to save meeting on shutdown: {:#}", e),
        }
    }

    // Stop audio level task if still running
    if let Some(handle) = audio_level_handle.take() {
        handle.abort();
    }
    if let Some(live) = live_task.take() {
        live.stop().await;
    }

    // Shutdown indicator window
    #[cfg(feature = "gui")]
    if let Some(ref tx) = indicator_tx {
        let _ = tx.try_send(indicator_bridge::IndicatorMsg::Shutdown);
    }

    // Cleanup socket on exit
    ipc::server::cleanup_socket();
    tracing::info!("Daemon stopped");

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn without_an_ai_the_dictionary_corrected_text_is_used() {
        let mut dictionary = dictionary::Dictionary::load(&[] as &[&str], u64::MAX).unwrap();
        dictionary
            .terms
            .insert("ウブンツ".to_string(), "Ubuntu".to_string());
        let result = format_transcript(
            "ウブンツで話しています",
            &ai::Unconfigured("no key".to_string()),
            &context::WindowContext::default(),
            &dictionary,
            "",
            Ok(()),
        )
        .await;
        assert_eq!(result.text, "Ubuntuで話しています");
        assert!(result.fallback.is_some());
    }

    #[test]
    fn only_words_that_will_be_remembered_are_marked_as_learned() {
        let mut dictionary = dictionary::Dictionary::load(&[] as &[&str], u64::MAX).unwrap();
        dictionary
            .terms
            .insert("ウブンツ".to_string(), "Ubuntu".to_string());
        let mut memory = memory::Memory::default();
        memory
            .terms
            .insert("ラスト".to_string(), "Rust".to_string());
        let result = FinalTranscript {
            text: "Ubuntu で Rust と Tauri を使う。".to_string(),
            learnings: vec![ai::Learning::Term {
                from: "タウリ".to_string(),
                to: "Tauri".to_string(),
            }],
            fallback: None,
        };
        let learned = |remembers| {
            result
                .corrections(
                    "ウブンツでラストとタウリを使う",
                    &dictionary,
                    &memory,
                    remembers,
                )
                .unwrap()
                .into_iter()
                .filter(|segment| segment.heard.is_some())
                .map(|segment| (segment.text, segment.learned))
                .collect::<Vec<_>>()
        };
        let word = |text: &str, learned| (text.to_string(), learned);
        assert_eq!(
            learned(true),
            [
                word("Ubuntu", false),
                word("Rust", false),
                word("Tauri", true)
            ]
        );
        assert!(learned(false).iter().all(|(_, learned)| !learned));
    }

    #[test]
    fn punctuation_only_text_has_no_words() {
        assert!(!has_words("、"));
        assert!(!has_words(" 。… "));
        assert!(has_words("えーと"));
        assert!(has_words("OK"));
        assert!(has_words("漢字"));
    }

    #[test]
    fn test_app_state_display_idle() {
        assert_eq!(AppState::Idle.to_string(), "Idle");
    }

    #[test]
    fn test_app_state_display_recording() {
        assert_eq!(AppState::Recording.to_string(), "Recording");
    }

    #[test]
    fn test_app_state_display_processing() {
        assert_eq!(AppState::Processing.to_string(), "Processing");
    }

    #[test]
    fn test_app_state_display_typing() {
        assert_eq!(AppState::Typing.to_string(), "Typing");
    }

    #[test]
    fn test_app_state_display_matches_dbus_expectations() {
        // The D-Bus emitter and tray icon both use string representations.
        // Verify that our Display impl produces the exact strings expected
        // by those APIs.
        let states = [
            (AppState::Idle, "Idle"),
            (AppState::Recording, "Recording"),
            (AppState::Processing, "Processing"),
            (AppState::Typing, "Typing"),
            (AppState::MeetingRecording, "MeetingRecording"),
        ];
        for (state, expected) in &states {
            assert_eq!(
                &state.to_string(),
                expected,
                "AppState::{:?} should display as {:?}",
                state,
                expected
            );
        }
    }

    #[test]
    fn test_sound_events_for_state_transitions() {
        // Verify that sound::play_if_enabled doesn't panic for the events we use.
        // The actual canberra-gtk-play may not be available in test env,
        // but the function should handle that gracefully.
        sound::play_if_enabled("message-new-instant", false);
        sound::play_if_enabled("complete", false);
    }

    #[test]
    fn test_sound_events_enabled() {
        // Even with enabled=true, should not panic (fire-and-forget).
        sound::play_if_enabled("message-new-instant", true);
        sound::play_if_enabled("complete", true);
    }
}

#[cfg(test)]
mod chatgpt_settings_tests {
    use super::*;
    use ai::chatgpt::Problem;

    #[test]
    fn chatgpt_requires_current_opt_in_and_local_recognition() {
        fn example() -> config::Config {
            toml::from_str(include_str!("../config.toml")).unwrap()
        }
        let local = config::RecognitionEngine::WhisperLocal;
        let mut opted_out = example();
        opted_out.ai.engine = config::AiEngine::Ollama;
        assert_eq!(
            chatgpt_processing_permission(Ok(opted_out), &local),
            Err(Problem::SettingsChanged)
        );
        assert_eq!(
            chatgpt_processing_permission(Err(anyhow::anyhow!("test read failure")), &local),
            Err(Problem::SettingsChanged)
        );
        let mut opted_in = example();
        opted_in.ai.engine = config::AiEngine::Chatgpt;
        opted_in.recognition.engine = config::RecognitionEngine::WhisperLocal;
        assert_eq!(
            chatgpt_processing_permission(Ok(opted_in.clone()), &local),
            Ok(())
        );
        assert_eq!(
            chatgpt_processing_permission(
                Ok(opted_in.clone()),
                &config::RecognitionEngine::OpenaiApi
            ),
            Err(Problem::LocalWhisperRequired)
        );
        opted_in.recognition.engine = config::RecognitionEngine::OpenaiApi;
        assert_eq!(
            chatgpt_processing_permission(Ok(opted_in), &local),
            Err(Problem::LocalWhisperRequired)
        );
    }
}
