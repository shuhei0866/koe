use zbus::{
    connection, fdo, interface, message::Header, names::BusName, object_server::SignalEmitter,
    Connection,
};

use crate::ipc::{IpcEnvelope, IpcRequest, IpcResponse};

/// Only GNOME Shell (our bundled extension runs inside it) may report the
/// focused app. Other session clients could otherwise pick our paste key.
const SHELL_BUS_NAME: &str = "org.gnome.Shell";

/// D-Bus interface for koe daemon state notifications.
///
/// Exposed on the session bus at `com.github.koe.Daemon`
/// with object path `/com/github/koe/Daemon`.
struct KoeDaemon {
    state: String,
    /// Monotonic start instant of the active meeting recording, if any.
    meeting_started_at: Option<std::time::Instant>,
    /// WM_CLASS of the focused window as reported by the GNOME Shell
    /// extension; None until it reports, or when nothing has focus.
    focused_app: Option<String>,
    /// Queue into the daemon event loop, shared with the IPC socket server,
    /// so D-Bus callers go through exactly the same request handling.
    requests: Option<std::sync::mpsc::Sender<IpcEnvelope>>,
}

/// Whether `header` comes from the current owner of `org.gnome.Shell`.
async fn sent_by_shell(connection: &Connection, header: &Header<'_>) -> bool {
    let Some(sender) = header.sender() else {
        return false;
    };
    let Ok(dbus) = fdo::DBusProxy::new(connection).await else {
        return false;
    };
    let Ok(shell) = BusName::try_from(SHELL_BUS_NAME) else {
        return false;
    };
    match dbus.get_name_owner(shell).await {
        Ok(owner) => owner.as_str() == sender.as_str(),
        Err(_) => false,
    }
}

#[interface(name = "com.github.koe.Daemon")]
impl KoeDaemon {
    /// The current daemon state (Idle, Recording, Processing, Typing), so a
    /// client that starts mid-recording can show it without waiting for the
    /// next `StateChanged`. Updates are delivered by `StateChanged`, not by
    /// `PropertiesChanged`.
    #[zbus(property(emits_changed_signal = "false"))]
    async fn state(&self) -> String {
        self.state.clone()
    }

    /// Elapsed seconds of the active meeting recording (0 when idle), so an
    /// extension attaching mid-meeting can restore the true elapsed timer.
    #[zbus(property(emits_changed_signal = "false"))]
    async fn meeting_elapsed_sec(&self) -> u64 {
        self.meeting_started_at
            .map(|t| t.elapsed().as_secs())
            .unwrap_or(0)
    }

    /// Called by the GNOME Shell extension whenever focus moves, so the
    /// daemon can pick Ctrl+Shift+V for terminals on Wayland. An empty string
    /// means no window has focus (or the extension is being disabled).
    async fn set_focused_app(
        &mut self,
        wm_class: String,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
    ) -> fdo::Result<()> {
        if !sent_by_shell(connection, &header).await {
            return Err(fdo::Error::AccessDenied(
                "SetFocusedApp is only accepted from GNOME Shell".into(),
            ));
        }
        tracing::debug!("Focused app: {:?}", wm_class);
        self.focused_app = (!wm_class.is_empty()).then_some(wm_class);
        Ok(())
    }

    /// Called by the GNOME Shell extension when the top-bar meeting pill is
    /// clicked. Stops and saves the active meeting exactly like
    /// `koe meeting stop`. Returns once the request is queued; saving can take
    /// a while, and its result is reported by the usual desktop notification.
    async fn stop_meeting(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
    ) -> fdo::Result<()> {
        if !sent_by_shell(connection, &header).await {
            return Err(fdo::Error::AccessDenied(
                "StopMeeting is only accepted from GNOME Shell".into(),
            ));
        }
        let Some(requests) = &self.requests else {
            return Err(fdo::Error::Failed(
                "daemon event loop is not connected".into(),
            ));
        };
        let (reply, reply_rx) = tokio::sync::oneshot::channel();
        requests
            .send(IpcEnvelope {
                request: IpcRequest::MeetingStop,
                reply,
            })
            .map_err(|_| fdo::Error::Failed("daemon event loop is not running".into()))?;
        tracing::info!("Meeting stop requested from the top-bar indicator");
        tokio::spawn(async move {
            match reply_rx.await {
                Ok(IpcResponse::Error { message }) => {
                    tracing::warn!("Top-bar meeting stop failed: {}", message)
                }
                Ok(_) => {}
                Err(_) => tracing::warn!("Top-bar meeting stop got no reply from the daemon"),
            }
        });
        Ok(())
    }

    /// Emitted when the daemon state changes (Idle, Recording, Processing, Typing).
    #[zbus(signal)]
    async fn state_changed(emitter: &SignalEmitter<'_>, state: &str) -> zbus::Result<()>;

    /// Emitted with the current audio RMS level during recording (~30fps).
    #[zbus(signal)]
    async fn audio_level(emitter: &SignalEmitter<'_>, level: f64) -> zbus::Result<()>;

    /// Text recognized so far while recording. Display only; it may change
    /// until the recording stops, and the final text is what gets typed.
    #[zbus(signal)]
    async fn live_transcript(emitter: &SignalEmitter<'_>, text: &str) -> zbus::Result<()>;

    /// The final recognized text, before corrections. Sent while `Processing`.
    #[zbus(signal)]
    async fn heard(emitter: &SignalEmitter<'_>, text: &str) -> zbus::Result<()>;

    /// The text about to be typed, in order, as (text, heard, learned). `heard`
    /// is what was misheard for a corrected word, and empty for other text;
    /// `learned` marks a correction that is new. Sent just before `Typing`, and
    /// only when a word was corrected. Display only.
    #[zbus(signal)]
    async fn corrected(
        emitter: &SignalEmitter<'_>,
        segments: Vec<(&str, &str, bool)>,
    ) -> zbus::Result<()>;
}

/// Emitter handle for sending D-Bus signals from the daemon.
/// User response to the meeting detection desktop notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MeetingNotificationAction {
    Start { source_app: String },
    Dismiss { source_app: String },
}

#[derive(Clone)]
pub struct DbusEmitter {
    connection: Connection,
}

impl DbusEmitter {
    /// Connect to the session bus, claim the well-known name, and serve the interface.
    /// `requests` lets D-Bus methods such as `StopMeeting` reach the daemon
    /// event loop; with `None` they fail instead.
    pub async fn new(requests: Option<std::sync::mpsc::Sender<IpcEnvelope>>) -> zbus::Result<Self> {
        let connection = connection::Builder::session()
            .name("com.github.koe.Daemon")
            // zbus lets later callers take the name over by default. Keep it, so
            // GNOME Shell's StopMeeting and SetFocusedApp always reach this daemon.
            .allow_name_replacements(false)
            .replace_existing_names(false)
            .serve_at(
                "/com/github/koe/Daemon",
                KoeDaemon {
                    state: "Idle".to_string(),
                    meeting_started_at: None,
                    focused_app: None,
                    requests,
                },
            )
            .build()
            .await?;
        Ok(Self { connection })
    }

    /// Record the new state and emit a `StateChanged` signal for it.
    pub async fn emit_state_changed(&self, state: &str) {
        let object_server = self.connection.object_server();
        if let Ok(iface_ref) = object_server
            .interface::<_, KoeDaemon>("/com/github/koe/Daemon")
            .await
        {
            {
                let mut daemon = iface_ref.get_mut().await;
                daemon.state = state.to_string();
                if state == "MeetingRecording" {
                    if daemon.meeting_started_at.is_none() {
                        daemon.meeting_started_at = Some(std::time::Instant::now());
                    }
                } else {
                    daemon.meeting_started_at = None;
                }
            }
            let ctxt = iface_ref.signal_emitter();
            let _ = KoeDaemon::state_changed(ctxt, state).await;
        }
    }

    /// The focused app last reported by the GNOME Shell extension.
    pub async fn focused_app(&self) -> Option<String> {
        let object_server = self.connection.object_server();
        let iface_ref = object_server
            .interface::<_, KoeDaemon>("/com/github/koe/Daemon")
            .await
            .ok()?;
        let focused = iface_ref.get().await.focused_app.clone();
        focused
    }

    /// Desktop status feedback without blocking the next recording.
    pub fn notify_chatgpt_fallback(&self, problem: crate::ai::chatgpt::Problem, pasted: bool) {
        let connection = self.connection.clone();
        tokio::spawn(async move {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                let proxy = zbus::Proxy::new(
                    &connection,
                    "org.freedesktop.Notifications",
                    "/org/freedesktop/Notifications",
                    "org.freedesktop.Notifications",
                )
                .await?;
                let action = if pasted {
                    "辞書だけを適用した文章を入力しました。"
                } else {
                    "辞書だけを適用した文章を貼り付けられませんでした。"
                };
                let body = format!("{problem}。{action}設定画面の「AI」を確認してください。");
                let _: u32 = proxy
                    .call(
                        "Notify",
                        &(
                            "Koe",
                            0u32,
                            "audio-input-microphone",
                            "Koe — ChatGPT",
                            body,
                            Vec::<String>::new(),
                            std::collections::HashMap::<String, zbus::Variant>::new(),
                            -1i32,
                        ),
                    )
                    .await?;
                Ok::<(), zbus::Error>(())
            })
            .await;
        });
    }

    /// Desktop notification with [開始] / [今回は無視] buttons when a meeting is detected.
    pub fn notify_meeting_detected(
        &self,
        source_app: String,
        action_tx: tokio::sync::mpsc::UnboundedSender<MeetingNotificationAction>,
    ) {
        let connection = self.connection.clone();
        tokio::spawn(async move {
            use futures_util::StreamExt;
            let result: zbus::Result<()> = async {
                let proxy = zbus::Proxy::new(
                    &connection,
                    "org.freedesktop.Notifications",
                    "/org/freedesktop/Notifications",
                    "org.freedesktop.Notifications",
                )
                .await?;

                let mut invoked = proxy.receive_signal("ActionInvoked").await?;
                let mut closed = proxy.receive_signal("NotificationClosed").await?;

                let body = format!(
                    "{} で会議を検出しました。文字起こしを開始しますか？",
                    source_app
                );
                let actions = vec![
                    "start".to_string(),
                    "開始".to_string(),
                    "dismiss".to_string(),
                    "今回は無視".to_string(),
                ];
                let notif_id: u32 = proxy
                    .call(
                        "Notify",
                        &(
                            "Koe",
                            0u32,
                            "audio-input-microphone",
                            "Koe — 会議を検出しました",
                            body,
                            actions,
                            std::collections::HashMap::<String, zbus::Variant>::new(),
                            30_000i32,
                        ),
                    )
                    .await?;

                let wait_res = tokio::time::timeout(std::time::Duration::from_secs(45), async {
                    loop {
                        tokio::select! {
                            Some(sig) = invoked.next() => {
                                if let Ok((id, key)) = sig.body().deserialize::<(u32, String)>() {
                                    if id == notif_id {
                                        if key == "start" {
                                            let _ = action_tx.send(MeetingNotificationAction::Start {
                                                source_app: source_app.clone(),
                                            });
                                        } else {
                                            let _ = action_tx.send(MeetingNotificationAction::Dismiss {
                                                source_app: source_app.clone(),
                                            });
                                        }
                                        return;
                                    }
                                }
                            }
                            Some(sig) = closed.next() => {
                                if let Ok((id, _reason)) = sig.body().deserialize::<(u32, u32)>() {
                                    if id == notif_id {
                                        let _ = action_tx.send(MeetingNotificationAction::Dismiss {
                                            source_app: source_app.clone(),
                                        });
                                        return;
                                    }
                                }
                            }
                            else => return,
                        }
                    }
                })
                .await;

                if wait_res.is_err() {
                    let _ = action_tx.send(MeetingNotificationAction::Dismiss { source_app });
                }
                Ok(())
            }
            .await;

            if let Err(e) = result {
                tracing::warn!("Meeting detection notification failed: {}", e);
            }
        });
    }

    /// Desktop notification when a meeting recording starts.
    pub fn notify_meeting_started(&self, title: &str) {
        let connection = self.connection.clone();
        let body = format!("{}（録音中は通常の音声入力を停止します）", title);
        tokio::spawn(async move {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                let proxy = zbus::Proxy::new(
                    &connection,
                    "org.freedesktop.Notifications",
                    "/org/freedesktop/Notifications",
                    "org.freedesktop.Notifications",
                )
                .await?;
                let _: u32 = proxy
                    .call(
                        "Notify",
                        &(
                            "Koe",
                            0u32,
                            "media-record",
                            "Koe — 会議の録音を開始しました",
                            body,
                            Vec::<String>::new(),
                            std::collections::HashMap::<String, zbus::Variant>::new(),
                            5_000i32,
                        ),
                    )
                    .await?;
                Ok::<(), zbus::Error>(())
            })
            .await;
        });
    }

    /// Desktop notification when a meeting transcript Markdown file is saved.
    pub fn notify_meeting_saved(&self, path: &std::path::Path, segment_count: usize) {
        let connection = self.connection.clone();
        let body = format!(
            "{}件の発話を保存しました: {}",
            segment_count,
            path.display()
        );
        tokio::spawn(async move {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                let proxy = zbus::Proxy::new(
                    &connection,
                    "org.freedesktop.Notifications",
                    "/org/freedesktop/Notifications",
                    "org.freedesktop.Notifications",
                )
                .await?;
                let _: u32 = proxy
                    .call(
                        "Notify",
                        &(
                            "Koe",
                            0u32,
                            "audio-input-microphone",
                            "Koe — 会議の文字起こしを保存しました",
                            body,
                            Vec::<String>::new(),
                            std::collections::HashMap::<String, zbus::Variant>::new(),
                            -1i32,
                        ),
                    )
                    .await?;
                Ok::<(), zbus::Error>(())
            })
            .await;
        });
    }

    /// Desktop notification when an active meeting recording fails unexpectedly.
    pub fn notify_meeting_error(&self, reason: &str, saved_path: Option<&std::path::Path>) {
        let connection = self.connection.clone();
        let body = match saved_path {
            Some(p) => format!("{}（途中までの記録を保存: {}）", reason, p.display()),
            None => reason.to_string(),
        };
        tokio::spawn(async move {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                let proxy = zbus::Proxy::new(
                    &connection,
                    "org.freedesktop.Notifications",
                    "/org/freedesktop/Notifications",
                    "org.freedesktop.Notifications",
                )
                .await?;
                let _: u32 = proxy
                    .call(
                        "Notify",
                        &(
                            "Koe",
                            0u32,
                            "dialog-warning",
                            "Koe — 会議録音が中断されました",
                            body,
                            Vec::<String>::new(),
                            std::collections::HashMap::<String, zbus::Variant>::new(),
                            -1i32,
                        ),
                    )
                    .await?;
                Ok::<(), zbus::Error>(())
            })
            .await;
        });
    }

    /// Emit an `AudioLevel` signal with the given RMS level.
    pub async fn emit_audio_level(&self, level: f64) {
        let object_server = self.connection.object_server();
        if let Ok(iface_ref) = object_server
            .interface::<_, KoeDaemon>("/com/github/koe/Daemon")
            .await
        {
            let ctxt = iface_ref.signal_emitter();
            let _ = KoeDaemon::audio_level(ctxt, level).await;
        }
    }

    /// Emit a `LiveTranscript` signal with the text recognized so far.
    pub async fn emit_live_transcript(&self, text: &str) {
        let object_server = self.connection.object_server();
        if let Ok(iface_ref) = object_server
            .interface::<_, KoeDaemon>("/com/github/koe/Daemon")
            .await
        {
            let ctxt = iface_ref.signal_emitter();
            let _ = KoeDaemon::live_transcript(ctxt, text).await;
        }
    }

    /// Emit a `Heard` signal with the recognized text, before corrections.
    pub async fn emit_heard(&self, text: &str) {
        let object_server = self.connection.object_server();
        if let Ok(iface_ref) = object_server
            .interface::<_, KoeDaemon>("/com/github/koe/Daemon")
            .await
        {
            let ctxt = iface_ref.signal_emitter();
            let _ = KoeDaemon::heard(ctxt, text).await;
        }
    }

    /// Emit a `Corrected` signal with the final text, split at its corrected words.
    pub async fn emit_corrected(&self, segments: &[crate::corrections::Segment]) {
        let segments = segments
            .iter()
            .map(|s| (s.text.as_str(), s.heard.as_deref().unwrap_or(""), s.learned))
            .collect();
        let object_server = self.connection.object_server();
        if let Ok(iface_ref) = object_server
            .interface::<_, KoeDaemon>("/com/github/koe/Daemon")
            .await
        {
            let ctxt = iface_ref.signal_emitter();
            let _ = KoeDaemon::corrected(ctxt, segments).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// D-Bus tests require a running session bus, so they are ignored by default.
    /// Run with: cargo test test_dbus_emitter_creation -- --ignored
    #[tokio::test]
    #[ignore]
    async fn test_dbus_emitter_creation() {
        let emitter = DbusEmitter::new(None).await;
        assert!(
            emitter.is_ok(),
            "Failed to create DbusEmitter: {:?}",
            emitter.err()
        );
    }

    /// Verify that emit methods don't panic even without a real bus connection.
    /// This test is ignored because it needs a session bus.
    #[tokio::test]
    #[ignore]
    async fn test_dbus_emit_signals() {
        let emitter = DbusEmitter::new(None)
            .await
            .expect("DbusEmitter::new failed");
        emitter.emit_state_changed("Recording").await;
        emitter.emit_audio_level(0.42).await;
    }

    /// Another connection must not be able to take the name over, even when it
    /// asks to replace the current owner. Needs a session bus, so ignored.
    #[tokio::test]
    #[ignore]
    async fn test_dbus_name_is_not_replaceable() {
        let _emitter = DbusEmitter::new(None)
            .await
            .expect("DbusEmitter::new failed");

        let other = zbus::Connection::session()
            .await
            .expect("connecting to the session bus");
        let taken = other
            .request_name_with_flags(
                "com.github.koe.Daemon",
                zbus::fdo::RequestNameFlags::REPLACE_EXISTING
                    | zbus::fdo::RequestNameFlags::DO_NOT_QUEUE,
            )
            .await;
        assert!(
            matches!(taken, Err(zbus::Error::NameTaken)),
            "name was handed over: {taken:?}"
        );

        let second = DbusEmitter::new(None).await;
        assert!(
            matches!(second, Err(zbus::Error::NameTaken)),
            "second emitter took the name: {:?}",
            second.err()
        );
    }
}
