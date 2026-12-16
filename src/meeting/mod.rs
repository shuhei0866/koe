pub mod detector;
pub mod recorder;
pub mod writer;

use anyhow::{Context, Result};
use jiff::ZonedDateTime;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::config::{Config, RecognitionEngine};
use crate::dictionary::Dictionary;
use crate::recognition::SpeechRecognizer;
use crate::vad::VoiceActivityDetector;

pub use writer::{latest_meeting, list_meetings, MeetingMeta, MeetingSegment, Speaker};

/// Summary returned when a meeting session stops and finishes saving.
#[derive(Debug, Clone)]
pub struct MeetingResult {
    pub id: String,
    pub markdown_path: PathBuf,
    pub segment_count: usize,
    pub duration_sec: u64,
    pub incomplete: bool,
}

/// Snapshot of a currently active meeting session.
#[derive(Debug, Clone)]
pub struct ActiveMeetingInfo {
    pub id: String,
    pub title: String,
    pub source_app: String,
    pub elapsed_sec: u64,
    pub segment_count: usize,
}

/// Live meeting recording session owned by the daemon.
pub struct MeetingSession {
    pub id: String,
    pub filename: String,
    pub title: String,
    pub source_app: String,
    pub started_at: ZonedDateTime,
    pub output_dir: PathBuf,
    pub raw_log_path: PathBuf,
    pub language: String,
    pub stt_engine: String,
    pub dictionary_applied: bool,
    stop_tx: watch::Sender<bool>,
    capture_handles: Vec<JoinHandle<()>>,
    worker_handle: JoinHandle<Vec<MeetingSegment>>,
    segment_count: Arc<AtomicUsize>,
    active_channels: Arc<AtomicUsize>,
    capture_error: Arc<Mutex<Option<String>>>,
}

impl MeetingSession {
    /// Returns an error description if every capture channel exited unexpectedly.
    pub fn unexpected_capture_failure(&self) -> Option<String> {
        if self.active_channels.load(Ordering::Acquire) == 0 {
            let reason = self
                .capture_error
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_else(|| "all PipeWire capture streams exited unexpectedly".to_string());
            Some(reason)
        } else {
            None
        }
    }

    pub fn info(&self) -> ActiveMeetingInfo {
        let elapsed = ZonedDateTime::now()
            .duration_since(&self.started_at)
            .as_secs()
            .max(0) as u64;
        ActiveMeetingInfo {
            id: self.id.clone(),
            title: self.title.clone(),
            source_app: self.source_app.clone(),
            elapsed_sec: elapsed,
            segment_count: self.segment_count.load(Ordering::Relaxed),
        }
    }

    /// Start dual-channel PipeWire recording and background transcription worker.
    pub fn start(
        config: &Config,
        recognizer: Arc<dyn SpeechRecognizer>,
        vad: Option<Arc<VoiceActivityDetector>>,
        dictionary: Dictionary,
        title: Option<String>,
        source_app: Option<String>,
    ) -> Result<Self> {
        let started_at = ZonedDateTime::now();
        let source_app = source_app
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "manual".to_string());
        let title = title
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                format!("{} ({})", started_at.strftime("%Y-%m-%d %H:%M"), source_app)
            });

        let slug_source = if source_app == "manual" {
            title.as_str()
        } else {
            source_app.as_str()
        };
        let (id, filename) = writer::build_meeting_id_and_filename(&started_at, slug_source);
        let output_dir = config.meeting_output_dir();
        let raw_log_path = config.meeting_logs_dir().join(format!("{}.jsonl", id));
        let language = config.recognition_language();
        let stt_engine = match config.recognition.engine {
            RecognitionEngine::WhisperLocal => "whisper_local".to_string(),
            RecognitionEngine::OpenaiApi => "openai_api".to_string(),
        };
        let dictionary_applied = !dictionary.terms.is_empty();

        let (stop_tx, stop_rx) = watch::channel(false);
        let (chunk_tx, mut chunk_rx) = mpsc::channel::<recorder::AudioChunk>(64);

        let active_channels = Arc::new(AtomicUsize::new(0));
        let capture_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let mut capture_handles = Vec::new();
        let mic_handle = recorder::spawn_channel_capture(
            recorder::CaptureOptions {
                speaker: Speaker::Me,
                target: config.meeting.mic_target.clone(),
                silence_split_ms: config.meeting.silence_split_ms,
                max_chunk_sec: config.meeting.max_chunk_sec,
                min_chunk_ms: config.meeting.min_chunk_ms,
            },
            chunk_tx.clone(),
            stop_rx.clone(),
            Arc::clone(&active_channels),
            Arc::clone(&capture_error),
        )
        .context("starting microphone capture for meeting")?;
        capture_handles.push(mic_handle);

        if config.meeting.capture_system_audio {
            match recorder::spawn_channel_capture(
                recorder::CaptureOptions {
                    speaker: Speaker::Others,
                    target: config.meeting.sink_target.clone(),
                    silence_split_ms: config.meeting.silence_split_ms,
                    max_chunk_sec: config.meeting.max_chunk_sec,
                    min_chunk_ms: config.meeting.min_chunk_ms,
                },
                chunk_tx.clone(),
                stop_rx.clone(),
                Arc::clone(&active_channels),
                Arc::clone(&capture_error),
            ) {
                Ok(handle) => capture_handles.push(handle),
                Err(e) => {
                    tracing::warn!(
                        "System audio capture unavailable; continuing with mic only: {:#}",
                        e
                    );
                }
            }
        }
        // Drop the local sender so `chunk_rx` closes once all capture tasks exit.
        drop(chunk_tx);

        let segment_count = Arc::new(AtomicUsize::new(0));
        let seg_count_worker = Arc::clone(&segment_count);
        let log_path_worker = raw_log_path.clone();

        let worker_handle = tokio::spawn(async move {
            let mut segments = Vec::new();
            let mut seq: u64 = 0;

            while let Some(chunk) = chunk_rx.recv().await {
                let speech = match &vad {
                    Some(detector) => {
                        let d = Arc::clone(detector);
                        let audio = chunk.audio;
                        match tokio::task::spawn_blocking(move || d.extract_speech(&audio, 0)).await
                        {
                            Ok(Ok(s)) => s,
                            Ok(Err(e)) => {
                                tracing::warn!("Meeting VAD error, skipping chunk: {:#}", e);
                                continue;
                            }
                            Err(e) => {
                                tracing::error!("Meeting VAD task panicked: {}", e);
                                continue;
                            }
                        }
                    }
                    None => chunk.audio,
                };

                if speech.samples.is_empty() {
                    continue;
                }

                match recognizer.transcribe(&speech).await {
                    Ok(raw) => {
                        let raw_trimmed = raw.trim().to_string();
                        if !has_words(&raw_trimmed) {
                            continue;
                        }
                        let text = dictionary.apply_terms(&raw_trimmed);
                        seq += 1;
                        let seg = MeetingSegment {
                            seq,
                            speaker: chunk.speaker,
                            start_sec: chunk.start_sec,
                            end_sec: chunk.end_sec,
                            raw_text: raw_trimmed,
                            text,
                        };
                        if let Err(e) = writer::append_segment(&log_path_worker, &seg) {
                            tracing::error!("Failed to append meeting segment: {:#}", e);
                        }
                        segments.push(seg);
                        seg_count_worker.store(segments.len(), Ordering::Relaxed);
                    }
                    Err(e) => {
                        tracing::warn!("Meeting chunk transcription failed: {:#}", e);
                    }
                }
            }

            segments
        });

        tracing::info!(
            "Meeting session started: id={} source_app={} title={}",
            id,
            source_app,
            title
        );

        Ok(Self {
            id,
            filename,
            title,
            source_app,
            started_at,
            output_dir,
            raw_log_path,
            language,
            stt_engine,
            dictionary_applied,
            stop_tx,
            capture_handles,
            worker_handle,
            segment_count,
            active_channels,
            capture_error,
        })
    }

    /// Stop capture, drain queued audio chunks, and write the final Markdown file.
    pub async fn stop(mut self) -> Result<MeetingResult> {
        let ended_at = ZonedDateTime::now();
        let duration_sec = ended_at.duration_since(&self.started_at).as_secs().max(0) as u64;

        let had_capture_error = self
            .capture_error
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .is_some();

        let _ = self.stop_tx.send(true);

        for mut handle in self.capture_handles {
            if tokio::time::timeout(Duration::from_secs(5), &mut handle)
                .await
                .is_err()
            {
                tracing::warn!("Meeting capture task timed out during stop; aborting");
                handle.abort();
                let _ = handle.await;
            }
        }

        let mut incomplete = had_capture_error;
        let mut segments = match tokio::time::timeout(
            Duration::from_secs(90),
            &mut self.worker_handle,
        )
        .await
        {
            Ok(Ok(segs)) => segs,
            Ok(Err(e)) => {
                incomplete = true;
                tracing::error!("Meeting worker panicked: {}; recovering from JSONL log", e);
                writer::load_segments(&self.raw_log_path).unwrap_or_default()
            }
            Err(_) => {
                incomplete = true;
                tracing::warn!(
                        "Meeting worker drain timed out after 90s; aborting worker and recovering from JSONL log"
                    );
                self.worker_handle.abort();
                let _ = self.worker_handle.await;
                writer::load_segments(&self.raw_log_path).unwrap_or_default()
            }
        };

        writer::sort_segments(&mut segments);

        let status = if incomplete {
            "incomplete"
        } else {
            "completed"
        };
        let meta = MeetingMeta {
            schema: writer::MEETING_SCHEMA.to_string(),
            id: self.id.clone(),
            started_at: self.started_at,
            ended_at,
            duration_sec,
            source_app: self.source_app,
            title: self.title,
            language: self.language,
            stt_engine: self.stt_engine,
            dictionary_applied: self.dictionary_applied,
            segment_count: segments.len(),
            status: status.to_string(),
            raw_log: self.raw_log_path.clone(),
        };

        let markdown = writer::render_markdown(&meta, &segments);
        let markdown_path =
            writer::write_markdown_atomic(&self.output_dir, &self.filename, &markdown)
                .context("writing final meeting markdown")?;

        tracing::info!(
            "Meeting session saved: path={} segments={} duration={}s status={}",
            markdown_path.display(),
            segments.len(),
            duration_sec,
            status
        );

        Ok(MeetingResult {
            id: self.id,
            markdown_path,
            segment_count: segments.len(),
            duration_sec,
            incomplete,
        })
    }
}

fn has_words(text: &str) -> bool {
    text.chars().any(char::is_alphanumeric)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::AudioData;
    use async_trait::async_trait;

    struct StubRecognizer;

    #[async_trait]
    impl SpeechRecognizer for StubRecognizer {
        async fn transcribe(&self, audio: &AudioData) -> Result<String> {
            let amp = audio.samples.first().copied().unwrap_or(0.0);
            if amp > 0.4 {
                Ok("ラストでウブンツ対応を進める".to_string())
            } else {
                Ok("パイプワイヤーの検証お願いします".to_string())
            }
        }

        fn set_prompt_hint(&self, _hint: &str) {}
    }

    #[tokio::test]
    async fn meeting_pipeline_merges_speakers_applies_dictionary_and_writes_no_wav() {
        let tmp = std::env::temp_dir().join(format!("koe-meeting-e2e-{}", uuid::Uuid::new_v4()));
        let out_dir = tmp.join("meetings");
        let logs_dir = tmp.join("logs");

        let mut dict = Dictionary::default();
        dict.terms.insert("ラスト".to_string(), "Rust".to_string());
        dict.terms
            .insert("ウブンツ".to_string(), "Ubuntu".to_string());
        dict.terms
            .insert("パイプワイヤー".to_string(), "PipeWire".to_string());

        let (chunk_tx, mut chunk_rx) = mpsc::channel::<recorder::AudioChunk>(8);
        chunk_tx
            .send(recorder::AudioChunk {
                speaker: Speaker::Others,
                start_sec: 20.0,
                end_sec: 23.0,
                audio: AudioData {
                    samples: vec![0.2; 16_000],
                    sample_rate: 16_000,
                },
            })
            .await
            .unwrap();
        chunk_tx
            .send(recorder::AudioChunk {
                speaker: Speaker::Me,
                start_sec: 5.0,
                end_sec: 8.0,
                audio: AudioData {
                    samples: vec![0.5; 16_000],
                    sample_rate: 16_000,
                },
            })
            .await
            .unwrap();
        drop(chunk_tx);

        let recognizer: Arc<dyn SpeechRecognizer> = Arc::new(StubRecognizer);
        let started = ZonedDateTime::now();
        let (id, filename) = writer::build_meeting_id_and_filename(&started, "google-chrome");
        let raw_log_path = logs_dir.join(format!("{}.jsonl", id));

        let mut segments = Vec::new();
        let mut seq = 0u64;
        while let Some(chunk) = chunk_rx.recv().await {
            let raw = recognizer.transcribe(&chunk.audio).await.unwrap();
            let text = dict.apply_terms(raw.trim());
            seq += 1;
            let seg = MeetingSegment {
                seq,
                speaker: chunk.speaker,
                start_sec: chunk.start_sec,
                end_sec: chunk.end_sec,
                raw_text: raw,
                text,
            };
            writer::append_segment(&raw_log_path, &seg).unwrap();
            segments.push(seg);
        }

        writer::sort_segments(&mut segments);
        let meta = MeetingMeta {
            schema: writer::MEETING_SCHEMA.to_string(),
            id: id.clone(),
            started_at: started,
            ended_at: ZonedDateTime::now(),
            duration_sec: 30,
            source_app: "google-chrome".to_string(),
            title: "テスト会議".to_string(),
            language: "ja".to_string(),
            stt_engine: "whisper_local".to_string(),
            dictionary_applied: true,
            segment_count: segments.len(),
            status: "completed".to_string(),
            raw_log: raw_log_path.clone(),
        };
        let md = writer::render_markdown(&meta, &segments);
        let md_path = writer::write_markdown_atomic(&out_dir, &filename, &md).unwrap();

        let saved = std::fs::read_to_string(&md_path).unwrap();
        assert!(saved.contains("status: \"completed\""));
        let pos_me = saved
            .find("- [00:05] **自分**: RustでUbuntu対応を進める")
            .expect("Me line with dictionary applied missing");
        let pos_others = saved
            .find("- [00:20] **相手**: PipeWireの検証お願いします")
            .expect("Others line with dictionary applied missing");
        assert!(
            pos_me < pos_others,
            "segments must be chronologically ordered"
        );

        for entry in std::fs::read_dir(&out_dir).unwrap() {
            let p = entry.unwrap().path();
            assert_ne!(p.extension().and_then(|e| e.to_str()), Some("wav"));
        }

        let latest = writer::latest_meeting(&out_dir).unwrap().unwrap();
        assert_eq!(latest.path, md_path);
        assert_eq!(latest.segment_count, 2);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
