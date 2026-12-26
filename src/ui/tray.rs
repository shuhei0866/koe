use ksni::menu::StandardItem;
use ksni::{Handle, OfflineReason, Tray, TrayMethods};

pub struct KoeTray {
    pub current_icon: String,
    pub is_meeting_recording: bool,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
}

impl Tray for KoeTray {
    fn id(&self) -> String {
        "koe".to_string()
    }

    fn icon_name(&self) -> String {
        self.current_icon.clone()
    }

    fn title(&self) -> String {
        "koe".to_string()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        if self.is_meeting_recording {
            ksni::ToolTip {
                title: "koe - 会議録音中".to_string(),
                description: "通常の音声入力は一時停止しています".to_string(),
                icon_name: "media-record".to_string(),
                icon_pixmap: Vec::new(),
            }
        } else {
            ksni::ToolTip {
                title: "koe - 音声入力".to_string(),
                description: String::new(),
                icon_name: String::new(),
                icon_pixmap: Vec::new(),
            }
        }
    }

    fn watcher_online(&self) {
        tracing::info!("System tray available; showing the icon");
    }

    fn watcher_offline(&self, reason: OfflineReason) -> bool {
        tracing::info!("No system tray right now; waiting for one ({reason:?})");
        true
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        let meeting_label = if self.is_meeting_recording {
            "会議の文字起こしを停止".to_string()
        } else {
            "会議の文字起こしを開始".to_string()
        };
        let is_meeting = self.is_meeting_recording;
        vec![
            StandardItem {
                label: meeting_label,
                activate: Box::new(move |_| {
                    std::thread::spawn(move || {
                        let req = if is_meeting {
                            crate::ipc::IpcRequest::MeetingStop
                        } else {
                            crate::ipc::IpcRequest::MeetingStart {
                                title: None,
                                source_app: Some("tray".to_string()),
                            }
                        };
                        if let Err(e) = crate::ipc::client::send_request(&req) {
                            tracing::error!("Tray meeting action failed: {:#}", e);
                        }
                    });
                }),
                ..Default::default()
            }
            .into(),
            ksni::MenuItem::Separator,
            StandardItem {
                label: "設定…".to_string(),
                activate: Box::new(|_| {
                    if let Ok(exe) = std::env::current_exe() {
                        let _ = std::process::Command::new(exe).arg("settings").spawn();
                    }
                }),
                ..Default::default()
            }
            .into(),
            ksni::MenuItem::Separator,
            StandardItem {
                label: "終了".to_string(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this.shutdown_tx.send(true);
                }),
                ..Default::default()
            }
            .into(),
        ]
    }
}

/// Map AppState string to system icon name.
pub fn icon_for_state(state: &str) -> &'static str {
    match state {
        "Idle" => "audio-input-microphone",
        "Recording" | "MeetingRecording" => "media-record",
        "Processing" => "emblem-synchronizing",
        "Typing" => "input-keyboard",
        _ => "audio-input-microphone",
    }
}

/// Update the tray icon to reflect the current state.
pub async fn update_tray_icon(handle: &Handle<KoeTray>, state: &str) {
    let icon = icon_for_state(state).to_string();
    let is_meeting = state == "MeetingRecording";
    handle
        .update(|tray| {
            tray.current_icon = icon;
            tray.is_meeting_recording = is_meeting;
        })
        .await;
}

/// Start the system tray icon and return the handle for dynamic updates.
///
/// GNOME takes the tray away while the screen is locked, so Koe may start
/// before there is one. The icon then appears as soon as the tray does.
pub async fn start_tray(
    shutdown_tx: tokio::sync::watch::Sender<bool>,
) -> Result<Handle<KoeTray>, ksni::Error> {
    let tray = KoeTray {
        current_icon: "audio-input-microphone".to_string(),
        is_meeting_recording: false,
        shutdown_tx,
    };
    let handle = tray.assume_sni_available(true).spawn().await?;
    tracing::info!("System tray service started");
    Ok(handle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_shutdown_tx() -> tokio::sync::watch::Sender<bool> {
        let (tx, _rx) = tokio::sync::watch::channel(false);
        tx
    }

    #[test]
    fn test_icon_for_state() {
        assert_eq!(icon_for_state("Idle"), "audio-input-microphone");
        assert_eq!(icon_for_state("Recording"), "media-record");
        assert_eq!(icon_for_state("Processing"), "emblem-synchronizing");
        assert_eq!(icon_for_state("Typing"), "input-keyboard");
        assert_eq!(icon_for_state("unknown"), "audio-input-microphone");
    }

    #[test]
    fn test_icon_for_state_empty_string() {
        assert_eq!(icon_for_state(""), "audio-input-microphone");
    }

    #[test]
    fn test_koe_tray_initial_icon() {
        let tray = KoeTray {
            current_icon: "audio-input-microphone".to_string(),
            is_meeting_recording: false,
            shutdown_tx: make_shutdown_tx(),
        };
        assert_eq!(tray.icon_name(), "audio-input-microphone");
    }

    #[test]
    fn test_koe_tray_custom_icon() {
        let tray = KoeTray {
            current_icon: "media-record".to_string(),
            is_meeting_recording: false,
            shutdown_tx: make_shutdown_tx(),
        };
        assert_eq!(tray.icon_name(), "media-record");
    }

    #[test]
    fn test_koe_tray_id() {
        let tray = KoeTray {
            current_icon: String::new(),
            is_meeting_recording: false,
            shutdown_tx: make_shutdown_tx(),
        };
        assert_eq!(tray.id(), "koe");
    }

    #[test]
    fn test_koe_tray_title() {
        let tray = KoeTray {
            current_icon: String::new(),
            is_meeting_recording: false,
            shutdown_tx: make_shutdown_tx(),
        };
        assert_eq!(tray.title(), "koe");
    }

    #[test]
    fn test_koe_tray_tooltip() {
        let tray = KoeTray {
            current_icon: String::new(),
            is_meeting_recording: false,
            shutdown_tx: make_shutdown_tx(),
        };
        let tip = tray.tool_tip();
        assert_eq!(tip.title, "koe - 音声入力");
    }

    #[test]
    fn test_koe_tray_meeting_recording_tooltip() {
        let (tx, _rx) = tokio::sync::watch::channel(false);
        let tray = KoeTray {
            current_icon: icon_for_state("MeetingRecording").to_string(),
            is_meeting_recording: true,
            shutdown_tx: tx,
        };
        assert_eq!(tray.icon_name(), "media-record");
        let tt = tray.tool_tip();
        assert!(tt.title.contains("会議録音中"));
        assert!(!tt.description.is_empty());
    }

    /// Stands in for the tray of the desktop and reports who registers.
    struct Watcher(tokio::sync::mpsc::UnboundedSender<String>);

    #[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
    impl Watcher {
        fn register_status_notifier_item(&self, service: String) {
            let _ = self.0.send(service);
        }
    }

    #[tokio::test]
    #[ignore = "needs a D-Bus session without a tray: dbus-run-session cargo test tray -- --ignored"]
    async fn icon_appears_when_the_tray_starts_after_koe() {
        let handle = start_tray(make_shutdown_tx()).await.unwrap();
        update_tray_icon(&handle, "Recording").await;

        let (seen, mut registered) = tokio::sync::mpsc::unbounded_channel();
        let _tray = zbus::connection::Builder::session()
            .serve_at("/StatusNotifierWatcher", Watcher(seen))
            .name("org.kde.StatusNotifierWatcher")
            .build()
            .await
            .unwrap();

        let item = tokio::time::timeout(std::time::Duration::from_secs(5), registered.recv())
            .await
            .expect("the icon was not registered");
        assert!(item.is_some());
        handle.shutdown().await;
    }
}
