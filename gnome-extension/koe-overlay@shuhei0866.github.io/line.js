// The dictation overlay: one blue line near the bottom of the screen.
//
//   recording   the line swells and bends with the voice
//   processing  it keeps moving until the words arrive
//   heard       it becomes an underline, and the heard words hop onto it
//   finish      it flings off each misheard word and catches the corrected one
//   exit        the words sink into it, and it dives into the text cursor
//
// Words are painted once and then only moved, so a frame redraws just the line.
// Everything is laid out in unscaled pixels from the monitor's top left corner;
// `this._scale` is applied when actors are placed and when Cairo draws.

import Cairo from 'cairo';
import Clutter from 'gi://Clutter';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Pango from 'gi://Pango';
import PangoCairo from 'gi://PangoCairo';
import St from 'gi://St';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';

import {finalEntries, heardEntries, phrases} from './words.js';

const BLUE = [0x2f / 255, 0x7b / 255, 1];
const LIGHT = {text: [0.08, 0.08, 0.08], omitted: [0.35, 0.34, 0.32], outline: [1, 1, 1], shade: 0.32};
const DARK = {text: [1, 1, 1], omitted: [0.72, 0.72, 0.75], outline: [0.07, 0.07, 0.08], shade: 0.62};

const LINE_FROM_BOTTOM = 88; // the recording line, above the dock
const WORDS_FROM_BOTTOM = 72;
const UNDERLINE_GAP = 7;
const WORD_PAD = 18; // room for the outline and the glow around a word
const CANVAS_PAD = 90; // room for what the line throws around
const SHADE_STEP = 8; // the shade is soft, so a small picture of it is enough
const LIVE_MAX_CHARS = 90;

// Milliseconds.
const MIN_HEARD = 450; // the heard words stay readable, however fast the rest is
const PULL = 185;
const DROP = 115;
const SETTLE = 310;
const LOOP_AT = 155;
const LOOP = 340;
const FIX_STAGGER = 180;
const HOLD_FIXED = 1100;
const HOLD_PLAIN = 900;
const SINK = 175;
const SHRINK = 140;
const DIVE = 270;
const FADE = 170;

const clamp = (v, lo, hi) => Math.min(hi, Math.max(lo, v));
const clamp01 = v => clamp(v, 0, 1);
const easeOut = t => 1 - (1 - t) ** 3;
const now = () => GLib.get_monotonic_time() / 1000;

/** Sample a cubic curve into `points`, without its first point. */
function curve(points, [x0, y0], [x1, y1], [x2, y2], [x3, y3]) {
    const steps = 14;
    for (let i = 1; i <= steps; i++) {
        const t = i / steps;
        const u = 1 - t;
        const [a, b, c, d] = [u * u * u, 3 * u * u * t, 3 * u * t * t, t * t * t];
        points.push([a * x0 + b * x1 + c * x2 + d * x3, a * y0 + b * y1 + c * y2 + d * y3]);
    }
}

/** The first `part` (0..1) of the way along `points`. */
function firstPart(points, part) {
    if (part >= 1 || points.length < 2)
        return points;
    const lengths = points.slice(1).map(([x, y], i) => Math.hypot(x - points[i][0], y - points[i][1]));
    let left = lengths.reduce((a, b) => a + b, 0) * part;
    const out = [points[0]];
    for (let i = 0; i < lengths.length && left > 0; i++) {
        const t = Math.min(1, left / (lengths[i] || 1));
        const [[x0, y0], [x1, y1]] = [points[i], points[i + 1]];
        out.push([x0 + (x1 - x0) * t, y0 + (y1 - y0) * t]);
        left -= lengths[i];
    }
    return out;
}

/** The loop that the line draws around a word it has just learned. */
function loopAround({left: l, right: r, top: t}, b) {
    const mid = (l + r) / 2;
    const w = r - l + 20;
    [l, r, t] = [l - 10, r + 10, t - 7];
    const points = [[r - 2, b]];
    curve(points, points.at(-1), [r + 12, b - 3], [r + 12, t + 4], [r - 4, t - 1]);
    curve(points, points.at(-1), [mid + w * 0.16, t - 5], [l + 10, t - 4], [l + 2, t + 4]);
    curve(points, points.at(-1), [l - 10, t + 14], [l - 9, b - 1], [l + 5, b + 1]);
    curve(points, points.at(-1), [mid, b + 2], [r - 6, b + 1], [r + 2, b]);
    return points;
}

/**
 * Outlined text with a soft glow. The glow and outline lie behind the glyphs of
 * every word, so that neighbors do not cover each other.
 */
class OutlinedText {
    constructor(look, text, {size, wrap = 0, omitted = false}) {
        this._look = look;
        this._layout = look.textLayout(text, omitted ? size * 0.85 : size, wrap);
        const [width, height] = this._layout.get_pixel_size();
        this.width = width;
        this.height = height;
        const colors = look.colors;
        this._back = this._area(look.backs, cr => {
            PangoCairo.layout_path(cr, this._layout);
            cr.setLineJoin(Cairo.LineJoin.ROUND);
            for (const [extra, alpha] of [[15, 0.08], [11, 0.14], [7, 0.3]]) {
                cr.setSourceRGBA(...colors.outline, alpha);
                cr.setLineWidth(6 + extra);
                cr.strokePreserve();
            }
            cr.setSourceRGBA(...colors.outline, 1);
            cr.setLineWidth(6);
            cr.stroke();
        });
        this._front = this._area(look.fronts, cr => {
            cr.setSourceRGBA(...omitted ? colors.omitted : colors.text, 1);
            PangoCairo.layout_path(cr, this._layout);
            cr.fill();
        });
    }

    _area(parent, paint) {
        const scale = this._look.scale;
        const area = new St.DrawingArea({
            width: Math.ceil((this.width + WORD_PAD * 2) * scale),
            height: Math.ceil((this.height + WORD_PAD * 2) * scale),
            reactive: false,
        });
        area.set_pivot_point(0.5, (WORD_PAD + this.height) / (this.height + WORD_PAD * 2));
        area.connect('repaint', () => {
            const cr = area.get_context();
            cr.scale(scale, scale);
            cr.translate(WORD_PAD, WORD_PAD);
            paint(cr);
            cr.$dispose();
        });
        parent.add_child(area);
        return area;
    }

    get _areas() {
        return [this._back, this._front];
    }

    place(x, y) {
        const scale = this._look.scale;
        for (const area of this._areas)
            area.set_position(Math.round((x - WORD_PAD) * scale), Math.round((y - WORD_PAD) * scale));
    }

    move({x = 0, y = 0, sx = 1, sy = 1, tilt = 0, alpha = 1}) {
        const scale = this._look.scale;
        for (const area of this._areas) {
            area.translation_x = x * scale;
            area.translation_y = y * scale;
            area.set_scale(sx, sy);
            area.rotation_angle_z = tilt;
            area.opacity = Math.round(255 * clamp01(alpha));
        }
    }

    /** Throw the text up and out of sight. */
    fling() {
        this.move({y: 6, sx: 1.12, sy: 0.55, alpha: 0.92});
        for (const area of this._areas) {
            area.ease({
                translation_y: -56 * this._look.scale,
                scale_x: 0.76,
                scale_y: 0.85,
                rotation_angle_z: -6,
                opacity: 0,
                duration: 245,
                mode: Clutter.AnimationMode.EASE_OUT_QUAD,
                onComplete: () => area.destroy(),
            });
        }
    }

    destroy() {
        for (const area of this._areas)
            area.destroy();
    }
}

export class LineOverlay {
    /** `findCaret` returns the text cursor as {x, y} on the stage, or null. */
    constructor(findCaret) {
        this._findCaret = findCaret;
        this._desktop = new Gio.Settings({schema_id: 'org.gnome.desktop.interface'});
        this.scale = 1;
        this.colors = LIGHT;

        this.actor = new St.Widget({reactive: false, can_focus: false, visible: false});
        this._shade = new St.DrawingArea({reactive: false, opacity: 0});
        this._shade.connect('repaint', () => this._paintShade());
        this.backs = new St.Widget({reactive: false});
        this._canvas = new St.DrawingArea({reactive: false});
        this._canvas.connect('repaint', () => this._paintCanvas());
        this.fronts = new St.Widget({reactive: false});
        this._badges = new St.Widget({reactive: false});
        for (const child of [this._shade, this._canvas, this.backs, this.fronts, this._badges])
            this.actor.add_child(child);
        Main.uiGroup.add_child(this.actor);

        // Runs while something is visible; one tick per frame of the monitor.
        this._clock = new Clutter.Timeline({actor: this.actor, duration: 1000, repeat_count: -1});
        this._clock.connect('new-frame', () => this._frame());
        this._reset();
    }

    destroy() {
        this.hideNow();
        this._clock = null;
        this.actor.destroy();
        this.actor = null;
    }

    // ---- What the daemon reports ----

    recording() {
        this._reset();
        if (!this._open())
            return;
        this._mode = 'recording';
        this._fitCanvas([{left: this._center - 150, right: this._center + 150, top: this._lineY, bottom: this._lineY}]);
    }

    level(value) {
        if (this._mode === 'recording' && !this._waiting)
            this._targetLevel = clamp01(Number(value) || 0);
    }

    /** What has been recognized while the user is still speaking. */
    live(text) {
        if (this._mode !== 'recording')
            return;
        this._live?.destroy();
        this._live = null;
        const chars = [...text.trim()];
        if (!chars.length)
            return;
        const shown = chars.length > LIVE_MAX_CHARS ? `…${chars.slice(-LIVE_MAX_CHARS).join('')}` : chars.join('');
        this._live = new OutlinedText(this, shown, {size: 17, wrap: this._stageWidth(true)});
        this._live.place(this._center - this._live.width / 2, this._lineY - 30 - this._live.height);
    }

    processing() {
        // Koe may have started recording before the overlay could show it.
        if (this._mode !== 'recording')
            this.recording();
        this._waiting = true;
    }

    heard(text) {
        if (this._mode !== 'recording' || !phrases(text).length)
            return;
        const {entries, long} = heardEntries(text);
        this._live?.destroy();
        this._live = null;
        this._mode = 'heard';
        this._heardAt = now();
        this._mount(entries, long);
        const stagger = clamp(330 / this._words.length, 22, 36);
        this._words.forEach((word, i) => {
            word.enterAt = this._heardAt + (this._still ? 0 : i * stagger);
        });
        this._sweep = this._still ? 1 : 0;
        this._waveAmp = 0.2;
        this._waveTarget = 1;
    }

    /** `segments` is null when no word was corrected. */
    finish(segments) {
        if (this._ending || (this._mode !== 'recording' && this._mode !== 'heard'))
            return;
        const rest = this._heardAt + MIN_HEARD - now();
        this._ending = true;
        if (this._mode === 'heard' && rest > 0)
            this._later(rest, () => this._finish(segments));
        else
            this._finish(segments);
    }

    /** Nothing will be typed: leave quietly. Does not cut a finish short. */
    cancel() {
        if (this._mode !== 'idle' && !this._ending)
            this._fadeOut();
    }

    hideNow() {
        this._reset();
        this._mode = 'idle';
        this._clock.stop();
        this.actor.hide();
    }

    // ---- Steps ----

    _finish(segments) {
        this._live?.destroy();
        this._live = null;
        this._mode = 'finish';
        if (!this._rows.length) {
            // An older daemon does not report the words.
            this._rows = [{left: this._center - 76, right: this._center + 76, top: this._lineY, bottom: this._lineY, baseY: this._lineY, words: []}];
        }
        if (!segments?.some(s => s.heard)) {
            this._waveTarget = 0;
            this._pluckVel = this._still ? 0 : -140;
            this._later(HOLD_PLAIN, () => this._exit());
            return;
        }
        const {entries, long} = finalEntries(segments);
        this._mount(entries, long);
        this._sweep = 1;
        this._waveTarget = 0.14;
        const fixes = this._words.filter(word => word.fix);
        const start = now() + 50;
        fixes.forEach((word, i) => {
            word.fixAt = start + i * FIX_STAGGER;
        });
        const settle = PULL + (fixes.at(-1).fix.learned ? LOOP_AT + LOOP : DROP + SETTLE);
        this._later(fixes.at(-1).fixAt - now() + settle + HOLD_FIXED, () => this._exit());
    }

    _exit() {
        if (this._still) {
            this._fadeOut();
            return;
        }
        this._mode = 'exit';
        this._exitAt = now();
        this._setShade(false);
        for (const badge of this._badges.get_children())
            badge.ease({opacity: 0, scale_x: 0.5, scale_y: 0.5, duration: 120});
    }

    _fadeOut() {
        this._mode = 'fading';
        this._ending = true;
        this._queue = [];
        this.actor.ease({
            opacity: 0,
            duration: FADE,
            mode: Clutter.AnimationMode.EASE_OUT_QUAD,
            onComplete: () => this.hideNow(),
        });
    }

    _later(ms, run) {
        this._queue.push({at: now() + ms, run});
    }

    // ---- Setting up ----

    _reset() {
        this._mode = 'idle';
        this._queue = [];
        this._waiting = false;
        this._ending = false;
        this._heardAt = 0;
        this._exitAt = 0;
        this._lastFrame = 0;
        this._targetLevel = this._level = this._levelVel = 0;
        this._tipLevel = this._tipVel = 0;
        this._phase = this._enter = 0;
        this._sweep = 1;
        this._wave = this._waveAmp = this._waveTarget = 0;
        this._pluck = this._pluckVel = 0;
        this._rows = [];
        this._words = [];
        this._drops = [];
        this._live = null;
        this._dart = null;
        this.actor.remove_all_transitions();
        this.actor.opacity = 255;
        for (const layer of [this.backs, this.fronts, this._badges])
            layer.destroy_all_children();
    }

    _open() {
        const layout = Main.layoutManager;
        const monitor = layout.currentMonitor ?? layout.primaryMonitor;
        if (!monitor)
            return false;
        this.scale = St.ThemeContext.get_for_stage(global.stage).scale_factor;
        this.colors = this._desktop.get_string('color-scheme') === 'prefer-dark' ? DARK : LIGHT;
        this._still = !St.Settings.get().enable_animations;

        const area = layout.getWorkAreaForMonitor(monitor.index);
        this._monitor = monitor;
        this._width = monitor.width / this.scale;
        this._center = (area.x - monitor.x + area.width / 2) / this.scale;
        this._bottom = (area.y - monitor.y + area.height) / this.scale;
        this._lineY = this._bottom - LINE_FROM_BOTTOM;

        this._pango = PangoCairo.FontMap.get_default().create_context();
        this._pango.set_language(Pango.Language.from_string('ja'));

        this.actor.set_position(monitor.x, monitor.y);
        this.actor.set_size(monitor.width, monitor.height);
        const [w, h] = [Math.ceil(monitor.width / SHADE_STEP), Math.ceil(monitor.height / SHADE_STEP)];
        this._shade.set_size(w, h);
        this._shade.set_scale(monitor.width / w, monitor.height / h);
        this._shade.queue_repaint();
        this.actor.show();
        Main.uiGroup.set_child_above_sibling(this.actor, null);
        this._setShade(true);
        this._clock.start();
        return true;
    }

    _setShade(visible) {
        this._shade.ease({
            opacity: visible ? 255 : 0,
            duration: 260,
            mode: Clutter.AnimationMode.EASE_OUT_CUBIC,
        });
    }

    textLayout(text, size, wrap) {
        const font = this.actor.get_theme_node().get_font().copy();
        font.set_weight(Pango.Weight.ULTRABOLD);
        font.set_absolute_size(size * Pango.SCALE);
        const layout = Pango.Layout.new(this._pango);
        layout.set_font_description(font);
        layout.set_text(text, -1);
        if (wrap) {
            layout.set_width(wrap * Pango.SCALE);
            layout.set_wrap(Pango.WrapMode.WORD_CHAR);
            layout.set_alignment(Pango.Alignment.CENTER);
            // Without this, centered lines keep the full width on their left.
            layout.set_width(Math.min(wrap, layout.get_pixel_size()[0] + 1) * Pango.SCALE);
        }
        return layout;
    }

    _stageWidth(long) {
        return Math.min(long ? 740 : 920, this._width - 80);
    }

    _mount(entries, long) {
        for (const layer of [this.backs, this.fronts, this._badges])
            layer.destroy_all_children();
        this._long = long;
        this._size = long ? 21 : 24;
        this._rows = [];
        this._words = entries.map(entry => ({
            text: new OutlinedText(this, entry.text, {size: this._size, omitted: entry.omitted}),
            fix: entry.fix ?? null,
            margin: entry.omitted ? 5 : entry.fix?.learned ? 20 : 0,
            enterAt: null,
            fixAt: null,
            xOff: 0,
            xVel: 0,
            lineDy: 0,
            lineVel: 0,
            loop: 0,
        }));
        this._arrange();
        // Corrected words may be longer and need one more row.
        this._fitCanvas(this._rows, this._size * 2);
    }

    /** Give every word its place: centered rows, growing upward. */
    _arrange() {
        const before = this._rows;
        const height = this._size * 1.3;
        const pitch = height + (this._long ? 32 : 34);
        const max = this._stageWidth(this._long);
        const rows = [];
        for (const word of this._words) {
            const width = word.text.width + word.margin * 2;
            if (!rows.length || rows.at(-1).width + width > max)
                rows.push({words: [], width: 0});
            rows.at(-1).words.push(word);
            rows.at(-1).width += width;
        }
        rows.forEach((row, i) => {
            row.bottom = this._bottom - WORDS_FROM_BOTTOM - (rows.length - 1 - i) * pitch;
            row.top = row.bottom - height;
            row.baseY = row.bottom + UNDERLINE_GAP;
            let x = this._center - row.width / 2;
            row.toLeft = x - 6;
            row.toRight = x + row.width + 6;
            // The ends of the line glide to their new place.
            row.left = before[i]?.left ?? row.toLeft;
            row.right = before[i]?.right ?? row.toRight;
            for (const word of row.words) {
                const left = x + word.margin;
                // So do words that a longer or shorter neighbor pushes along.
                if (word.rect && word.row === i && !this._still)
                    word.xOff += word.rect.left - left;
                word.row = i;
                word.rect = {left, right: left + word.text.width, top: row.top, bottom: row.bottom};
                word.text.place(left, row.top + (height - word.text.height) / 2);
                x += word.text.width + word.margin * 2;
            }
        });
        this._rows = rows;
    }

    _fitCanvas(boxes, above = 0) {
        const left = Math.min(...boxes.map(b => b.left)) - CANVAS_PAD;
        const right = Math.max(...boxes.map(b => b.right)) + CANVAS_PAD;
        const top = Math.min(...boxes.map(b => b.top)) - CANVAS_PAD - above;
        const bottom = Math.max(...boxes.map(b => b.bottom)) + CANVAS_PAD;
        this._placeCanvas(left, top, right - left, bottom - top);
    }

    _placeCanvas(x, y, width, height) {
        this._canvasAt = [Math.round(x), Math.round(y)];
        this._canvas.set_position(this._canvasAt[0] * this.scale, this._canvasAt[1] * this.scale);
        this._canvas.set_size(Math.ceil(width) * this.scale, Math.ceil(height) * this.scale);
    }

    // ---- One frame ----

    _frame() {
        const t = now();
        const dt = clamp((t - (this._lastFrame || t)) / 1000, 0.001, 0.05);
        this._lastFrame = t;

        const due = this._queue.filter(item => item.at <= t);
        this._queue = this._queue.filter(item => item.at > t);
        for (const item of due)
            item.run();

        if (this._mode === 'recording')
            this._moveRecording(t, dt);
        else if (this._mode === 'heard' || this._mode === 'finish')
            this._moveWords(t, dt);
        else if (this._mode === 'exit')
            this._moveExit(t);
        if (this._mode !== 'idle')
            this._canvas.queue_repaint();
    }

    _moveRecording(t, dt) {
        this._enter = Math.min(1, this._enter + dt * 5.6);
        const target = this._waiting ? 0.14 + 0.1 * Math.sin(t / 130) : this._targetLevel;
        if (this._still) {
            this._level += (target - this._level) * Math.min(1, dt * 16);
            this._tipLevel = this._level;
            return;
        }
        this._levelVel += ((target - this._level) * (target > this._level ? 290 : 170) - this._levelVel * 19) * dt;
        this._level = clamp(this._level + this._levelVel * dt, 0, 1.12);
        // The ends follow the voice a little late, so the line bends.
        this._tipVel += ((this._level - this._tipLevel) * 78 - this._tipVel * 12) * dt;
        this._tipLevel = clamp(this._tipLevel + this._tipVel * dt, 0, 1.12);
        this._phase += dt * (6.2 + this._level * 10);
    }

    _moveWords(t, dt) {
        this._wave += dt;
        this._waveAmp += (this._waveTarget - this._waveAmp) * Math.min(1, dt * 6);
        this._pluckVel += (-this._pluck * 260 - this._pluckVel * 16) * dt;
        this._pluck += this._pluckVel * dt;
        this._sweep = Math.min(1, this._sweep + dt / 0.34);
        for (const row of this._rows) {
            row.left += (row.toLeft - row.left || 0) * Math.min(1, dt * 16);
            row.right += (row.toRight - row.right || 0) * Math.min(1, dt * 16);
        }
        for (const drop of this._drops) {
            drop.life += dt;
            drop.vy += 460 * dt;
            drop.x += drop.vx * dt;
            drop.y += drop.vy * dt;
        }
        this._drops = this._drops.filter(drop => drop.life < drop.max);

        for (const word of this._words) {
            word.xVel += (-word.xOff * 290 - word.xVel * 17) * dt;
            word.xOff += word.xVel * dt;
            const pose = {x: word.xOff, y: 0, sx: 1, sy: 1, tilt: clamp(word.xOff * 0.24, -4, 4), alpha: 1};
            this._poseEntrance(word, pose, t);
            if (word.fixAt !== null && t >= word.fixAt)
                this._poseFix(word, pose, t, dt);
            this._poseOnWave(word, pose);
            word.text.move(pose);
        }
    }

    /** Words hop onto the line one after another. */
    _poseEntrance(word, pose, t) {
        if (word.enterAt === null || this._still)
            return;
        const u = (t - word.enterAt) / 280;
        if (u < 0) {
            pose.alpha = 0;
        } else if (u >= 1) {
            word.enterAt = null;
        } else {
            const decay = Math.exp(-5.4 * u);
            const squash = -0.14 * decay * Math.sin(u * Math.PI * 2.2);
            pose.alpha = u * 3.2;
            pose.y += 16 * decay * Math.cos(u * Math.PI * 2.1);
            pose.sx += squash;
            pose.sy -= squash;
        }
    }

    /** Pull the misheard word down, fling it off, and catch the right one. */
    _poseFix(word, pose, t, dt) {
        const elapsed = t - word.fixAt;
        if (this._still) {
            if (!word.swapped)
                this._swap(word);
            word.loop = word.fix.learned ? 1 : 0;
            this._showBadge(word);
            return;
        }
        if (elapsed < PULL) {
            const p = (elapsed / PULL) ** 2;
            word.lineDy = p * 23;
            pose.y += p * 13;
            pose.sx *= 1 + p * 0.22;
            pose.sy *= 1 - p * 0.56;
            return;
        }
        if (!word.swapped) {
            this._swap(word);
            word.lineDy = 20;
            word.lineVel = -420;
        }
        word.lineVel += (-word.lineDy * 320 - word.lineVel * 16) * dt;
        word.lineDy += word.lineVel * dt;

        const post = elapsed - PULL;
        if (post < DROP) {
            const e = 1 - (1 - post / DROP) ** 2;
            pose.y += -28 + 33 * e;
            pose.sx *= 0.86 + 0.4 * e;
            pose.sy *= 1.12 + 0.14 * e;
        } else {
            if (!word.landed) {
                word.landed = true;
                word.lineVel = 360;
                this._land(word);
            }
            const u = clamp01((post - DROP) / SETTLE);
            const swing = Math.exp(-5.8 * u) * Math.cos(u * Math.PI * 2.2);
            pose.y += 5 * swing;
            pose.sx *= 1 + 0.26 * swing;
            pose.sy *= 1 + 0.24 * swing;
        }
        if (word.fix.learned && post >= LOOP_AT) {
            const u = clamp01((post - LOOP_AT) / LOOP);
            word.loop = easeOut(u);
            if (u >= 0.58)
                this._showBadge(word);
        }
    }

    _poseOnWave(word, pose) {
        const row = this._rows[word.row];
        if (this._still || !row)
            return;
        const x = (word.rect.left + word.rect.right) / 2;
        if (word.swapped) {
            pose.y += this._lineDy(row, word.row, x) * 0.48;
        } else if (word.fixAt === null || this._lastFrame < word.fixAt) {
            pose.y += this._lineDy(row, word.row, x);
            const slope = this._lineDy(row, word.row, x + 10) - this._lineDy(row, word.row, x - 10);
            pose.tilt += clamp(slope * 0.55, -2.2, 2.2);
        }
    }

    _swap(word) {
        word.swapped = true;
        const old = word.text;
        word.text = new OutlinedText(this, word.fix.text, {size: this._size});
        // The new word drops in from above; only its neighbors glide.
        word.rect = null;
        this._arrange();
        if (this._still)
            old.destroy();
        else
            old.fling();
    }

    _land(word) {
        const words = this._rows[word.row].words;
        const at = words.indexOf(word);
        for (const [offset, push] of [[-2, -105], [-1, -240], [1, 240], [2, 105]]) {
            if (words[at + offset])
                words[at + offset].xVel += push;
        }
        const x = (word.rect.left + word.rect.right) / 2;
        const y = this._rows[word.row].baseY;
        this._drops.push({ring: true, x, y: y - 2, vx: 0, vy: 0, life: 0, max: 0.3, home: y - 2});
        [-2.55, -2.05, -1.55, -1.05, -0.58].forEach((angle, i) => {
            const speed = 105 + (i % 2) * 42;
            this._drops.push({
                x: x + (i - 2) * 5,
                y: y - 3,
                vx: Math.cos(angle) * speed,
                vy: Math.sin(angle) * speed - 25,
                r: i % 2 ? 2.3 : 3.2,
                life: 0,
                max: 0.28 + (i % 2) * 0.06,
            });
        });
    }

    _showBadge(word) {
        if (word.badge || !word.fix.learned)
            return;
        word.badge = new St.Label({
            text: '覚えた',
            style_class: this.colors === DARK ? 'koe-learned koe-learned-dark' : 'koe-learned',
            opacity: 0,
        });
        this._badges.add_child(word.badge);
        const [, width] = word.badge.get_preferred_width(-1);
        const [, height] = word.badge.get_preferred_height(-1);
        word.badge.set_pivot_point(0.5, 0.5);
        word.badge.set_scale(0.6, 0.6);
        word.badge.set_position(
            Math.round((word.rect.right + 6) * this.scale - width / 2),
            Math.round((word.rect.top - 9) * this.scale - height / 2));
        word.badge.ease({opacity: 255, duration: 180});
        // Overshoots, which opacity must not.
        word.badge.ease({
            scale_x: 1,
            scale_y: 1,
            duration: 240,
            mode: Clutter.AnimationMode.EASE_OUT_BACK,
        });
    }

    _moveExit(t) {
        const elapsed = t - this._exitAt;
        const sink = clamp01(elapsed / SINK) ** 2;
        for (const word of this._words) {
            word.text.move({y: sink * 20, sx: 1 - sink * 0.16, sy: 1 - sink * 0.88, alpha: 1 - sink});
            if (word.loop)
                word.loop = 1 - sink;
        }
        this._drops = [];
        if (elapsed < SINK + SHRINK)
            return;

        // A short line leaps to the text cursor, or hops in place.
        const first = this._rows[0];
        const from = [(first.left + first.right) / 2, first.baseY];
        this._dart ??= {from, to: this._caretOnMonitor() ?? from};
        const d = clamp01((elapsed - SINK - SHRINK) / DIVE);
        if (d >= 1) {
            this.hideNow();
            return;
        }
        const e = d < 0.5 ? 2 * d * d : 1 - (-2 * d + 2) ** 2 / 2;
        const [[fx, fy], [tx, ty]] = [this._dart.from, this._dart.to];
        const lift = Math.sin(e * Math.PI);
        Object.assign(this._dart, {
            x: fx + (tx - fx) * e,
            y: fy + (ty - fy) * e - lift * 26,
            angle: Math.atan2(ty - fy, tx - fx),
            half: 28 * (1 - e * 0.78) * (1 + lift * 0.45),
            width: 6.4 * (1 - e * 0.55),
            alpha: d > 0.82 ? (1 - d) / 0.18 : 1,
        });
        this._placeCanvas(this._dart.x - 60, this._dart.y - 60, 120, 120);
    }

    _caretOnMonitor() {
        const caret = this._findCaret();
        if (!caret)
            return null;
        const {x, y, width, height} = this._monitor;
        if (caret.x < x || caret.y < y || caret.x >= x + width || caret.y >= y + height)
            return null;
        return [(caret.x - x) / this.scale, (caret.y - y) / this.scale];
    }

    // ---- Drawing ----

    _paintShade() {
        const cr = this._shade.get_context();
        const [w, h] = this._shade.get_surface_size();
        cr.translate(w * 0.5, h * 0.45);
        cr.scale(w * 0.82, h * 0.76);
        const gradient = new Cairo.RadialGradient(0, 0, 0, 0, 0, 1);
        gradient.addColorStopRGBA(0.54, 0, 0, 0, 0);
        gradient.addColorStopRGBA(0.82, 0, 0, 0, this.colors.shade * 0.44);
        gradient.addColorStopRGBA(1, 0, 0, 0, this.colors.shade);
        cr.setSource(gradient);
        cr.paint();
        cr.$dispose();
    }

    _paintCanvas() {
        const cr = this._canvas.get_context();
        cr.scale(this.scale, this.scale);
        cr.translate(-this._canvasAt?.[0] || 0, -this._canvasAt?.[1] || 0);
        cr.setLineCap(Cairo.LineCap.ROUND);
        cr.setLineJoin(Cairo.LineJoin.ROUND);
        if (this._mode === 'recording' || (this._mode === 'fading' && !this._rows.length))
            this._paintRecording(cr);
        else if (this._dart)
            this._paintDart(cr);
        else if (this._rows.length)
            this._paintUnderline(cr);
        cr.$dispose();
    }

    _stroke(cr, points, width, alpha = 1) {
        if (points.length < 2)
            return;
        for (const [dy, extra, color, a] of [[2, 2, [0, 0, 0], 0.1], [0, 0, BLUE, 1]]) {
            cr.moveTo(points[0][0], points[0][1] + dy);
            for (const [x, y] of points.slice(1))
                cr.lineTo(x, y + dy);
            cr.setLineWidth(width + extra);
            cr.setSourceRGBA(...color, a * alpha);
            cr.stroke();
        }
    }

    _paintRecording(cr) {
        const enter = easeOut(this._enter);
        const level = Math.min(1, this._level);
        const lag = this._level - this._tipLevel;
        const half = (76 + level * 30 + lag * 18) * enter;
        const lift = this._still ? 0 : -level * 3.5 + Math.sin(this._phase) * level * 2.6;
        const tip = this._still ? 0 : lift * 0.25 + lag * 22 + Math.sin(this._phase - 1.15) * level * 3.4;
        const [x, y] = [this._center, this._lineY];
        const points = [[x - half, y + tip]];
        curve(points, points[0], [x - half * 0.56, y + lift], [x - half * 0.25, y + lift], [x, y + lift]);
        curve(points, [x, y + lift], [x + half * 0.25, y + lift], [x + half * 0.56, y + lift], [x + half, y + tip]);
        this._stroke(cr, points, 4.6 + level * 17.4, enter);
    }

    _paintDart(cr) {
        const {x, y, angle, half, width, alpha} = this._dart;
        if (x === undefined)
            return;
        const [dx, dy] = [Math.cos(angle) * half, Math.sin(angle) * half];
        this._stroke(cr, [[x - dx, y - dy], [x + dx, y + dy]], width, alpha);
    }

    _paintUnderline(cr) {
        if (this._mode === 'exit') {
            const u = clamp01((now() - this._exitAt - SINK * 0.55) / (SHRINK + SINK * 0.45));
            const shrink = u * u * (3 - 2 * u);
            if (shrink > 0) {
                const {left, right, baseY} = this._rows[0];
                const mid = (left + right) / 2;
                const half = Math.max(27, (right - left) / 2 * (1 - shrink));
                this._stroke(cr, [[mid - half, baseY], [mid + half, baseY]], 5.2 + shrink * 1.4);
                return;
            }
        }
        this._stroke(cr, firstPart(this._underline(), easeOut(this._sweep)), 5.2);
        for (const word of this._words) {
            if (word.loop > 0)
                this._stroke(cr, firstPart(loopAround(word.rect, this._rows[word.row].baseY), word.loop), 5);
        }
        for (const drop of this._drops) {
            const u = Math.min(1, drop.life / drop.max);
            if (drop.ring) {
                cr.setSourceRGBA(...BLUE, 1 - u);
                cr.setLineWidth(2.6 * (1 - u) + 0.1);
                cr.newPath();
                cr.arc(drop.x, drop.home, 4 + 18 * easeOut(u), 0, 2 * Math.PI);
                cr.stroke();
            } else {
                cr.setSourceRGBA(...BLUE, 1 - u * u);
                cr.newPath();
                cr.arc(drop.x, drop.y, drop.r * (1 - u * 0.65), 0, 2 * Math.PI);
                cr.fill();
            }
        }
    }

    /** One unbroken line under all rows. */
    _underline() {
        const points = [];
        this._rows.forEach((row, i) => {
            const start = [row.left, row.baseY + this._lineDy(row, i, row.left)];
            if (i > 0) {
                // Turn back through the gap between the two rows.
                const end = points.at(-1);
                const gap = this._rows[i - 1].bottom + 15;
                curve(points, end, [end[0] + 13, end[1]], [end[0] + 13, gap], [end[0] - 2, gap]);
                points.push([start[0] + 2, gap]);
                curve(points, points.at(-1), [start[0] - 13, gap], [start[0] - 13, start[1]], start);
            } else {
                points.push(start);
            }
            for (let x = row.left + 8; x < row.right; x += 8)
                points.push([x, row.baseY + this._lineDy(row, i, x)]);
            points.push([row.right, row.baseY + this._lineDy(row, i, row.right)]);
        });
        return points;
    }

    /** How far the underline is from its rest at `x`. */
    _lineDy(row, index, x) {
        if (this._still)
            return 0;
        let dy = Math.sin(x * 0.017 - this._wave * 3.1 + index * 1.1) * 3.2 * this._waveAmp;
        dy += this._pluck * Math.sin(clamp01((x - row.left) / Math.max(1, row.right - row.left)) * Math.PI);
        for (const word of row.words) {
            if (Math.abs(word.lineDy) < 0.05)
                continue;
            const u = (x - word.rect.left + 14) / (word.rect.right - word.rect.left + 28);
            if (u > 0 && u < 1)
                dy += word.lineDy * Math.sin(u * Math.PI) ** 1.35;
        }
        return dy;
    }
}
