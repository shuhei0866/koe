//! Consent-based GNOME Wayland input; no raw-device or compositor bypasses.
use anyhow::{Context, Result};
use ashpd::desktop::{
    clipboard::{Clipboard, RequestClipboardOptions, SetSelectionOptions},
    global_shortcuts::{BindShortcutsOptions, GlobalShortcuts, NewShortcut},
    remote_desktop::{
        DeviceType, KeyState, NotifyKeyboardKeysymOptions, RemoteDesktop, SelectDevicesOptions,
        StartOptions,
    },
    CreateSessionOptions, PersistMode, ResponseError, Session,
};
use futures_util::StreamExt;
use std::{
    collections::HashMap,
    sync::{mpsc, Arc},
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    sync::{Mutex, OnceCell},
};

use crate::{
    config::{HotkeyMode, WaylandPasteShortcut},
    hotkey::HotkeyEvent,
    portal_token::TokenStore,
};

pub const APP_ID: &str = "io.github.shuhei0866.koe";
const SHORTCUT_ID: &str = "dictation";
static CONNECTION: OnceCell<zbus::Connection> = OnceCell::const_new();
/// The live keyboard session, or `None` while (re)connecting or after giving up.
static KEYBOARD: Mutex<Option<Arc<PortalKeyboard>>> = Mutex::const_new(None);

/// First retry delay after a failed or closed portal session; doubles per failure.
const RECONNECT_BASE_DELAY: Duration = Duration::from_secs(2);
const RECONNECT_MAX_DELAY: Duration = Duration::from_secs(60);
/// Consecutive failed attempts before giving up until an explicit restart.
const RECONNECT_MAX_FAILURES: u32 = 6;
/// How long closing a portal session may hold up shutdown or a reconnect.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// A failure that retrying cannot fix without the user's involvement, such as a
/// declined permission dialog. Retrying would only show the dialog again.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct Permanent(String);

/// The portal closed the keyboard session. GNOME does this when the screen
/// locks and when the user stops remote control from the top bar.
#[derive(Debug, thiserror::Error)]
#[error("the portal closed the keyboard session")]
struct KeyboardClosed;

fn is_permanent(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<Permanent>().is_some()
            || cause
                .downcast_ref::<ashpd::Error>()
                .is_some_and(is_permanent_portal_error)
    })
}

/// Portal answers that stay the same however often we ask: a declined dialog,
/// a desktop without the portal (or with too old a version), or a request the
/// portal rejects outright. Transport failures and `ResponseError::Other` are
/// left to the reconnect loop, because a restarting portal produces those.
fn is_permanent_portal_error(error: &ashpd::Error) -> bool {
    use ashpd::{Error, PortalError};
    matches!(
        error,
        Error::Response(ResponseError::Cancelled)
            | Error::PortalNotFound(_)
            | Error::RequiresVersion(..)
            | Error::InvalidAppID
            | Error::Portal(
                PortalError::Cancelled(_)
                    | PortalError::NotAllowed(_)
                    | PortalError::InvalidArgument(_)
            )
    )
}

/// Classify a failed `Registry.Register` call. A D-Bus method error is the
/// portal's answer (typically: no desktop file for `APP_ID`) and will not
/// change on retry; anything else is a transport failure, such as the portal
/// restarting mid-call, and is worth retrying.
fn registration_error(error: zbus::Error) -> anyhow::Error {
    match error {
        // zbus 6 reports error replies named by `fdo::Error` (such as
        // UnknownObject) as `Error::FDO` and all other error replies as
        // `MethodError`; both are the portal's answer.
        zbus::Error::MethodError(..) | zbus::Error::FDO(..) => Permanent(format!(
            "registering Koe desktop identity; install its desktop file first: {error}"
        ))
        .into(),
        other => anyhow::Error::from(other).context("registering Koe desktop identity"),
    }
}

/// The portal must grant exactly what we asked for: a keyboard, no screen
/// streams, and the clipboard. Anything else is the user's choice in the
/// dialog, so asking again would only repeat it.
fn ensure_keyboard_only_grant(
    devices: DeviceType,
    has_streams: bool,
    clipboard_enabled: bool,
) -> Result<()> {
    if devices != DeviceType::KEYBOARD || has_streams || !clipboard_enabled {
        return Err(Permanent(
            "Portal did not grant keyboard-only input and clipboard access".into(),
        )
        .into());
    }
    Ok(())
}

fn reconnect_delay(failures: u32) -> Duration {
    let factor = 1u32 << failures.saturating_sub(1).min(5);
    (RECONNECT_BASE_DELAY * factor).min(RECONNECT_MAX_DELAY)
}

fn wayland_session(session: Option<&str>, display: Option<&str>) -> bool {
    match session {
        Some("wayland") => true,
        Some("x11") => false,
        _ => display.is_some_and(|value| !value.is_empty()),
    }
}

pub fn is_wayland() -> bool {
    wayland_session(
        std::env::var("XDG_SESSION_TYPE").ok().as_deref(),
        std::env::var("WAYLAND_DISPLAY").ok().as_deref(),
    )
}

async fn connection() -> Result<&'static zbus::Connection> {
    let connection = CONNECTION
        .get_or_try_init(|| async {
            zbus::Connection::session()
                .await
                .context("connecting to desktop session bus")
        })
        .await?;
    ensure_registered(connection).await?;
    Ok(connection)
}

/// Register Koe's desktop identity with the current portal process.
///
/// The registration belongs to the portal process, not to our connection, so a
/// restarted portal needs it again before any new session is created.
async fn ensure_registered(connection: &zbus::Connection) -> Result<()> {
    static REGISTERED_OWNER: Mutex<Option<String>> = Mutex::const_new(None);
    let owner = portal_owner(connection).await?;
    let mut registered = REGISTERED_OWNER.lock().await;
    if registered.as_deref() == Some(owner.as_str()) {
        return Ok(());
    }
    let registry = zbus::Proxy::new(
        connection,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.host.portal.Registry",
    )
    .await?;
    let options: HashMap<&str, zbus::Variant<'_>> = HashMap::new();
    registry
        .call::<_, _, ()>("Register", &(APP_ID, options))
        .await
        .map_err(registration_error)?;
    *registered = Some(owner);
    Ok(())
}

struct PortalKeyboard {
    desktop: RemoteDesktop,
    session: Arc<Session<RemoteDesktop>>,
    clipboard: Arc<Clipboard>,
    text: Arc<Mutex<String>>,
    paste_lock: Mutex<()>,
}

impl PortalKeyboard {
    async fn new() -> Result<Self> {
        let desktop = RemoteDesktop::with_connection(connection().await?.clone()).await?;
        let session = Arc::new(
            desktop
                .create_session(CreateSessionOptions::default())
                .await?,
        );
        let result = Self::initialize(desktop, session.clone()).await;
        if result.is_err() {
            close_without_restart(session.as_ref()).await;
        }
        result
    }

    async fn initialize(
        desktop: RemoteDesktop,
        session: Arc<Session<RemoteDesktop>>,
    ) -> Result<Self> {
        let store = TokenStore::for_user();
        let token = store.load();
        // The portal ignores a token it no longer knows and shows the dialog.
        desktop
            .select_devices(
                &session,
                SelectDevicesOptions::default()
                    .set_devices(DeviceType::KEYBOARD)
                    .set_persist_mode(PersistMode::ExplicitlyRevoked)
                    .set_restore_token(token.as_deref()),
            )
            .await?
            .response()?;
        let clipboard = Arc::new(Clipboard::with_connection(connection().await?.clone()).await?);
        clipboard
            .request(&session, RequestClipboardOptions::default())
            .await?;
        if token.is_some() {
            tracing::info!("Restoring the remembered Wayland input permission");
        } else {
            tracing::info!("Waiting for keyboard-only Wayland input permission");
        }
        let selected = desktop
            .start(&session, None, StartOptions::default())
            .await?
            .response()?;
        // `PortalKeyboard::new` closes the session on any error. Closing here
        // with `?` would let a failed close replace this permanent refusal
        // with a retryable error and show the dialog again.
        let grant = ensure_keyboard_only_grant(
            selected.devices(),
            !selected.streams().is_empty(),
            selected.is_clipboard_enabled(),
        );
        // A token works once, so store the one that came with this grant.
        store.update(grant.is_ok(), selected.restore_token());
        grant?;
        tracing::info!("Wayland keyboard input permission granted");
        let text = Arc::new(Mutex::new(String::new()));
        let server_clipboard = clipboard.clone();
        let server_session = session.clone();
        let server_text = text.clone();
        let session_id = serde_json::to_value(session.as_ref())?;
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<Result<()>>();
        tokio::spawn(async move {
            let mut transfers = match server_clipboard
                .receive_selection_transfer::<RemoteDesktop>()
                .await
            {
                Ok(stream) => Box::pin(stream),
                Err(error) => {
                    let _ = ready_tx.send(Err(error.into()));
                    return;
                }
            };
            let mut closed = match server_session.receive_closed().await {
                Ok(stream) => stream,
                Err(error) => {
                    let _ = ready_tx.send(Err(error.into()));
                    return;
                }
            };
            let _ = ready_tx.send(Ok(()));
            loop {
                let transfer = tokio::select! {
                    transfer = transfers.next() => match transfer { Some(t) => t, None => break },
                    _ = closed.next() => break,
                };
                let (owner, mime, serial) = transfer;
                if !serde_json::to_value(&owner).is_ok_and(|value| value == session_id) {
                    continue;
                }
                let result: Result<()> = async {
                    anyhow::ensure!(
                        TEXT_MIMES.contains(&mime.as_str()),
                        "Unsupported clipboard format"
                    );
                    let text = server_text.lock().await.clone();
                    let fd: std::os::fd::OwnedFd = server_clipboard
                        .selection_write(&server_session, serial)
                        .await?
                        .into();
                    let mut file = tokio::fs::File::from_std(std::fs::File::from(fd));
                    tokio::time::timeout(Duration::from_secs(5), file.write_all(text.as_bytes()))
                        .await??;
                    file.shutdown().await?;
                    Ok(())
                }
                .await;
                let _ = server_clipboard
                    .selection_write_done(&server_session, serial, result.is_ok())
                    .await;
                if let Err(error) = result {
                    tracing::warn!("Wayland clipboard transfer failed: {error}");
                }
            }
        });
        ready_rx.await??;
        Ok(Self {
            desktop,
            session,
            clipboard,
            text,
            paste_lock: Mutex::new(()),
        })
    }
}

/// The keyboard session owned by `run_hotkeys`. Pasting never opens a session
/// itself, so typing cannot cause extra permission dialogs or silently fall
/// back to XWayland.
async fn keyboard() -> Result<Arc<PortalKeyboard>> {
    KEYBOARD.lock().await.clone().ok_or_else(|| {
        anyhow::anyhow!("Wayland input is not connected; the transcript remains in history")
    })
}

fn is_gnome() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .split(':')
        .any(|name| name == "GNOME")
}

async fn screen_saver(connection: &zbus::Connection) -> Result<zbus::Proxy<'static>> {
    Ok(zbus::Proxy::new(
        connection,
        "org.gnome.ScreenSaver",
        "/org/gnome/ScreenSaver",
        "org.gnome.ScreenSaver",
    )
    .await?)
}

/// Whether the user, rather than the lock screen, closed the keyboard session.
///
/// Watches the lock state for the whole `delay`: the lock screen may come up
/// after the session closed, and the user may unlock again before the reconnect.
async fn stopped_by_user(connection: &zbus::Connection, delay: Duration) -> Result<bool> {
    let saver = screen_saver(connection).await?;
    let mut changes = saver.receive_signal("ActiveChanged").await?;
    if saver.call::<_, _, bool>("GetActive", &()).await? {
        return Ok(false);
    }
    let locked = async {
        while let Some(change) = changes.next().await {
            if change.body().deserialize::<bool>()? {
                return anyhow::Ok(());
            }
        }
        anyhow::bail!("Lock-state connection closed")
    };
    match tokio::time::timeout(delay, locked).await {
        Ok(result) => result.map(|()| false),
        // Ask once more: a desktop that is going away no longer answers.
        Err(_) => Ok(!saver.call::<_, _, bool>("GetActive", &()).await?),
    }
}

/// Forget the remembered permission if the user took it back.
///
/// Without this, stopping Koe from the top bar would only last until the
/// reconnect, which would restore the permission without asking. If the lock
/// state is unknown, the permission is kept.
async fn forget_permission_if_stopped(
    connection: &zbus::Connection,
    store: &TokenStore,
    delay: Duration,
) {
    if matches!(stopped_by_user(connection, delay).await, Ok(true)) {
        tracing::info!("Wayland input was stopped; asking for permission again");
        if let Err(error) = store.forget() {
            tracing::warn!("Could not forget the remembered Wayland permission: {error}");
        }
    }
}

async fn wait_for_unlocked_session() -> Result<()> {
    if !is_gnome() {
        return Ok(());
    }
    let saver = screen_saver(connection().await?).await?;
    let mut changes = saver.receive_signal("ActiveChanged").await?;
    let mut reported = false;
    while saver.call::<_, _, bool>("GetActive", &()).await? {
        if !reported {
            tracing::info!(
                "Waiting for the user to unlock GNOME before requesting Wayland input permission"
            );
            reported = true;
        }
        anyhow::ensure!(
            changes.next().await.is_some(),
            "Lock-state connection closed"
        );
    }
    Ok(())
}

const TEXT_MIMES: &[&str] = &["text/plain;charset=utf-8", "text/plain"];

fn validate_text(text: &str) -> Result<()> {
    anyhow::ensure!(
        !text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')),
        "Wayland paste rejects non-text control characters; the transcript remains in history"
    );
    Ok(())
}

fn paste_keys(shortcut: WaylandPasteShortcut) -> &'static [i32] {
    match shortcut {
        // Callers resolve Auto first (input::resolve_wayland_paste_shortcut);
        // treat an unresolved Auto like the GUI default.
        WaylandPasteShortcut::Auto | WaylandPasteShortcut::CtrlV => &[0xffe3, 0x76],
        WaylandPasteShortcut::CtrlShiftV => &[0xffe3, 0xffe1, 0x76],
    }
}

pub async fn paste_text(text: &str, shortcut: WaylandPasteShortcut) -> Result<()> {
    validate_text(text)?;
    if text.is_empty() {
        return Ok(());
    }
    let keyboard = keyboard().await?;
    let _guard = keyboard.paste_lock.lock().await;
    *keyboard.text.lock().await = text.to_owned();
    keyboard
        .clipboard
        .set_selection(
            &keyboard.session,
            SetSelectionOptions::default().set_mime_types(TEXT_MIMES),
        )
        .await?;
    let mut pressed_keys = Vec::new();
    let mut result = Ok(());
    for &symbol in paste_keys(shortcut) {
        // Track even a failed request: the compositor may have received it.
        pressed_keys.push(symbol);
        if let Err(error) = keyboard
            .desktop
            .notify_keyboard_keysym(
                &keyboard.session,
                symbol,
                KeyState::Pressed,
                NotifyKeyboardKeysymOptions::default(),
            )
            .await
        {
            result = Err(anyhow::Error::from(error));
            break;
        }
    }
    for symbol in pressed_keys.into_iter().rev() {
        let released = keyboard
            .desktop
            .notify_keyboard_keysym(
                &keyboard.session,
                symbol,
                KeyState::Released,
                NotifyKeyboardKeysymOptions::default(),
            )
            .await;
        if let Err(error) = released {
            if result.is_ok() {
                result = Err(error.into());
            }
        }
    }
    result.context("pasting Wayland text")
}

#[derive(Default)]
struct ShortcutState {
    down: bool,
    recording: bool,
}

impl ShortcutState {
    fn event(&mut self, mode: &HotkeyMode, pressed: bool) -> Option<HotkeyEvent> {
        if self.down == pressed {
            return None;
        }
        self.down = pressed;
        if pressed {
            self.recording = if *mode == HotkeyMode::PushToTalk {
                true
            } else {
                !self.recording
            };
            Some(if self.recording {
                HotkeyEvent::RecordStart
            } else {
                HotkeyEvent::RecordStop
            })
        } else if *mode == HotkeyMode::PushToTalk && self.recording {
            self.recording = false;
            Some(HotkeyEvent::RecordStop)
        } else {
            None
        }
    }
}

/// Keys that GNOME cannot use as a voice shortcut on their own: it either keeps
/// them for itself (Super opens the overview) or never reports their release.
const MODIFIER_KEYS: [&str; 11] = [
    "Super_L",
    "Super_R",
    "Alt_L",
    "Alt_R",
    "Control_L",
    "Control_R",
    "Shift_L",
    "Shift_R",
    "Meta_L",
    "Meta_R",
    "ISO_Level3_Shift",
];

/// The modifier key a shortcut ends in, read from the portal's description of
/// the bound trigger ("Press Super_R", 「Super_R を押す」). The description is
/// localized, but the key name inside it is not. Modifiers held with another key
/// are written differently (`<Super>`), so they do not match.
fn modifier_trigger(description: &str) -> Option<&'static str> {
    MODIFIER_KEYS
        .into_iter()
        .find(|key| description.contains(key))
}

/// Tell the user, once per run, that the bound key cannot work on GNOME.
///
/// GNOME stores the key at the first registration and ignores later changes to
/// Koe's config, so only the user can change it, in GNOME Settings.
fn warn_about_modifier_key(connection: &zbus::Connection, key: &'static str) {
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| {
        tracing::warn!(
            "The desktop bound voice input to {key} alone, which GNOME cannot use: recording \
             will not start, or will not stop. Pick another key, such as F9, in GNOME Settings \
             > Keyboard > View and Customize Shortcuts"
        );
        let connection = connection.clone();
        tokio::spawn(async move {
            let body = format!(
                "今のキー（{key}）では、録音が始まらないか、止まらなくなります。GNOME の「設定」→\
                 「キーボード」→「ショートカットの表示とカスタマイズ」で、F9 などに変えてください。"
            );
            let sent = tokio::time::timeout(
                Duration::from_secs(2),
                connection.call_method(
                    Some("org.freedesktop.Notifications"),
                    "/org/freedesktop/Notifications",
                    Some("org.freedesktop.Notifications"),
                    "Notify",
                    &(
                        "Koe",
                        0u32,
                        "audio-input-microphone",
                        "Koe — 録音のキーを変えてください",
                        body,
                        Vec::<String>::new(),
                        HashMap::<String, zbus::Variant>::new(),
                        -1i32,
                    ),
                ),
            )
            .await;
            if !matches!(sent, Ok(Ok(_))) {
                tracing::debug!("Could not show the shortcut key notification");
            }
        });
    });
}

fn preferred_trigger(key: &str) -> &str {
    match key {
        "ScrollLock" => "Scroll_Lock",
        "PrintScreen" => "Print",
        other => other,
    }
}

pub async fn run_hotkeys(
    mode: HotkeyMode,
    key: String,
    sender: mpsc::Sender<HotkeyEvent>,
) -> Result<()> {
    let mut failures = 0u32;
    loop {
        let mut ready = false;
        let error = connect_and_listen(&mode, &key, &sender, &mut ready)
            .await
            .unwrap_err();
        if is_permanent(&error) {
            return Err(error.context("restart Koe to retry"));
        }
        // A session that reached the ready state worked; its closure starts a
        // fresh retry budget instead of counting toward giving up.
        failures = if ready { 1 } else { failures + 1 };
        if failures > RECONNECT_MAX_FAILURES {
            return Err(error.context(format!(
                "gave up after {RECONNECT_MAX_FAILURES} reconnection attempts; restart Koe to retry"
            )));
        }
        let delay = reconnect_delay(failures);
        tracing::warn!(
            "Wayland voice input disconnected: {error:#}; reconnecting in {}s (attempt {failures}/{RECONNECT_MAX_FAILURES})",
            delay.as_secs()
        );
        let reconnect_at = tokio::time::Instant::now() + delay;
        if is_gnome() && error.chain().any(|cause| cause.is::<KeyboardClosed>()) {
            if let Ok(connection) = connection().await {
                forget_permission_if_stopped(connection, &TokenStore::for_user(), delay).await;
            }
        }
        tokio::time::sleep_until(reconnect_at).await;
    }
}

/// Open the keyboard and shortcut sessions and forward shortcut events until
/// either session ends. Always returns the reason it stopped.
async fn connect_and_listen(
    mode: &HotkeyMode,
    key: &str,
    sender: &mpsc::Sender<HotkeyEvent>,
    ready: &mut bool,
) -> Result<std::convert::Infallible> {
    wait_for_unlocked_session().await?;
    let keyboard = Arc::new(PortalKeyboard::new().await?);
    *KEYBOARD.lock().await = Some(keyboard.clone());
    let result = shortcut_loop(&keyboard, mode, key, sender, ready).await;
    KEYBOARD.lock().await.take();
    // Revocation or a failed bind must not leave an unused control session alive.
    close_without_restart(keyboard.session.as_ref()).await;
    result
}

async fn shortcut_loop(
    keyboard: &PortalKeyboard,
    mode: &HotkeyMode,
    key: &str,
    sender: &mpsc::Sender<HotkeyEvent>,
    ready: &mut bool,
) -> Result<std::convert::Infallible> {
    let portal = GlobalShortcuts::with_connection(connection().await?.clone()).await?;
    let session = portal
        .create_session(CreateSessionOptions::default())
        .await?;
    let result = shortcut_events(keyboard, &portal, &session, mode, key, sender, ready).await;
    close_without_restart(&session).await;
    result
}

async fn shortcut_events(
    keyboard: &PortalKeyboard,
    portal: &GlobalShortcuts,
    session: &Session<GlobalShortcuts>,
    mode: &HotkeyMode,
    key: &str,
    sender: &mpsc::Sender<HotkeyEvent>,
    ready: &mut bool,
) -> Result<std::convert::Infallible> {
    let session_id: String = serde_json::from_value(serde_json::to_value(session)?)?;
    // One subscription preserves D-Bus arrival order. Selecting between two
    // per-member streams can observe a queued release before its press.
    let conn = connection().await?;
    let mut signals = ordered_shortcut_signals(conn).await?;
    let mut closed = session.receive_closed().await?;
    let mut keyboard_closed = keyboard.session.receive_closed().await?;
    // A crashed or restarted portal never sends Closed; its sessions just
    // vanish with the old bus name owner.
    let mut owner_changed = zbus::fdo::DBusProxy::new(conn)
        .await?
        .receive_name_owner_changed_with_args(&[(0, "org.freedesktop.portal.Desktop")])
        .await?;
    tracing::info!("Waiting for Wayland voice shortcut permission");
    let shortcuts = [
        NewShortcut::new(SHORTCUT_ID, "音声入力を録音").preferred_trigger(preferred_trigger(key))
    ];
    let bound = portal
        .bind_shortcuts(session, &shortcuts, None, BindShortcutsOptions::default())
        .await?
        .response()?;
    tracing::info!("Wayland voice shortcut ready");
    if is_gnome() {
        let modifier = bound
            .shortcuts()
            .iter()
            .filter(|shortcut| shortcut.id() == SHORTCUT_ID)
            .find_map(|shortcut| modifier_trigger(shortcut.trigger_description()));
        if let Some(key) = modifier {
            warn_about_modifier_key(conn, key);
        }
    }
    *ready = true;
    let mut state = ShortcutState::default();
    let reason: anyhow::Error = loop {
        let pressed = tokio::select! {
            signal = signals.next() => match signal {
                Some(Ok(message)) => match shortcut_signal(&message, &session_id) {
                    Ok(Some(pressed)) => pressed,
                    Ok(None) => continue,
                    Err(error) => break anyhow::anyhow!("invalid shortcut signal: {error}"),
                },
                Some(Err(error)) => break anyhow::anyhow!("shortcut connection failed: {error}"),
                None => break anyhow::anyhow!("shortcut signal stream ended"),
            },
            _ = closed.next() => break anyhow::anyhow!("the portal closed the shortcut session"),
            _ = keyboard_closed.next() => break KeyboardClosed.into(),
            _ = owner_changed.next() => break anyhow::anyhow!("the portal service restarted"),
        };
        if let Some(event) = state.event(mode, pressed) {
            if sender.send(event).is_err() {
                return Err(Permanent("recording event receiver disconnected".into()).into());
            }
        }
    };
    if state.recording {
        let _ = sender.send(HotkeyEvent::RecordStop);
    }
    Err(reason.context("Wayland shortcut session ended"))
}

/// Unique bus name of the running portal, starting it first if needed.
///
/// `GetNameOwner` alone does not activate a service. After a login, the portal
/// can fail to start (it was activated before the graphical session was ready)
/// and stays down until something activates it again.
async fn portal_owner(connection: &zbus::Connection) -> Result<String> {
    let bus = zbus::fdo::DBusProxy::new(connection).await?;
    let name: zbus::names::BusName<'_> = "org.freedesktop.portal.Desktop".try_into()?;
    if let zbus::names::BusName::WellKnown(ref well_known) = name {
        if let Err(e) = bus.start_service_by_name(well_known.clone(), 0).await {
            tracing::debug!("Could not start the portal service: {}", e);
        }
    }
    Ok(bus.get_name_owner(name).await?.to_string())
}

/// Close a portal session without ever starting the portal.
///
/// The call goes to the portal's unique bus name instead of its well-known
/// name. D-Bus activates services only through well-known names, so when the
/// portal has stopped (its sessions vanish with it) the call just fails rather
/// than starting a fresh portal. During logout such a fresh portal belonged to
/// the dying session and stayed stuck, so GNOME's screen recorder failed to
/// start in the next login.
async fn close_without_restart(session: &impl serde::Serialize) {
    let Some(connection) = CONNECTION.get() else {
        return;
    };
    let path = match serde_json::to_value(session).and_then(serde_json::from_value::<String>) {
        Ok(path) => path,
        Err(e) => {
            tracing::debug!("Could not read the portal session path: {}", e);
            return;
        }
    };
    if let Err(e) = close_at_owner(connection, &path).await {
        tracing::debug!("Portal session was not closed: {:#}", e);
    }
}

async fn close_at_owner(connection: &zbus::Connection, path: &str) -> Result<()> {
    let bus = zbus::fdo::DBusProxy::new(connection).await?;
    let name: zbus::names::BusName<'_> = "org.freedesktop.portal.Desktop".try_into()?;
    // Fails when nobody owns the name; unlike a call to the name, it never activates.
    let owner = bus.get_name_owner(name).await?;
    let path = zbus::ObjectPath::try_from(path)?;
    // A portal that is exiting may never answer; shutdown must not wait on it.
    tokio::time::timeout(
        CLOSE_TIMEOUT,
        connection.call_method(
            Some(owner.as_str()),
            path,
            Some("org.freedesktop.portal.Session"),
            "Close",
            &(),
        ),
    )
    .await
    .context("portal did not answer Close")??;
    Ok(())
}

async fn ordered_shortcut_signals(conn: &zbus::Connection) -> Result<zbus::MessageStream> {
    let owner = portal_owner(conn).await?;
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(owner.as_str())
        .path("/org/freedesktop/portal/desktop")
        .interface("org.freedesktop.portal.GlobalShortcuts")
        .build()?;
    Ok(zbus::MessageStream::for_match_rule(rule, conn, std::num::NonZeroUsize::new(64)).await?)
}

fn shortcut_signal(message: &zbus::Message, session_id: &str) -> Result<Option<bool>> {
    let header = message.header();
    let pressed = match header.member().map(|member| member.as_str()) {
        Some("Activated") => true,
        Some("Deactivated") => false,
        _ => return Ok(None),
    };
    let (session, shortcut, _timestamp, _options): (
        zbus::OwnedObjectPath,
        String,
        u64,
        HashMap<String, zbus::OwnedVariant>,
    ) = message.body().deserialize()?;
    Ok((session.as_str() == session_id && shortcut == SHORTCUT_ID).then_some(pressed))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct PrivateBus {
        child: std::process::Child,
        dir: std::path::PathBuf,
        address: String,
    }

    impl Drop for PrivateBus {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    impl PrivateBus {
        fn start() -> Self {
            use std::{
                io::{BufRead, BufReader},
                process::{Command, Stdio},
            };
            let dir =
                std::env::temp_dir().join(format!("koe-portal-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&dir).unwrap();
            let child = Command::new("dbus-daemon")
                .args([
                    "--session",
                    "--nofork",
                    "--print-address=1",
                    &format!("--address=unix:dir={}", dir.display()),
                ])
                .stdout(Stdio::piped())
                .spawn()
                .expect("dbus-daemon is a test dependency");
            let mut bus = PrivateBus {
                child,
                dir,
                address: String::new(),
            };
            let mut address = String::new();
            BufReader::new(bus.child.stdout.take().unwrap())
                .read_line(&mut address)
                .unwrap();
            bus.address = address.trim().to_owned();
            bus
        }

        async fn connect(&self) -> zbus::Connection {
            zbus::connection::Builder::address(self.address.as_str())
                .build()
                .await
                .unwrap()
        }

        /// A connection that owns the portal's bus name but serves nothing.
        async fn fake_portal(&self) -> zbus::Connection {
            let server = self.connect().await;
            server
                .request_name("org.freedesktop.portal.Desktop")
                .await
                .unwrap();
            server
        }
    }

    #[tokio::test]
    async fn closing_a_session_skips_a_stopped_portal_and_reaches_a_running_one() {
        // Without an owner the call fails instead of activating the portal.
        let bus = PrivateBus::start();
        let client = bus.connect().await;
        let path = "/org/freedesktop/portal/desktop/session/1_1/koe";
        let error = close_at_owner(&client, path).await.unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<zbus::fdo::Error>(),
                Some(zbus::fdo::Error::NameHasNoOwner(_))
            ),
            "{error:#}"
        );
        // With a running portal, Close is delivered to its unique name.
        let server = bus.fake_portal().await;
        let mut calls = zbus::MessageStream::for_match_rule(
            zbus::MatchRule::builder()
                .msg_type(zbus::message::Type::MethodCall)
                .member("Close")
                .build()
                .unwrap(),
            &server,
            None,
        )
        .await
        .unwrap();
        let closing = tokio::spawn(async move { close_at_owner(&client, path).await });
        let call = tokio::time::timeout(Duration::from_secs(5), calls.next())
            .await
            .expect("Close reached the portal")
            .unwrap()
            .unwrap();
        let header = call.header();
        assert_eq!(header.path().unwrap().as_str(), path);
        assert_eq!(
            header.destination().unwrap().to_string(),
            server.unique_name().unwrap().to_string()
        );
        closing.abort();
    }

    #[derive(Clone, Copy, Debug)]
    enum Screen {
        Locked,
        /// Locks and unlocks again before the reconnect delay ends.
        QuicklyUnlocked,
        Unlocked,
        GoingAway,
    }

    #[zbus::interface(name = "org.gnome.ScreenSaver")]
    impl Screen {
        async fn get_active(
            &self,
            #[zbus(signal_emitter)] emitter: zbus::object_server::SignalEmitter<'_>,
        ) -> zbus::fdo::Result<bool> {
            match self {
                Screen::Locked => Ok(true),
                Screen::Unlocked => Ok(false),
                Screen::GoingAway => Err(zbus::fdo::Error::Failed("shutting down".into())),
                Screen::QuicklyUnlocked => {
                    Self::active_changed(&emitter, true).await?;
                    Self::active_changed(&emitter, false).await?;
                    Ok(false)
                }
            }
        }

        #[zbus(signal)]
        async fn active_changed(
            emitter: &zbus::object_server::SignalEmitter<'_>,
            active: bool,
        ) -> zbus::Result<()>;
    }

    #[tokio::test]
    async fn only_stopping_koe_on_an_unlocked_desktop_forgets_the_permission() {
        const TOKEN: &str = "6f1c2a52-6c0e-4b4e-9d2a-0a4f5f0d7f11";
        for (screen, kept) in [
            (Screen::Locked, true),
            (Screen::QuicklyUnlocked, true),
            (Screen::Unlocked, false),
            (Screen::GoingAway, true),
        ] {
            let bus = PrivateBus::start();
            let store = TokenStore::at(bus.dir.join("token"));
            store.save(TOKEN).unwrap();
            let server = bus.connect().await;
            server
                .object_server()
                .at("/org/gnome/ScreenSaver", screen)
                .await
                .unwrap();
            server.request_name("org.gnome.ScreenSaver").await.unwrap();
            let client = bus.connect().await;
            forget_permission_if_stopped(&client, &store, Duration::from_millis(300)).await;
            assert_eq!(store.load().is_some(), kept, "{screen:?}");
        }
    }

    #[test]
    fn a_closed_keyboard_session_is_recognized_and_retried() {
        let error = anyhow::Error::from(KeyboardClosed).context("Wayland shortcut session ended");
        assert!(error.chain().any(|cause| cause.is::<KeyboardClosed>()));
        assert!(!is_permanent(&error));
        assert_eq!(
            format!("{error:#}"),
            "Wayland shortcut session ended: the portal closed the keyboard session"
        );
    }

    #[tokio::test]
    async fn dbus_subscription_keeps_a_queued_press_before_its_release() {
        let bus = PrivateBus::start();
        let server = bus.fake_portal().await;
        let client = bus.connect().await;
        let mut signals = ordered_shortcut_signals(&client).await.unwrap();
        const SESSION: &str = "/org/freedesktop/portal/desktop/session/test";
        // Queue the complete burst before polling the receiver. This also
        // checks the sender match and the real wire signature on a private bus.
        for member in ["Activated", "Deactivated", "Activated", "Deactivated"] {
            server
                .emit_signal(
                    None::<&str>,
                    "/org/freedesktop/portal/desktop",
                    "org.freedesktop.portal.GlobalShortcuts",
                    member,
                    &(
                        zbus::OwnedObjectPath::try_from(SESSION).unwrap(),
                        SHORTCUT_ID,
                        42u64,
                        HashMap::<String, zbus::OwnedVariant>::new(),
                    ),
                )
                .await
                .unwrap();
        }
        for expected in [true, false, true, false] {
            let message = tokio::time::timeout(Duration::from_secs(5), signals.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(shortcut_signal(&message, SESSION).unwrap(), Some(expected));
        }
    }

    fn signal(member: &str, session: &str, shortcut: &str) -> zbus::Message {
        zbus::Message::signal(
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.GlobalShortcuts",
            member,
        )
        .build(&(
            zbus::OwnedObjectPath::try_from(session).unwrap(),
            shortcut,
            42u64,
            HashMap::<String, zbus::OwnedVariant>::new(),
        ))
        .unwrap()
    }

    #[tokio::test]
    async fn queued_press_release_bursts_keep_both_edges_in_order() {
        const SESSION: &str = "/org/freedesktop/portal/desktop/session/test";
        for (mode, count) in [(HotkeyMode::PushToTalk, 4), (HotkeyMode::Toggle, 2)] {
            let mut signals = futures_util::stream::iter([
                signal("Activated", SESSION, SHORTCUT_ID),
                signal("Deactivated", SESSION, SHORTCUT_ID),
                signal("Activated", SESSION, SHORTCUT_ID),
                signal("Deactivated", SESSION, SHORTCUT_ID),
            ]);
            let mut state = ShortcutState::default();
            let mut events = Vec::new();
            while let Some(message) = signals.next().await {
                if let Some(pressed) = shortcut_signal(&message, SESSION).unwrap() {
                    if let Some(event) = state.event(&mode, pressed) {
                        events.push(event);
                    }
                }
            }
            assert_eq!(events.len(), count);
            assert!(matches!(events[0], HotkeyEvent::RecordStart));
            assert!(matches!(events[count - 1], HotkeyEvent::RecordStop));
            assert!(!state.recording);
        }
    }

    #[test]
    fn shortcut_signals_from_other_sessions_or_actions_are_ignored() {
        const SESSION: &str = "/org/freedesktop/portal/desktop/session/test";
        assert_eq!(
            shortcut_signal(&signal("Activated", "/other", SHORTCUT_ID), SESSION).unwrap(),
            None
        );
        assert_eq!(
            shortcut_signal(&signal("Activated", SESSION, "other"), SESSION).unwrap(),
            None
        );
        assert_eq!(
            shortcut_signal(&signal("Deactivated", SESSION, SHORTCUT_ID), SESSION).unwrap(),
            Some(false)
        );
    }
    #[test]
    fn explicit_x11_session_does_not_request_portal_permissions() {
        assert!(!wayland_session(Some("x11"), Some("stale-wayland-0")));
        assert!(wayland_session(Some("wayland"), None));
        assert!(wayland_session(None, Some("wayland-0")));
    }
    #[test]
    fn reconnect_delay_doubles_up_to_the_cap() {
        let delays: Vec<u64> = (1..=8).map(|n| reconnect_delay(n).as_secs()).collect();
        assert_eq!(delays, [2, 4, 8, 16, 32, 60, 60, 60]);
    }
    #[test]
    fn declined_dialog_is_permanent() {
        let cancelled = anyhow::Error::from(ashpd::Error::Response(ResponseError::Cancelled));
        assert!(is_permanent(&cancelled.context("starting session")));
        let refused = anyhow::Error::from(Permanent("not granted".into()));
        assert!(is_permanent(&refused));
    }
    #[test]
    fn portal_crashes_and_closed_sessions_are_retried() {
        let crashed = anyhow::Error::from(ashpd::Error::Response(ResponseError::Other));
        assert!(!is_permanent(&crashed));
        let closed = anyhow::anyhow!("Wayland shortcut session ended: the portal closed it");
        assert!(!is_permanent(&closed));
    }
    #[test]
    fn missing_or_outdated_portals_are_permanent() {
        use ashpd::{Error, PortalError};
        let missing =
            Error::PortalNotFound("org.freedesktop.portal.GlobalShortcuts".try_into().unwrap());
        for error in [
            missing,
            Error::RequiresVersion(2, 1),
            Error::Portal(PortalError::NotAllowed("no".into())),
            Error::Portal(PortalError::Cancelled("no".into())),
        ] {
            let error = anyhow::Error::from(error).context("binding shortcut");
            assert!(is_permanent(&error), "{error:#}");
        }
    }

    #[test]
    fn transient_portal_failures_are_retried() {
        use ashpd::{Error, PortalError};
        let io = zbus::Error::InputOutput(Arc::new(std::io::Error::other("bus reset")));
        for error in [
            Error::Portal(PortalError::Failed("portal busy".into())),
            Error::NoResponse,
            Error::Zbus(io),
        ] {
            let error = anyhow::Error::from(error).context("starting session");
            assert!(!is_permanent(&error), "{error:#}");
        }
    }

    #[test]
    fn registration_transport_failures_are_retried() {
        let io = zbus::Error::InputOutput(Arc::new(std::io::Error::other("portal restarting")));
        let error = registration_error(io);
        assert!(!is_permanent(&error));
        assert!(format!("{error:#}").contains("portal restarting"));
    }

    #[tokio::test]
    async fn registration_refused_by_the_portal_is_permanent() {
        let bus = PrivateBus::start();
        // The fake portal owns the name but has no Registry object, so the bus
        // answers with a D-Bus method error, as a real portal does when it
        // rejects the app id.
        let server = bus.fake_portal().await;
        // zbus starts answering method calls once the object server exists.
        let _ = server.object_server();
        let client = bus.connect().await;
        let error = tokio::time::timeout(Duration::from_secs(5), ensure_registered(&client))
            .await
            .expect("Register must be answered, not hang")
            .unwrap_err();
        assert!(is_permanent(&error), "{error:#}");
        assert!(format!("{error:#}").contains("desktop file"));
    }

    #[test]
    fn incomplete_grants_are_permanent_refusals() {
        let keyboard = DeviceType::KEYBOARD;
        assert!(ensure_keyboard_only_grant(keyboard, false, true).is_ok());
        for (devices, streams, clipboard) in [
            (DeviceType::KEYBOARD | DeviceType::POINTER, false, true),
            (DeviceType::empty(), false, true),
            (keyboard, true, true),
            (keyboard, false, false),
        ] {
            let error = ensure_keyboard_only_grant(devices, streams, clipboard).unwrap_err();
            assert!(is_permanent(&error));
        }
    }

    #[test]
    fn giving_up_keeps_the_cause_in_the_alternate_format() {
        let error = anyhow::Error::from(ashpd::Error::Response(ResponseError::Cancelled))
            .context("restart Koe to retry");
        let shown = format!("{error:#}");
        assert!(shown.contains("restart Koe to retry"));
        assert!(shown.contains("cancelled"));
    }
    #[test]
    fn japanese_and_multiline_are_clipboard_text() {
        assert!(validate_text("日本語。\n二行目\t✓").is_ok());
        assert!(!paste_keys(WaylandPasteShortcut::CtrlV).contains(&0xff0d));
    }
    #[tokio::test]
    async fn controls_are_rejected_before_requesting_input_permission() {
        assert!(paste_text("safe\u{1b}unsafe", WaylandPasteShortcut::CtrlV)
            .await
            .unwrap_err()
            .to_string()
            .contains("control"));
    }
    #[test]
    fn a_modifier_bound_on_its_own_is_recognized() {
        assert_eq!(modifier_trigger("Press Super_R"), Some("Super_R"));
        assert_eq!(modifier_trigger("Super_R を押す"), Some("Super_R"));
        assert_eq!(modifier_trigger("Press Alt_R"), Some("Alt_R"));
        assert_eq!(modifier_trigger("Press F9"), None);
        assert_eq!(modifier_trigger("Press Scroll_Lock"), None);
        assert_eq!(modifier_trigger("Press <Super>r"), None);
        assert_eq!(modifier_trigger("Press <Control><Alt>space"), None);
        assert_eq!(modifier_trigger(""), None);
        assert_eq!(
            modifier_trigger(preferred_trigger(crate::config::DEFAULT_HOTKEY_KEY)),
            None
        );
    }
    #[test]
    fn push_to_talk_has_one_start_and_one_stop() {
        let mut state = ShortcutState::default();
        assert!(matches!(
            state.event(&HotkeyMode::PushToTalk, true),
            Some(HotkeyEvent::RecordStart)
        ));
        assert!(state.event(&HotkeyMode::PushToTalk, true).is_none());
        assert!(matches!(
            state.event(&HotkeyMode::PushToTalk, false),
            Some(HotkeyEvent::RecordStop)
        ));
        assert!(state.event(&HotkeyMode::PushToTalk, false).is_none());
    }
    #[test]
    fn toggle_changes_only_on_press_edges() {
        let mut state = ShortcutState::default();
        assert!(matches!(
            state.event(&HotkeyMode::Toggle, true),
            Some(HotkeyEvent::RecordStart)
        ));
        assert!(state.event(&HotkeyMode::Toggle, true).is_none());
        assert!(state.event(&HotkeyMode::Toggle, false).is_none());
        assert!(matches!(
            state.event(&HotkeyMode::Toggle, true),
            Some(HotkeyEvent::RecordStop)
        ));
    }
}
