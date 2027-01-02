// Koe Recording Overlay
//
// Listens to the koe daemon's D-Bus signals (com.github.koe.Daemon) and shows:
// 1. A line near the bottom of the screen while dictating, on which misheard
//    words turn into the corrected ones (line.js). It lives in the Shell's own
//    UI layer and is not reactive, so it never takes keyboard focus from the
//    target window.
// 2. A persistent top-bar pill with an elapsed timer while a meeting is being
//    recorded (MeetingRecording), so long recordings stay clearly visible
//    without covering meeting windows. Clicking it stops and saves the
//    meeting (StopMeeting).
//
// It also tells the daemon which app has focus (WM_CLASS only, never the
// window title), because on Wayland the daemon cannot find out itself and
// needs it to paste with Ctrl+Shift+V into terminals. The daemon accepts
// this call only from the owner of org.gnome.Shell.

import Clutter from 'gi://Clutter';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import St from 'gi://St';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as PanelMenu from 'resource:///org/gnome/shell/ui/panelMenu.js';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';

import {LineOverlay} from './line.js';

const BUS_NAME = 'com.github.koe.Daemon';
const OBJECT_PATH = '/com/github/koe/Daemon';
const INTERFACE = 'com.github.koe.Daemon';

function formatElapsed(totalSeconds) {
    const secs = Math.max(0, Math.floor(totalSeconds));
    const hours = Math.floor(secs / 3600);
    const mins = Math.floor((secs % 3600) / 60);
    const rem = secs % 60;
    const pad = n => String(n).padStart(2, '0');
    if (hours > 0)
        return `${pad(hours)}:${pad(mins)}:${pad(rem)}`;
    return `${pad(mins)}:${pad(rem)}`;
}

class MeetingIndicator {
    // Clicking the pill calls onStop. The pill must take its own clicks:
    // a non-reactive pill lets them reach GNOME's adjacent "stop screen
    // sharing" button, which silently revokes Koe's keyboard permission.
    constructor(onStop) {
        this._timerId = 0;
        this._startedAtUs = 0;

        this._button = new PanelMenu.Button(0.0, '会議録音を停止', true);
        this._button.reactive = true;
        this._button.track_hover = true;
        this._button.can_focus = false;
        this._button.add_style_class_name('koe-meeting-button');
        this._clickGesture = new Clutter.ClickGesture();
        this._clickGesture.connect('recognize', () => onStop());
        this._button.add_action(this._clickGesture);

        const box = new St.BoxLayout({
            style_class: 'koe-meeting-pill',
            y_align: Clutter.ActorAlign.CENTER,
        });
        this._dot = new St.Label({
            text: '●',
            style_class: 'koe-meeting-dot',
            y_align: Clutter.ActorAlign.CENTER,
        });
        this._label = new St.Label({
            text: '会議録音中 00:00',
            style_class: 'koe-meeting-label',
            y_align: Clutter.ActorAlign.CENTER,
        });
        box.add_child(this._dot);
        box.add_child(this._label);
        this._button.add_child(box);

        Main.panel.addToStatusArea('koe-meeting-indicator', this._button, 0, 'right');
        this._button.hide();
    }

    show(elapsedSec = 0) {
        const clamped = Math.max(0, Number(elapsedSec) || 0);
        this._startedAtUs = GLib.get_monotonic_time() - Math.floor(clamped * 1_000_000);
        this._updateLabel();
        this._button.show();
        if (this._timerId)
            return;
        this._button.show();
        this._timerId = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, 1, () => {
            this._updateLabel();
            return GLib.SOURCE_CONTINUE;
        });
    }

    hide() {
        if (this._timerId) {
            GLib.source_remove(this._timerId);
            this._timerId = 0;
        }
        this._button?.hide();
    }

    _updateLabel() {
        const elapsedSec = (GLib.get_monotonic_time() - this._startedAtUs) / 1_000_000;
        this._label.text = `会議録音中 ${formatElapsed(elapsedSec)}`;
    }

    destroy() {
        this.hide();
        this._button?.destroy();
        this._button = null;
    }
}

export default class KoeOverlayExtension extends Extension {
    enable() {
        this._overlay = new LineOverlay(() => this._findCaret());
        this._meetingIndicator = new MeetingIndicator(() => this._stopMeeting());
        this._cancellable = new Gio.Cancellable();
        this._lastSentClass = null;
        this._reportSeq = 0;
        this._retryId = 0;
        this._retryCount = 0;
        const bus = Gio.DBus.session;

        this._sawStateSignal = false;
        this._signalId = bus.signal_subscribe(
            BUS_NAME, INTERFACE, null, OBJECT_PATH, null,
            Gio.DBusSignalFlags.NONE,
            (_conn, _sender, _path, _iface, signal, params) => {
                if (signal === 'StateChanged') {
                    const [state] = params.deepUnpack();
                    this._sawStateSignal = true;
                    this._applyState(state);
                } else if (signal === 'AudioLevel') {
                    const [level] = params.deepUnpack();
                    this._overlay.level(level);
                } else if (signal === 'LiveTranscript') {
                    const [text] = params.deepUnpack();
                    this._overlay.live(text);
                } else if (signal === 'Heard') {
                    const [text] = params.deepUnpack();
                    this._overlay.heard(text);
                } else if (signal === 'Corrected') {
                    const [segments] = params.deepUnpack();
                    this._overlay.finish(segments.map(
                        ([text, heard, learned]) => ({text, heard, learned})));
                }
            });

        // When the daemon (re)starts, tell it the current focus again.
        // Hide the overlay and meeting indicator if the daemon exits mid-recording.
        this._watchId = Gio.bus_watch_name(
            Gio.BusType.SESSION, BUS_NAME, Gio.BusNameWatcherFlags.NONE,
            () => {
                this._lastSentClass = null;
                this._retryCount = 0;
                this._sendFocusedApp();
                this._sawStateSignal = false;
                this._readCurrentState();
            },
            () => {
                this._lastSentClass = null;
                this._overlay?.hideNow();
                this._meetingIndicator?.hide();
            });

        // Where the text cursor is, from apps that tell their input method.
        this._caret = null;
        this._caretId = Main.inputMethod.connect('cursor-location-changed',
            (_method, rect) => {
                this._caret = {
                    window: global.display.focus_window,
                    x: rect.origin.x + rect.size.width / 2,
                    y: rect.origin.y + rect.size.height / 2,
                };
            });

        this._focusId = global.display.connect('notify::focus-window',
            () => {
                this._retryCount = 0;
                this._sendFocusedApp();
            });

        this._readCurrentState();
    }

    _applyState(state, elapsedSec = 0) {
        if (state === 'MeetingRecording') {
            this._overlay?.hideNow();
            this._meetingIndicator?.show(elapsedSec);
        } else {
            this._meetingIndicator?.hide();
            switch (state) {
            case 'Recording':
                this._overlay?.recording();
                break;
            case 'Processing':
                this._overlay?.processing();
                break;
            case 'Typing':
                // `Corrected` comes first when a word was corrected.
                this._overlay?.finish(null);
                break;
            case 'Idle':
                this._overlay?.cancel();
                break;
            }
        }
    }

    _findCaret() {
        const caret = this._caret;
        const window = global.display.focus_window;
        if (!caret || !window || caret.window !== window)
            return null;
        const frame = window.get_frame_rect();
        const inside = caret.x >= frame.x && caret.x <= frame.x + frame.width &&
            caret.y >= frame.y && caret.y <= frame.y + frame.height;
        return inside ? caret : null;
    }

    // Signals only report changes, so if the extension is enabled (or the
    // Shell restarts) mid-recording, ask the daemon for its current state.
    _readCurrentState() {
        Gio.DBus.session.call(
            BUS_NAME, OBJECT_PATH, 'org.freedesktop.DBus.Properties', 'Get',
            new GLib.Variant('(ss)', [INTERFACE, 'State']),
            new GLib.VariantType('(v)'),
            Gio.DBusCallFlags.NONE, -1, this._cancellable,
            (conn, result) => {
                let state;
                try {
                    const [value] = conn.call_finish(result).deepUnpack();
                    state = value.deepUnpack();
                } catch {
                    // Daemon not running, an older daemon without the
                    // property, or the call was cancelled by disable().
                    return;
                }
                // A StateChanged that arrived meanwhile is newer than this reply.
                if (!this._sawStateSignal && state !== 'Idle') {
                    if (state === 'MeetingRecording')
                        this._readMeetingElapsedAndShow();
                    else
                        this._applyState(state);
                }
            });
    }

    _readMeetingElapsedAndShow() {
        Gio.DBus.session.call(
            BUS_NAME, OBJECT_PATH, 'org.freedesktop.DBus.Properties', 'Get',
            new GLib.Variant('(ss)', [INTERFACE, 'MeetingElapsedSec']),
            new GLib.VariantType('(v)'),
            Gio.DBusCallFlags.NONE, -1, this._cancellable,
            (conn, result) => {
                let elapsed = 0;
                try {
                    const [value] = conn.call_finish(result).deepUnpack();
                    elapsed = Number(value.deepUnpack()) || 0;
                } catch {
                    // Older daemon without MeetingElapsedSec; fall back to 0.
                }
                if (!this._sawStateSignal)
                    this._applyState('MeetingRecording', elapsed);
            });
    }

    // The daemon saves the transcript and then reports StateChanged (which
    // hides the pill) and a "saved" notification, so nothing to update here.
    _stopMeeting() {
        Gio.DBus.session.call(
            BUS_NAME, OBJECT_PATH, INTERFACE, 'StopMeeting',
            null, null,
            Gio.DBusCallFlags.NO_AUTO_START, -1, this._cancellable,
            (conn, result) => {
                try {
                    conn.call_finish(result);
                } catch (e) {
                    if (!e.matches(Gio.IOErrorEnum, Gio.IOErrorEnum.CANCELLED))
                        console.warn(`Koe: failed to stop the meeting: ${e.message}`);
                }
            });
    }

    _focusedClass() {
        return global.display.focus_window?.get_wm_class() ?? '';
    }

    _sendFocusedApp() {
        const wmClass = this._focusedClass();
        if (wmClass === this._lastSentClass)
            return;
        this._lastSentClass = wmClass;
        const seq = ++this._reportSeq;
        Gio.DBus.session.call(
            BUS_NAME, OBJECT_PATH, INTERFACE, 'SetFocusedApp',
            new GLib.Variant('(s)', [wmClass]), null,
            Gio.DBusCallFlags.NO_AUTO_START, -1, this._cancellable,
            (conn, result) => {
                try {
                    conn.call_finish(result);
                    if (seq === this._reportSeq)
                        this._retryCount = 0;
                } catch (e) {
                    // A newer report is in flight or already landed; this
                    // failure must not undo it.
                    if (seq !== this._reportSeq)
                        return;
                    this._lastSentClass = null;
                    // Daemon not running, an older daemon without the method,
                    // or cancelled by disable(): wait for the daemon to appear
                    // or for the next focus change. Otherwise the daemon may
                    // still hold the previous app, so retry once shortly.
                    if (e.matches(Gio.IOErrorEnum, Gio.IOErrorEnum.CANCELLED) ||
                        Gio.DBusError.get_remote_error(e)?.endsWith('.ServiceUnknown') ||
                        Gio.DBusError.get_remote_error(e)?.endsWith('.UnknownMethod'))
                        return;
                    this._scheduleRetry();
                }
            });
    }

    _scheduleRetry() {
        // A few retries cover a busy daemon; give up after that until the
        // next focus change rather than polling forever.
        if (this._retryId || this._retryCount >= 3)
            return;
        this._retryCount++;
        this._retryId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 1000, () => {
            this._retryId = 0;
            this._sendFocusedApp();
            return GLib.SOURCE_REMOVE;
        });
    }

    disable() {
        if (this._focusId) {
            global.display.disconnect(this._focusId);
            this._focusId = 0;
        }
        if (this._caretId) {
            Main.inputMethod.disconnect(this._caretId);
            this._caretId = 0;
        }
        this._caret = null;
        if (this._retryId) {
            GLib.source_remove(this._retryId);
            this._retryId = 0;
        }
        // Always tell the daemon to forget the focus, so a stale terminal
        // does not keep Ctrl+Shift+V. Harmless if the daemon is not running.
        Gio.DBus.session.call(
            BUS_NAME, OBJECT_PATH, INTERFACE, 'SetFocusedApp',
            new GLib.Variant('(s)', ['']), null,
            Gio.DBusCallFlags.NO_AUTO_START, -1, null,
            (conn, result) => {
                try {
                    conn.call_finish(result);
                } catch {
                    // Nothing to clean up.
                }
            });
        this._cancellable?.cancel();
        this._cancellable = null;
        if (this._signalId) {
            Gio.DBus.session.signal_unsubscribe(this._signalId);
            this._signalId = 0;
        }
        if (this._watchId) {
            Gio.bus_unwatch_name(this._watchId);
            this._watchId = 0;
        }
        this._meetingIndicator?.destroy();
        this._meetingIndicator = null;
        this._overlay?.destroy();
        this._overlay = null;
    }
}
