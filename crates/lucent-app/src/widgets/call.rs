use std::time::Instant;

use lucent_core::win32::call as calls;
use lucent_render::{Quad, Rgba};
use serde_json::Value;

use super::audio::{Pending, resolve, speaker, wheel_step};
use super::data::{flag, list, num, text};
use super::format::clock;
use super::ui::{AMBER, RED, Ui, glyph, text_w};
use super::ui::GREEN as BRIGHT;
use super::{Act, Cx, DockWidget, Need, Span, option_choice, tile_height};
use crate::dock::Measure;
use crate::ui::paint::Align;
use crate::ui::theme::{Size, ink_on, with_alpha};

const HANG: char = '\u{E778}';
const PHONE: char = '\u{E717}';
const MIC_OFF: char = '\u{EC54}';
const HEADPHONES: char = '\u{E7F6}';
const SPEAKERS: char = '\u{E7F5}';
const CARD_W: f32 = 344.0;
const ROW: f32 = 36.0;
const GAP: f32 = 4.0;
const BARS: usize = 30;
const PICKER: &str = "panel";

pub fn make(id: &str) -> Option<Box<dyn DockWidget>> {
    (id == "call").then(|| Box::new(CallTile::default()) as Box<dyn DockWidget>)
}

#[cfg(test)]
static PRETEND: parking_lot::Mutex<Option<(f32, f32)>> = parking_lot::Mutex::new(None);

fn heard(sound: &str) -> (f32, f32) {
    #[cfg(test)]
    if let Some(l) = *PRETEND.lock() {
        return l;
    }
    calls::levels(sound)
}

fn loudness(peak: f32) -> f32 {
    if peak <= 0.0 { 0.0 } else { ((20.0 * peak.log10() + 48.0) / 45.0).clamp(0.0, 1.0) }
}

#[derive(Clone, Copy, Default)]
struct Voice {
    level: f32,
    top: f32,
    held: f32,
}

impl Voice {
    fn step(&mut self, to: f32, dt: f32) {
        let k = if to > self.level { 40.0 } else { 9.0 };
        self.level += (to - self.level) * (1.0 - (-dt * k).exp());
        if self.level >= self.top {
            (self.top, self.held) = (self.level, 0.0);
        } else {
            self.held += dt;
            if self.held > 0.7 {
                self.top = (self.top - dt * 0.8).max(self.level);
            }
        }
    }
}

#[derive(Clone)]
struct Now {
    app: String,
    sound: String,
    name: String,
    pid: u32,
    since: i64,
    deaf: bool,
    volume: f64,
}

struct Past {
    name: String,
    lasted: f64,
    ended: Option<Instant>,
}

#[derive(Default)]
struct CallTile {
    picked: Option<String>,
    volume: Option<Pending>,
    mic: Option<Pending>,
    sound: Option<Pending>,
    hung: Option<(String, Instant)>,
    wheel: Option<Instant>,
    turned: Option<Instant>,
    muted_here: bool,
    you: Voice,
    others: Voice,
    at: Option<Instant>,
    past: Option<Past>,
}

fn green(cx: &Cx) -> Rgba {
    let t = cx.theme.text;
    if t[0] + t[1] + t[2] < 1.5 { [0.05, 0.5, 0.2, 1.0] } else { BRIGHT }
}

fn seconds(since: i64, now: i64) -> f64 {
    ((now - since) as f64 / 1000.0).max(0.0)
}

fn time_room(m: &mut dyn Measure, secs: f64, size: f32) -> f32 {
    text_w(m, if secs >= 3600.0 { "8:88:88" } else { "88:88" }, size, 600).ceil()
}

fn is_headset(name: &str) -> bool {
    let name = name.to_lowercase();
    ["head", "ear", "buds", "airpods", "słuch", "kopfh", "casque", "écouteur", "auricular", "cuffie", "fone", "наушник", "навушник", "ヘッド", "イヤ", "헤드", "이어", "耳机", "kulakl", "سماع"].iter().any(|w| name.contains(w))
}

impl CallTile {
    fn hides(cx: &Cx) -> bool {
        cx.instance != PICKER && cx.opt("idle").unwrap_or("hide") == "hide"
    }

    fn all(&mut self, cx: &Cx) -> Vec<Now> {
        let note = cx.data.get("call:note");
        self.hung.take_if(|(app, at)| {
            let back = text(note, "app") == app && num(note, "at").is_some_and(|t| t >= (cx.now.timestamp_millis() - at.elapsed().as_millis() as i64 - 50) as f64);
            back || at.elapsed().as_secs_f32() > 4.0
        });
        list(cx.data.get("call"), "calls")
            .iter()
            .filter(|c| self.hung.as_ref().is_none_or(|(app, _)| app != text(c, "app")))
            .map(|c| Now {
                app: text(c, "app").into(),
                sound: text(c, "sound").into(),
                name: text(c, "name").into(),
                pid: num(c, "pid").unwrap_or(0.0) as u32,
                since: num(c, "since").unwrap_or(0.0) as i64,
                deaf: flag(c, "deaf"),
                volume: num(c, "volume").unwrap_or(100.0),
            })
            .collect()
    }

    fn current(&mut self, cx: &Cx) -> Option<Now> {
        let all = self.all(cx);
        let call = all.iter().find(|c| self.picked.as_ref() == Some(&c.app)).or(all.first()).cloned();
        match &call {
            Some(c) => self.past = Some(Past { name: c.name.clone(), lasted: seconds(c.since, cx.now.timestamp_millis()), ended: None }),
            None => {
                if let Some(p) = self.past.as_mut().filter(|p| p.ended.is_none()) {
                    p.ended = Some(Instant::now());
                }
            }
        }
        call
    }

    fn muted(&mut self, cx: &Cx) -> bool {
        let call = cx.data.get("call");
        let real = if list(call, "calls").is_empty() { cx.data.get("mic") } else { call };
        let real = real.get("muted").and_then(Value::as_bool).map(|m| if m { 1.0 } else { 0.0 });
        if real.is_none() && self.mic.is_none() {
            return self.muted_here;
        }
        let muted = resolve(&mut self.mic, real, 3.0).unwrap_or(0.0) > 0.5;
        if !muted && self.mic.is_none() {
            self.muted_here = false;
        }
        muted
    }

    fn deaf(&mut self, call: &Now) -> bool {
        resolve(&mut self.sound, Some(if call.deaf { 1.0 } else { 0.0 }), 3.0).unwrap_or(0.0) > 0.5
    }

    fn mute(&mut self, ui: &mut Ui, muted: bool) {
        self.mic = Some(Pending { value: if muted { 1.0 } else { 0.0 }, at: Instant::now() });
        self.muted_here = muted;
        ui.act(Act::MicMute(muted));
        ui.act(Act::Poke(Need::Call));
    }

    fn hang(&mut self, ui: &mut Ui, call: &Now) {
        self.hung = Some((call.app.clone(), Instant::now()));
        ui.act(Act::HangUp(call.app.clone()));
        ui.wake_in(0.05);
    }

    fn turn(&mut self, ui: &mut Ui, call: &Now, to: f64) {
        self.volume = Some(Pending { value: to, at: Instant::now() });
        self.turned = Some(Instant::now());
        ui.act(Act::AppVolume(call.pid, to as u32));
    }

    fn listen(&mut self, call: &Now, muted: bool, deaf: bool) {
        let dt = self.at.map_or(0.0, |t| t.elapsed().as_secs_f32().min(0.25));
        self.at = Some(Instant::now());
        let (you, others) = heard(&call.sound);
        self.you.step(if muted { 0.0 } else { loudness(you) }, dt);
        self.others.step(if deaf { 0.0 } else { loudness(others) }, dt);
    }
}

fn round(ui: &mut Ui, r: [f32; 4], g: char, size: f32, tint: Rgba, solid: bool, name: &str) -> bool {
    let (hover, held) = (ui.hovered(r), ui.held(r));
    let fill = match (solid, hover) {
        (true, false) => with_alpha(tint, 0.92),
        (true, true) => tint,
        (false, false) => with_alpha(tint, 0.2),
        (false, true) => with_alpha(tint, 0.34),
    };
    ui.quad(Quad::new(r[0], r[1], r[2], r[3], fill).radius(r[3] / 2.0).scaled(if held { 0.9 } else { 1.0 }));
    ui.glyph(g, size, r[0] + r[2] / 2.0, r[1] + r[3] / 2.0, if solid { [1.0; 4] } else { tint });
    ui.clicked_named(r, name)
}

fn face(ui: &mut Ui, app: &str, r: [f32; 4], voice: f32) {
    if voice > 0.02 {
        let green = green(ui.cx);
        let grow = 1.0 + 1.6 * voice;
        let q = |by: f32, c: Rgba| Quad::new(r[0] - by, r[1] - by, r[2] + 2.0 * by, r[3] + 2.0 * by, c).radius(r[2] * 0.26 + by);
        ui.quad(q(grow, with_alpha(green, 0.5 * voice)).soft(4.0));
        ui.quad(q(1.6, [0.0; 4]).border(1.6, with_alpha(green, (0.25 + voice).min(1.0))));
    }
    ui.app_icon(app, r);
}

fn meter(ui: &mut Ui, r: [f32; 4], v: &Voice) {
    let (track, green) = (ui.cx.theme.track, green(ui.cx));
    let step = r[2] / BARS as f32;
    let w = (step * 0.56).max(2.0);
    let top = (v.top * BARS as f32).ceil() as usize;
    for i in 0..BARS {
        let share = (i + 1) as f32 / BARS as f32;
        let ink = if share > 0.93 { RED } else if share > 0.8 { AMBER } else { green };
        let lit = (v.level * BARS as f32 - i as f32).clamp(0.0, 1.0);
        let x = ui.at(r, i as f32 * step, w);
        ui.quad(Quad::new(x, r[1], w, r[3], track).radius(w / 2.0));
        if lit > 0.0 {
            ui.quad(Quad::new(x, r[1], w, r[3], with_alpha(ink, lit)).radius(w / 2.0));
        } else if top > 1 && i + 1 == top {
            ui.quad(Quad::new(x, r[1], w, r[3], with_alpha(ink, 0.7)).radius(w / 2.0));
        }
    }
}

struct Key<'a> {
    g: char,
    label: &'a str,
    tint: Option<Rgba>,
    solid: bool,
    ready: bool,
}

fn key(ui: &mut Ui, r: [f32; 4], k: Key) -> bool {
    let (hover, held) = (k.ready && ui.hovered(r), k.ready && ui.held(r));
    let t = ui.cx.theme;
    let (fill, ink) = match (k.tint, k.solid) {
        (Some(c), true) => (if hover { c } else { with_alpha(c, 0.9) }, [1.0; 4]),
        (Some(c), false) => (with_alpha(c, if hover { 0.3 } else { 0.2 }), c),
        (None, _) => (if hover { t.card_hover } else { t.track }, t.text),
    };
    let ink = if k.ready { ink } else { with_alpha(ink, ink[3] * 0.4) };
    ui.quad(Quad::new(r[0], r[1], r[2], r[3], fill).radius(13.0).scaled(if held { 0.96 } else { 1.0 }));
    ui.glyph(k.g, 17.0, r[0] + r[2] / 2.0, r[1] + 19.0, ink);
    let size = if ui.measure(k.label, 11.5, 600) > r[2] - 8.0 { 10.0 } else { 11.5 };
    ui.label(k.label, size, 600, r[0] + 4.0, r[2] - 8.0, r[1] + r[3] - 14.0, Align::Center, ink);
    ui.clicked_named(r, k.label) && k.ready
}

fn devices(ui: &mut Ui, r: [f32; 4], y: f32, title: &str, rows: &[Value], n: u64, input: bool) -> f32 {
    if rows.is_empty() {
        return y;
    }
    let cx = ui.cx;
    let (text_c, muted_c, accent) = (cx.theme.text, cx.theme.muted, cx.theme.accent);
    ui.label(title, 12.0, 600, r[0] + 4.0, r[2] - 8.0, y + 8.0, Align::Start, muted_c);
    let top = y + 20.0;
    let each = ROW + GAP;
    let view = rows.len().min(3) as f32 * each - GAP;
    let mut pick = None;
    ui.scroll(n, [r[0], top, r[2], view], rows.len() as f32 * each - GAP, |ui, off| {
        for (k, d) in rows.iter().enumerate() {
            let row = [r[0], top + k as f32 * each - off, r[2], ROW];
            let cy = row[1] + ROW / 2.0;
            let on = flag(d, "isDefault");
            let name = Some(text(d, "name")).filter(|n| !n.is_empty()).unwrap_or(cx.t("volume.unknownDevice"));
            let hover = ui.hovered(row);
            let fill = if on || hover { cx.theme.card_hover } else { cx.theme.card };
            ui.quad(Quad::new(row[0], row[1], row[2], row[3], fill).radius(11.0));
            let g = if input { glyph::MIC } else if is_headset(name) { HEADPHONES } else { SPEAKERS };
            ui.glyph(g, 15.0, ui.at(row, 12.0, 16.0) + 8.0, cy, if on { accent } else { muted_c });
            let w = row[2] - 40.0 - 36.0;
            ui.label(name, 12.5, if on { 600 } else { 400 }, ui.at(row, 40.0, w), w, cy, Align::Start, text_c);
            if on {
                let x = ui.at(row, row[2] - 29.0, 18.0);
                ui.quad(Quad::new(x, cy - 9.0, 18.0, 18.0, accent).radius(9.0));
                ui.glyph(glyph::CHECK, 10.0, x + 9.0, cy, ink_on(accent));
            }
            if ui.clicked_named(row, name) && !on {
                pick = Some(text(d, "id").to_string());
            }
        }
    });
    if let Some(id) = pick {
        ui.act(Act::AudioDevice(id));
    }
    top + view + 12.0
}

impl DockWidget for CallTile {
    fn width(&mut self, cx: &Cx, m: &mut dyn Measure, span: Span, size: &Size) -> f32 {
        let h = tile_height(size);
        let muted = self.muted(cx);
        let Some(call) = self.current(cx) else {
            if Self::hides(cx) && !(muted && self.muted_here) {
                return 0.0;
            }
            let label = cx.t(if muted && self.muted_here { "call.muted" } else { "widget.call.name" });
            return 10.0 + 17.0 + 8.0 + text_w(m, label, size.font, 600).ceil() + 12.0;
        };
        let time = time_room(m, seconds(call.since, cx.now.timestamp_millis()), size.font);
        let icon = h - 14.0;
        if span == Span::One {
            return 8.0 + icon + 8.0 + time + 10.0;
        }
        let d = (h - 8.0).min(34.0);
        8.0 + icon + 9.0 + time + 12.0 + d + 5.0 + d + 5.0
    }

    fn tile(&mut self, ui: &mut Ui, r: [f32; 4], span: Span) {
        let cx = ui.cx;
        let muted = self.muted(cx);
        let cy = r[1] + r[3] / 2.0;
        let Some(call) = self.current(cx) else {
            let stuck = muted && self.muted_here;
            if ui.card(r, true) {
                if stuck {
                    self.mute(ui, false);
                } else {
                    ui.toggle_flyout = true;
                }
            }
            let (g, ink) = if stuck { (MIC_OFF, RED) } else { (PHONE, cx.theme.muted) };
            if r[2] < 70.0 {
                ui.glyph(g, 17.0, r[0] + r[2] / 2.0, cy, ink);
                return;
            }
            ui.glyph(g, 17.0, ui.at(r, 10.0, 17.0) + 8.5, cy, ink);
            let w = r[2] - 45.0;
            ui.label(cx.t(if stuck { "call.muted" } else { "widget.call.name" }), cx.size.font, 600, ui.at(r, 35.0, w), w + 1.0, cy, Align::Start, if stuck { RED } else { cx.theme.text });
            return;
        };
        let deaf = self.deaf(&call);
        self.listen(&call, muted, deaf);
        let secs = seconds(call.since, cx.now.timestamp_millis());
        ui.wake_in(if crate::motion::reduced() { 1.0 - secs.fract() as f32 } else { 0.066 });
        let voice = if crate::motion::reduced() { 0.0 } else { self.others.level };

        let level = resolve(&mut self.volume, Some(call.volume), 1.5).unwrap_or(100.0);
        let lines = ui.wheel(r);
        if lines != 0.0 && call.pid != 0 {
            let step = wheel_step(lines, &mut self.wheel, cx.settings.volume_step) as f64;
            self.turn(ui, &call, (level + step).clamp(0.0, 100.0));
        }
        let turning = self.turned.is_some_and(|t| t.elapsed().as_secs_f32() < 1.2);
        let shown = self.volume.map_or(level, |p| p.value);
        let time = if turning { format!("{}%", shown.round()) } else { clock(secs) };
        let ink = if turning { cx.theme.text } else { green(cx) };

        if let Some((x, y)) = ui.stacked(r, span, &time, ink) {
            if ui.card(r, true) {
                ui.toggle_flyout = true;
            }
            face(ui, &call.app, [x - 9.0, y - 9.0, 18.0, 18.0], voice);
            return;
        }

        let icon = r[3] - 14.0;
        let d = (r[3] - 8.0).min(34.0);
        let two = span != Span::One;
        let hang = [ui.at(r, r[2] - 5.0 - d, d), cy - d / 2.0, d, d];
        let mic = [ui.at(r, r[2] - 10.0 - 2.0 * d, d), cy - d / 2.0, d, d];
        let on_key = two && (ui.hovered(hang) || ui.hovered(mic));
        if ui.card(r, true) && !on_key {
            ui.toggle_flyout = true;
        }
        let ix = ui.at(r, 8.0, icon);
        face(ui, &call.app, [ix, cy - icon / 2.0, icon, icon], voice);
        let tw = r[2] - 8.0 - icon - 9.0 - if two { 2.0 * d + 22.0 } else { 8.0 };
        ui.label_ltr(&time, cx.size.font, 600, ui.at(r, 8.0 + icon + 9.0, tw), tw + 2.0, cy, if cx.rtl { Align::End } else { Align::Start }, ink);
        if !two {
            if muted {
                let (bx, by) = (ix + icon - 6.0, cy + icon / 2.0 - 7.0);
                ui.quad(Quad::new(bx - 1.0, by - 1.0, 13.0, 13.0, RED).radius(6.5));
                ui.glyph(MIC_OFF, 8.0, bx + 5.5, by + 5.5, [1.0; 4]);
            }
            return;
        }
        let g = (d * 0.47).round();
        if !muted && self.you.level > 0.02 && !crate::motion::reduced() {
            let by = 1.0 + 1.5 * self.you.level;
            ui.quad(Quad::new(mic[0] - by, mic[1] - by, d + 2.0 * by, d + 2.0 * by, [0.0; 4]).radius(d / 2.0 + by).border(1.4, with_alpha(green(cx), (0.2 + self.you.level).min(0.95))));
        }
        let (mg, mc) = if muted { (MIC_OFF, RED) } else { (glyph::MIC, green(cx)) };
        if round(ui, mic, mg, g, mc, false, cx.t(if muted { "call.unmute" } else { "call.mute" })) {
            self.mute(ui, !muted);
        }
        if round(ui, hang, HANG, g, RED, true, cx.t("call.hang")) {
            self.hang(ui, &call);
        }
    }

    fn flyout_width(&self, _cx: &Cx) -> Option<f32> {
        Some(CARD_W)
    }

    fn flyout(&mut self, ui: &mut Ui, r: [f32; 4]) -> f32 {
        let cx = ui.cx;
        let (text_c, muted_c) = (cx.theme.text, cx.theme.muted);
        let audio = cx.data.get("audio:state");
        let muted = self.muted(cx);
        let mut y = r[1];
        match self.current(cx) {
            None => {
                let past = self.past.as_ref().and_then(|p| p.ended.map(|at| (p.name.clone(), p.lasted, at.elapsed().as_secs_f32())));
                let just = past.filter(|p| p.2 < 30.0);
                let (title, sub) = match &just {
                    Some((name, lasted, _)) => (cx.t("call.ended"), format!("{name} · {}", clock(*lasted))),
                    None => (cx.t("call.none"), cx.t("call.noneHint").to_string()),
                };
                ui.quad(Quad::new(r[0], y, r[2], 68.0, cx.theme.card).radius(14.0));
                let bx = ui.at(r, 14.0, 40.0);
                ui.quad(Quad::new(bx, y + 14.0, 40.0, 40.0, cx.theme.track).radius(20.0));
                ui.glyph(if just.is_some() { HANG } else { PHONE }, 18.0, bx + 20.0, y + 34.0, muted_c);
                let w = r[2] - 66.0 - 12.0;
                ui.label(title, 14.0, 600, ui.at(r, 66.0, w), w, y + 25.0, Align::Start, text_c);
                ui.label(&sub, 12.0, 400, ui.at(r, 66.0, w), w, y + 44.0, Align::Start, muted_c);
                y += 80.0;
                if let Some((_, _, since)) = just {
                    if Self::hides(cx) && !(muted && self.muted_here) {
                        if since > 2.2 {
                            ui.close_flyout = true;
                        }
                        ui.wake_in((2.3 - since).max(0.05));
                    }
                }
            }
            Some(call) => {
                let deaf = self.deaf(&call);
                self.listen(&call, muted, deaf);
                ui.wake_in(0.033);
                let all = self.all(cx);
                let secs = seconds(call.since, cx.now.timestamp_millis());
                let note = cx.data.get("call:note");
                let told = text(note, "app").eq_ignore_ascii_case(&call.app) && num(note, "at").is_some_and(|at| cx.now.timestamp_millis() as f64 - at < 9_000.0);
                let h = 214.0 + if all.len() > 1 { 34.0 } else { 0.0 } + if told { 34.0 } else { 0.0 };
                ui.quad(Quad::new(r[0], y, r[2], h, cx.theme.card).radius(16.0));
                let p = [r[0] + 14.0, y + 14.0, r[2] - 28.0, h - 28.0];
                let face_x = ui.at(p, 0.0, 46.0);
                face(ui, &call.app, [face_x, p[1], 46.0, 46.0], if crate::motion::reduced() { 0.0 } else { self.others.level });
                let badge = muted.then(|| (cx.t("call.muted"), ui.measure(cx.t("call.muted"), 11.0, 600) + 30.0));
                let w = p[2] - 60.0 - badge.map_or(0.0, |b| b.1 + 8.0);
                ui.label(&call.name, 16.0, 600, ui.at(p, 60.0, w), w, p[1] + 14.0, Align::Start, text_c);
                ui.label_ltr(&clock(secs), 14.0, 600, ui.at(p, 60.0, w), w, p[1] + 34.0, if cx.rtl { Align::End } else { Align::Start }, green(cx));
                if let Some((label, bw)) = badge {
                    let bx = ui.at(p, p[2] - bw, bw);
                    ui.quad(Quad::new(bx, p[1] + 3.0, bw, 22.0, with_alpha(RED, 0.2)).radius(11.0));
                    ui.glyph(MIC_OFF, 11.0, ui.at([bx, 0.0, bw, 0.0], 7.0, 12.0) + 6.0, p[1] + 14.0, RED);
                    ui.label(label, 11.0, 600, ui.at([bx, 0.0, bw, 0.0], 21.0, bw - 27.0), bw - 26.0, p[1] + 14.0, Align::Start, RED);
                }
                let mut at = p[1] + 60.0;
                if all.len() > 1 {
                    let mut x = 0.0;
                    for c in &all {
                        let on = c.app == call.app;
                        let bw = (ui.measure(&c.name, 11.5, 600) + 20.0).min(p[2] / 2.0 - 4.0);
                        if x + bw > p[2] {
                            break;
                        }
                        let b = [ui.at(p, x, bw), at, bw, 24.0];
                        let fill = if on { cx.theme.accent } else if ui.hovered(b) { cx.theme.card_hover } else { cx.theme.track };
                        ui.quad(Quad::new(b[0], b[1], b[2], b[3], fill).radius(12.0));
                        ui.label(&c.name, 11.5, 600, b[0] + 9.0, bw - 18.0, at + 12.0, Align::Center, if on { ink_on(fill) } else { text_c });
                        if ui.clicked_named(b, &c.name) {
                            self.picked = Some(c.app.clone());
                            (self.volume, self.sound, self.you, self.others) = (None, None, Voice::default(), Voice::default());
                        }
                        x += bw + 6.0;
                    }
                    at += 34.0;
                }
                let names = [cx.t("call.you"), cx.t("call.others"), cx.t("volume.title")];
                let lw = names.iter().map(|n| ui.measure(n, 12.0, 400)).fold(44.0f32, f32::max).min(96.0) + 14.0;
                for (name, v) in [(names[0], self.you), (names[1], self.others)] {
                    ui.label(name, 12.0, 400, ui.at(p, 0.0, lw - 8.0), lw - 8.0, at + 7.0, Align::Start, muted_c);
                    let mw = p[2] - lw;
                    meter(ui, [ui.at(p, lw, mw), at + 1.0, mw, 12.0], &v);
                    at += 24.0;
                }
                let level = resolve(&mut self.volume, Some(call.volume), 1.5).unwrap_or(100.0);
                ui.label(names[2], 12.0, 400, ui.at(p, 0.0, lw - 8.0), lw - 8.0, at + 7.0, Align::Start, muted_c);
                let sw = p[2] - lw - 44.0;
                if let Some(v) = ui.slider(1, [ui.at(p, lw + 2.0, sw), at + 5.0, sw, 4.0], level as f32 / 100.0, cx.theme.accent, cx.rtl, 0.02).filter(|_| call.pid != 0) {
                    self.turn(ui, &call, (v * 100.0).round() as f64);
                }
                ui.label_ltr(&format!("{}%", level.round()), 12.0, 600, ui.at(p, p[2] - 38.0, 38.0), 38.0, at + 7.0, if cx.rtl { Align::Start } else { Align::End }, text_c);
                at += 28.0;
                let kw = (p[2] - 3.0 * 8.0) / 4.0;
                let place = |ui: &Ui, i: usize| [ui.at(p, i as f32 * (kw + 8.0), kw), at, kw, 50.0];
                let b = place(ui, 0);
                if key(ui, b, Key { g: if muted { MIC_OFF } else { glyph::MIC }, label: cx.t("call.mic"), tint: muted.then_some(RED), solid: false, ready: true }) {
                    self.mute(ui, !muted);
                }
                let b = place(ui, 1);
                let g = if deaf { speaker(0.0, true) } else { HEADPHONES };
                if key(ui, b, Key { g, label: cx.t("call.sound"), tint: deaf.then_some(RED), solid: false, ready: call.pid != 0 }) {
                    self.sound = Some(Pending { value: if deaf { 0.0 } else { 1.0 }, at: Instant::now() });
                    ui.act(Act::AppMute(call.pid, !deaf));
                    ui.act(Act::Poke(Need::Call));
                }
                let b = place(ui, 2);
                if key(ui, b, Key { g: glyph::OPEN, label: cx.t("call.open"), tint: None, solid: false, ready: true }) {
                    ui.act(Act::ShowPlayer(call.app.clone()));
                    ui.close_flyout = true;
                }
                let b = place(ui, 3);
                if key(ui, b, Key { g: HANG, label: cx.t("call.hang"), tint: Some(RED), solid: true, ready: true }) {
                    self.hang(ui, &call);
                }
                if told {
                    ui.wrapped(cx.t("call.openedInstead"), 11.0, 400, p[0], p[2], at + 58.0, 14.0, AMBER);
                }
                y += h + 12.0;
            }
        }
        y = devices(ui, r, y, cx.t("call.speakInto"), list(audio, "inputs"), 11, true);
        y = devices(ui, r, y, cx.t("call.listenOn"), list(audio, "devices"), 12, false);
        y - 8.0 - r[1]
    }

    fn opened(&mut self, acts: &mut Vec<Act>) {
        self.past.take_if(|p| p.ended.is_some());
        acts.push(Act::Poke(Need::Call));
    }

    fn needs(&self, open: bool) -> Vec<Need> {
        let mut v = vec![Need::Call];
        if open {
            v.push(Need::Audio);
        }
        if self.muted_here {
            v.push(Need::Mic);
        }
        v
    }

    fn options(&mut self, ui: &mut Ui, r: [f32; 4]) -> f32 {
        let cx = ui.cx;
        let now = cx.opt("idle").unwrap_or("hide");
        option_choice(ui, r, r[1], "idle", cx.t("call.idle"), &[("hide", cx.t("call.idleHide")), ("show", cx.t("call.idleShow"))], now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dock::Button;
    use crate::ui::theme;
    use crate::widgets::ui::Input;
    use crate::widgets::{CxParts, Data};
    use lucent_core::i18n::Lang;
    use lucent_core::storage::settings::Settings;
    use serde_json::json;

    struct Fixed;
    impl Measure for Fixed {
        fn measure(&mut self, s: &str, st: lucent_render::TextStyle) -> [f32; 2] {
            [s.chars().count() as f32 * st.size * 0.56, st.size * 1.3]
        }
        fn has_icons(&self) -> bool {
            true
        }
    }

    const APP: &str = r"C:\windows\notepad.exe";

    fn call(app: &str, name: &str, ago: i64, deaf: bool) -> Value {
        json!({ "app": app, "sound": "nobody.exe", "name": name, "pid": 7, "since": chrono::Local::now().timestamp_millis() - ago, "deaf": deaf, "volume": 80 })
    }

    fn talking(muted: bool) -> Data {
        let mut d = Data::default();
        d.apply("call", json!({ "calls": [call(APP, "Discord", 762_300, false)], "muted": muted }));
        d.apply(
            "audio:state",
            json!({
                "available": true, "volume": 40, "muted": false,
                "inputs": [{ "id": "m1", "name": "Microphone (HyperX QuadCast)", "isDefault": true }, { "id": "m2", "name": "Headset Microphone", "isDefault": false }],
                "devices": [{ "id": "s1", "name": "Speakers (Realtek(R) Audio)", "isDefault": true }, { "id": "s2", "name": "Headphones", "isDefault": false }],
            }),
        );
        d
    }

    struct Seen {
        acts: Vec<Act>,
        opens: bool,
        closes: bool,
        texts: Vec<String>,
        height: f32,
    }

    fn see(w: &mut CallTile, data: &Data, settings: &Settings, lang: Lang, card: bool, click: Option<(f32, f32)>) -> Seen {
        let (theme, size) = (theme::theme("black", ""), theme::size("medium"));
        let parts = CxParts { settings, theme: &theme, size: &size, lang, now: chrono::Local::now(), card_radius: 14.0, icons: &Default::default(), pictures: &Default::default() };
        let cx = parts.cx(data, "call-1");
        let mut input = Input { cursor: (-50.0, -50.0), ..Default::default() };
        if let Some(p) = click {
            input.pointer_down(Button::Left, p);
            input.pointer_up(Button::Left, p);
        }
        let mut p = crate::ui::paint::Painter::new(1.0, (400.0, 700.0));
        let (mut acts, mut m) = (Vec::new(), Fixed);
        let mut ui = Ui::new(&mut p, &mut m, &mut input, &mut acts, &cx, 1.0);
        let mut height = 0.0;
        if card {
            height = w.flyout(&mut ui, [12.0, 12.0, CARD_W - 24.0, 596.0]);
        } else {
            w.tile(&mut ui, [0.0, 0.0, TILE, 38.0], Span::Two);
        }
        let (opens, closes) = (ui.toggle_flyout, ui.close_flyout);
        Seen { acts, opens, closes, texts: p.texts.iter().map(|t| t.text.clone()).collect(), height }
    }

    const TILE: f32 = 170.0;

    fn width(w: &mut CallTile, data: &Data, settings: &Settings, span: Span) -> f32 {
        let (theme, size) = (theme::theme("black", ""), theme::size("medium"));
        let parts = CxParts { settings, theme: &theme, size: &size, lang: Lang::En, now: chrono::Local::now(), card_radius: 14.0, icons: &Default::default(), pictures: &Default::default() };
        w.width(&parts.cx(data, "call-1"), &mut Fixed, span, &size)
    }

    #[test]
    fn it_takes_room_only_during_a_call() {
        let (mut w, mut s) = (CallTile::default(), Settings::default());
        assert_eq!(width(&mut w, &Data::default(), &s, Span::Two), 0.0);
        let (one, two) = (width(&mut w, &talking(false), &s, Span::One), width(&mut w, &talking(false), &s, Span::Two));
        assert!(one > 60.0 && two > one + 60.0 && two < 206.0, "{one} {two}");
        s.widget_options.entry("call-1".into()).or_default().insert("idle".into(), "show".into());
        assert!(width(&mut CallTile::default(), &Data::default(), &s, Span::Two) > 50.0);
    }

    #[test]
    fn a_microphone_muted_here_is_never_forgotten() {
        let (mut w, s) = (CallTile::default(), Settings::default());
        let mic = (TILE - 10.0 - 45.0, 19.0);
        let seen = see(&mut w, &talking(false), &s, Lang::En, false, Some(mic));
        assert_eq!(seen.acts, [Act::MicMute(true), Act::Poke(Need::Call)]);
        assert!(!seen.opens, "the button is not the tile");
        let mut over = Data::default();
        over.apply("call", json!({ "calls": [], "muted": false }));
        w.mic = None;
        assert!(width(&mut w, &over, &s, Span::Two) > 50.0, "the call ended muted: the tile stays");
        assert!(w.needs(false).contains(&Need::Mic));
        over.apply("mic", json!({ "muted": true }));
        assert!(width(&mut w, &over, &s, Span::Two) > 50.0);
        assert_eq!(see(&mut w, &over, &s, Lang::En, false, Some((20.0, 19.0))).acts, [Act::MicMute(false), Act::Poke(Need::Call)]);
        over.apply("mic", json!({ "muted": false }));
        assert_eq!(width(&mut w, &over, &s, Span::Two), 0.0);
    }

    #[test]
    fn hanging_up_takes_the_call_away_at_once_and_brings_it_back_when_it_could_not() {
        let (mut w, s, mut data) = (CallTile::default(), Settings::default(), talking(false));
        let seen = see(&mut w, &data, &s, Lang::En, false, Some((TILE - 20.0, 19.0)));
        assert_eq!(seen.acts, [Act::HangUp(APP.into())]);
        assert_eq!(width(&mut w, &data, &s, Span::Two), 0.0);
        data.apply("call:note", json!({ "app": APP, "at": chrono::Local::now().timestamp_millis() }));
        assert!(width(&mut w, &data, &s, Span::Two) > 100.0);
        let card = see(&mut w, &data, &s, Lang::En, true, None);
        assert!(card.texts.iter().any(|t| t.contains("could not hang up")), "{:?}", card.texts);
    }

    #[test]
    fn the_card_has_every_control() {
        let (s, data) = (Settings::default(), talking(false));
        let at = |i: f32| (26.0 + i * 74.0 + 30.0, 12.0 + 14.0 + 60.0 + 24.0 * 2.0 + 28.0 + 25.0);
        let click = |p| see(&mut CallTile::default(), &data, &s, Lang::En, true, Some(p));
        assert_eq!(click(at(0.0)).acts, [Act::MicMute(true), Act::Poke(Need::Call)]);
        assert_eq!(click(at(1.0)).acts, [Act::AppMute(7, true), Act::Poke(Need::Call)]);
        let open = click(at(2.0));
        assert!(open.closes && open.acts == [Act::ShowPlayer(APP.into())]);
        assert_eq!(click(at(3.0)).acts, [Act::HangUp(APP.into())]);
        let y = 12.0 + 214.0 + 12.0 + 20.0;
        assert_eq!(click((100.0, y + 18.0)).acts, [], "it is in use");
        assert_eq!(click((100.0, y + 58.0)).acts, [Act::AudioDevice("m2".into())]);
        assert_eq!(click((100.0, y + 76.0 + 12.0 + 20.0 + 58.0)).acts, [Act::AudioDevice("s2".into())]);
        assert!(see(&mut CallTile::default(), &data, &s, Lang::En, false, Some((60.0, 19.0))).opens);
    }

    #[test]
    fn a_second_call_can_be_picked() {
        let (mut w, s, mut data) = (CallTile::default(), Settings::default(), talking(false));
        data.apply("call", json!({ "calls": [call(APP, "Discord", 9_000, false), call(r"C:\chrome.exe", "Chrome", 90_000, true)], "muted": false }));
        assert!(see(&mut w, &data, &s, Lang::En, true, None).texts.contains(&"00:09".to_string()));
        see(&mut w, &data, &s, Lang::En, true, Some((26.0 + 80.0, 12.0 + 74.0 + 12.0)));
        assert_eq!(w.picked.as_deref(), Some(r"C:\chrome.exe"));
        assert!(see(&mut w, &data, &s, Lang::En, true, None).texts.contains(&"01:30".to_string()));
    }

    #[test]
    fn a_call_that_ends_says_how_long_it_was() {
        let (mut w, s) = (CallTile::default(), Settings::default());
        see(&mut w, &talking(false), &s, Lang::En, true, None);
        let mut over = Data::default();
        over.apply("call", json!({ "calls": [], "muted": false }));
        let seen = see(&mut w, &over, &s, Lang::En, true, None);
        assert!(seen.texts.contains(&"Call ended".to_string()) && seen.texts.iter().any(|t| t.contains("12:42")), "{:?}", seen.texts);
        assert!(!seen.closes);
    }

    #[test]
    fn the_card_fits_in_every_language() {
        for code in ["fr", "en", "es", "de", "tr", "ar", "ja", "pt", "it", "ru", "ko", "zh", "nl", "fa", "uk", "pl", "he"] {
            let seen = see(&mut CallTile::default(), &talking(true), &Settings::default(), Lang::parse(code), true, None);
            assert!(seen.height > 380.0 && seen.height <= 596.0, "{code}: {}", seen.height);
        }
    }

    #[test]
    fn a_voice_rises_fast_and_falls_slowly() {
        assert_eq!((loudness(0.0), loudness(1.0)), (0.0, 1.0));
        assert!(loudness(0.1) > 0.5 && loudness(0.005) < 0.1);
        let mut v = Voice::default();
        v.step(1.0, 0.05);
        assert!(v.level > 0.8 && v.top == v.level);
        let top = v.top;
        v.step(0.0, 0.05);
        assert!(v.level > 0.4 && v.top == top);
        for _ in 0..80 {
            v.step(0.0, 0.05);
        }
        assert!(v.level < 0.01 && v.top < 0.02);
    }

    #[test]
    #[ignore = "needs a GPU and LUCENT_SHOTS"]
    fn shots_of_the_call() {
        use winit::event::WindowEvent;
        use winit::event_loop::ActiveEventLoop;
        use winit::platform::windows::EventLoopBuilderExtWindows;
        struct App;
        impl winit::application::ApplicationHandler for App {
            fn window_event(&mut self, _: &ActiveEventLoop, _: winit::window::WindowId, _: WindowEvent) {}
            fn resumed(&mut self, event_loop: &ActiveEventLoop) {
                let dir = std::path::PathBuf::from(std::env::var("LUCENT_SHOTS").expect("LUCENT_SHOTS"));
                let mut gpus = Vec::new();
                let size = theme::size("medium");
                let two = || {
                    let mut d = talking(false);
                    d.apply("call", json!({ "calls": [call(APP, "Discord", 762_300, false), call(r"C:\windows\regedit.exe", "Google Chrome", 90_000, true)], "muted": false }));
                    d
                };
                let cases: Vec<(&str, &str, Lang, Data, (f32, f32))> = vec![
                    ("talk", "black", Lang::En, talking(false), (0.32, 0.08)),
                    ("loud", "obsidian", Lang::En, talking(false), (0.75, 0.5)),
                    ("muted", "black", Lang::Pl, talking(true), (0.3, 0.2)),
                    ("two", "black", Lang::De, two(), (0.02, 0.3)),
                    ("light", "frost", Lang::En, talking(false), (0.3, 0.1)),
                    ("arabic", "black", Lang::Ar, talking(true), (0.3, 0.1)),
                    ("none", "black", Lang::En, Data::default(), (0.0, 0.0)),
                ];
                for (name, theme_id, lang, data, levels) in cases {
                    *PRETEND.lock() = Some(levels);
                    let settings = Settings { theme: theme_id.into(), ..Default::default() };
                    let theme = theme::theme(theme_id, "");
                    let style = crate::panel::Style { settings: &settings, theme: &theme, size: &size, lang };
                    let mut panel = crate::panel::Panel::new(event_loop, &mut gpus, (0, 0), (CARD_W, 600.0), 22.0, lang, "LucentObsidianCall", false).unwrap();
                    let (mut big, mut small, mut card) = (CallTile::default(), CallTile::default(), CallTile::default());
                    for i in 0..14 {
                        if i == 13 {
                            panel.shot = Some(dir.join(format!("call-{name}.png")));
                        }
                        std::thread::sleep(std::time::Duration::from_millis(60));
                        panel.draw(&style, &data, |ui, r| {
                            let (a, b) = (big.width(ui.cx, &mut *ui.m, Span::Two, &size), small.width(ui.cx, &mut *ui.m, Span::One, &size));
                            big.tile(ui, [r[0] + 12.0, r[1] + 12.0, a, 38.0], Span::Two);
                            small.tile(ui, [r[0] + 24.0 + a, r[1] + 12.0, b, 38.0], Span::One);
                            card.flyout(ui, [r[0] + 12.0, r[1] + 66.0, r[2] - 24.0, 520.0]);
                        });
                    }
                }
                *PRETEND.lock() = None;
                event_loop.exit();
            }
        }
        winit::event_loop::EventLoop::builder().with_any_thread(true).build().unwrap().run_app(&mut App).unwrap();
    }
}
