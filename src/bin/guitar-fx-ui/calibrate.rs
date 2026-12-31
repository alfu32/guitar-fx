//! Setup → Calibrate instrument: pluck each string at a few frets so the tab detector can learn
//! the voice of this guitar, then train it on those notes.

use eframe::egui;
use guitar_fx_core::chain::Meters;
use guitar_fx_core::tabnet::{self, Calibration, Fft, TabNet, OPEN};
use guitar_fx_core::profiles;
use guitar_fx_core::trainer::{self, Progress};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;

const STRING_NAMES: [&str; 6] = ["low E (6th string)", "A (5th string)", "D (4th string)", "G (3rd string)", "B (2nd string)", "high E (1st string)"];
const NOTE_NAMES: [&str; 12] = ["C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B"];

/// Frets drawn on the board: 0 (open) to this one.
const SHOWN: usize = 14;

/// A recording under review, with what the detector makes of it.
struct Shown {
    clip: Vec<f32>,
    /// Where the stretch the detector reads (and training uses) starts, in samples of `clip`.
    win: usize,
    verdict: String,
    matches: bool,
    usable: bool,
    wave: Vec<(f32, f32)>,
}

pub struct CalibUi {
    full: bool,
    cal: Calibration,
    targets: Vec<(u8, u8)>,
    /// The spot on the fretboard being looked at or recorded.
    sel: (u8, u8),
    /// Waiting for the player to pluck the selected spot.
    armed: bool,
    /// A note just recorded: nothing is stored until the player says it was a good one.
    pending: Option<Shown>,
    /// The stored recording of the selected spot, analysed once for display.
    stored: Option<((u8, u8), Shown)>,
    message: String,
    job: Option<Arc<Progress>>,
    steps: usize,
    net: Arc<TabNet>,
    fft: Fft,
    /// The trained instruments (calibration profiles) the player keeps.
    instruments: Vec<String>,
    instrument: String,
    name_edit: String,
    note: String,
    confirm_delete: bool,
}

impl Default for CalibUi {
    fn default() -> Self {
        let cal = Calibration::default();
        let mut s = Self {
            full: false,
            cal,
            targets: Vec::new(),
            sel: (0, 0),
            armed: false,
            pending: None,
            stored: None,
            message: String::new(),
            job: None,
            steps: 1200,
            net: TabNet::shipped(),
            fft: Fft::new(),
            instruments: Vec::new(),
            instrument: String::new(),
            name_edit: String::new(),
            note: String::new(),
            confirm_delete: false,
        };
        s.refresh_instruments();
        s.reload(None);
        s.targets = targets(s.full);
        s
    }
}

fn targets(full: bool) -> Vec<(u8, u8)> {
    let frets: &[u8] = if full { &[0, 2, 4, 5, 7, 9, 12, 14] } else { &[0, 5, 9, 12] };
    (0..6u8).flat_map(|s| frets.iter().map(move |&f| (s, f))).collect()
}

fn note_name(string: u8, fret: u8) -> String {
    let m = OPEN[string as usize] + fret;
    format!("{}{}", NOTE_NAMES[(m % 12) as usize], m as i32 / 12 - 1)
}

/// Samples before the analysed stretch in a stored recording.
fn lead() -> usize {
    (0.06 * tabnet::RATE) as usize
}

/// The recording as it is stored: the chosen stretch placed where training expects it.
fn trimmed(sh: &Shown) -> Vec<f32> {
    let want = lead() + tabnet::WIN + (0.2 * tabnet::RATE) as usize;
    let from = sh.win.saturating_sub(lead());
    let mut v = vec![0.0; lead().saturating_sub(sh.win)];
    let room = want - v.len();
    v.extend(sh.clip.iter().skip(from).take(room));
    v
}

const GREEN: egui::Color32 = egui::Color32::from_rgb(90, 200, 120);
const AMBER: egui::Color32 = egui::Color32::from_rgb(240, 170, 60);

impl CalibUi {
    /// Called every frame while the Setup window is closed: never leave the Listener recording.
    pub fn idle(&mut self, meters: Option<&Meters>) {
        if self.armed {
            self.disarm(meters);
        }
    }

    fn refresh_instruments(&mut self) {
        self.instruments = profiles::names();
        if self.instruments.is_empty() {
            // a first run: the default instrument exists as soon as there is something to keep
            let _ = profiles::create(profiles::DEFAULT_NAME);
            self.instruments = profiles::names();
        }
        self.instrument = profiles::active();
    }

    /// Load the active instrument's recordings and detector.
    fn reload(&mut self, meters: Option<&Meters>) {
        self.disarm(meters);
        self.pending = None;
        self.stored = None;
        self.confirm_delete = false;
        self.cal = std::fs::read(tabnet::calibration_path()).ok().and_then(|b| Calibration::from_bytes(&b).ok()).unwrap_or_default();
        self.net = TabNet::current();
        if let Some(m) = meters {
            m.bump_tab_model();
        }
    }

    fn switch_to(&mut self, name: &str, meters: Option<&Meters>) {
        match profiles::set_active(name) {
            Ok(()) => {
                self.refresh_instruments();
                self.reload(meters);
                self.note.clear();
            }
            Err(e) => self.note = e,
        }
    }

    /// Add, rename, copy and delete instruments; the list is the player's own.
    fn instruments_ui(&mut self, ui: &mut egui::Ui, meters: Option<&Meters>, busy: bool) {
        let mut pick: Option<String> = None;
        ui.horizontal(|ui| {
            ui.label("Instrument:");
            egui::ComboBox::from_id_salt("instrument").width(200.0).selected_text(self.instrument.clone()).show_ui(ui, |ui| {
                for n in &self.instruments {
                    let label = if profiles::has_model(n) { format!("{n}  (trained)") } else { n.clone() };
                    if ui.selectable_label(*n == self.instrument, label).clicked() {
                        pick = Some(n.clone());
                    }
                }
            });
            ui.weak(if profiles::has_model(&self.instrument) { "trained on its recordings" } else { "uses the shipped detector until trained" });
        });
        ui.add_enabled_ui(!busy, |ui| {
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut self.name_edit).desired_width(150.0).hint_text("name"));
                let named = !self.name_edit.trim().is_empty();
                let mut result: Option<Result<String, String>> = None;
                if ui.add_enabled(named, egui::Button::new("Add new")).on_hover_text("An empty instrument: record its notes, then train").clicked() {
                    result = Some(profiles::create(&self.name_edit));
                }
                if ui.add_enabled(named, egui::Button::new("Rename")).clicked() {
                    result = Some(profiles::rename(&self.instrument, &self.name_edit));
                }
                if ui.add_enabled(named, egui::Button::new("Copy")).on_hover_text("A new instrument that starts as a copy of this one").clicked() {
                    result = Some(profiles::duplicate(&self.instrument, &self.name_edit));
                }
                let can_delete = self.instruments.len() > 1;
                let label = if self.confirm_delete { "Really delete?" } else { "Delete" };
                if ui.add_enabled(can_delete, egui::Button::new(label)).clicked() {
                    if self.confirm_delete {
                        match profiles::delete(&self.instrument) {
                            Ok(now) => {
                                self.refresh_instruments();
                                self.reload(meters);
                                self.note = format!("Deleted. Now using “{now}”.");
                            }
                            Err(e) => self.note = e,
                        }
                    } else {
                        self.confirm_delete = true;
                    }
                }
                if let Some(r) = result {
                    self.confirm_delete = false;
                    match r {
                        Ok(name) => {
                            let renamed = self.instrument != name && profiles::active() == name;
                            self.name_edit.clear();
                            if renamed {
                                self.refresh_instruments();
                                self.note = format!("Now called “{name}”.");
                            } else {
                                pick = Some(name);
                            }
                        }
                        Err(e) => self.note = e,
                    }
                }
            });
        });
        ui.weak(if self.note.is_empty() { " " } else { &self.note });
        if let Some(n) = pick {
            if n != self.instrument {
                self.switch_to(&n, meters);
            } else {
                self.refresh_instruments();
            }
        }
    }

    fn disarm(&mut self, meters: Option<&Meters>) {
        self.armed = false;
        if let Some(m) = meters {
            m.set_capturing(false);
        }
    }

    fn arm(&mut self, meters: Option<&Meters>) {
        self.pending = None;
        match meters {
            Some(m) => {
                m.set_capturing(true);
                self.armed = true;
                self.message.clear();
            }
            None => self.message = "Audio is not running: press “Start audio” above first.".into(),
        }
    }

    fn select(&mut self, pos: (u8, u8), meters: Option<&Meters>) {
        if pos != self.sel {
            self.disarm(meters);
            self.pending = None;
            self.stored = None;
            self.sel = pos;
        }
    }

    fn analyse(&self, s: u8, f: u8, clip: Vec<f32>) -> Shown {
        let n = 240;
        let step = (clip.len() / n).max(1);
        let wave = clip.chunks(step).map(|c| (c.iter().cloned().fold(0.0f32, f32::min), c.iter().cloned().fold(0.0f32, f32::max))).collect();
        let mut sh = Shown { clip, win: lead(), verdict: String::new(), matches: false, usable: false, wave };
        self.rejudge(s, f, &mut sh);
        sh
    }

    /// What the detector makes of the chosen stretch.
    fn rejudge(&self, s: u8, f: u8, sh: &mut Shown) {
        let rms = (sh.clip.iter().map(|v| v * v).sum::<f32>() / sh.clip.len().max(1) as f32).sqrt();
        sh.matches = false;
        sh.usable = false;
        if rms < 0.002 {
            sh.verdict = "Hardly any sound was recorded.".into();
            return;
        }
        let Some(window) = sh.clip.get(sh.win..sh.win + tabnet::WIN) else {
            sh.verdict = "The chosen stretch runs past the end of the recording.".into();
            return;
        };
        let probs = self.net.note_probs(&self.fft.features(window));
        let want = OPEN[s as usize] as usize + f as usize;
        sh.matches = want.checked_sub(tabnet::NOTE_LO).and_then(|i| probs.get(i)).copied().unwrap_or(0.0) >= 0.2;
        let heard: Vec<String> = probs
            .iter()
            .enumerate()
            .filter(|(_, v)| **v > 0.5)
            .map(|(i, _)| {
                let m = i + tabnet::NOTE_LO;
                format!("{}{}", NOTE_NAMES[m % 12], m as i32 / 12 - 1)
            })
            .collect();
        let heard = if heard.is_empty() { "no clear note".to_string() } else { heard.join(", ") };
        sh.verdict = if sh.matches { format!("Sounds like {}.", note_name(s, f)) } else { format!("Expected {}, but it sounds like {heard}.", note_name(s, f)) };
        sh.usable = true;
    }

    fn keep(&mut self, meters: Option<&Meters>) {
        let Some(p) = self.pending.take() else { return };
        let (s, f) = self.sel;
        self.cal.set(s, f, trimmed(&p));
        let _ = std::fs::create_dir_all(guitar_fx_core::paths::config_dir());
        let _ = std::fs::write(tabnet::calibration_path(), self.cal.to_bytes());
        self.stored = None;
        // on to the next suggested spot that has no recording yet, ready for its pluck
        let at = self.targets.iter().position(|t| *t == (s, f)).unwrap_or(0);
        let next = (1..=self.targets.len()).map(|k| self.targets[(at + k) % self.targets.len()]).find(|t| self.cal.get(t.0, t.1).is_none());
        match next {
            Some(t) => {
                self.sel = t;
                self.arm(meters);
            }
            None => {
                self.disarm(meters);
                self.message = "Every suggested note is recorded. Press “Train on my guitar”, or click any spot to redo it.".into();
            }
        }
    }

    fn step(&mut self, dir: i32, meters: Option<&Meters>) {
        let n = self.targets.len() as i32;
        let at = self.targets.iter().position(|t| *t == self.sel);
        let to = match at {
            Some(i) => (i as i32 + dir).rem_euclid(n) as usize,
            None => if dir > 0 { 0 } else { n as usize - 1 },
        };
        let t = self.targets[to];
        self.select(t, meters);
    }

    fn board(&mut self, ui: &mut egui::Ui, meters: Option<&Meters>) {
        let label_w = 22.0;
        let width = ui.available_width();
        let (resp, painter) = ui.allocate_painter(egui::vec2(width, 6.0 * 24.0 + 22.0), egui::Sense::click());
        let r = resp.rect;
        let left = r.left() + label_w;
        let cw = (r.right() - left) / (SHOWN + 1) as f32;
        let top = r.top() + 20.0;
        let rh = 24.0;
        let ink = ui.visuals().weak_text_color();
        let cx = |f: usize| left + (f as f32 + 0.5) * cw;
        let cy = |s: usize| top + (5 - s) as f32 * rh + rh * 0.5; // high e on top, like a tab
        for f in [0usize, 3, 5, 7, 9, 12, 14] {
            painter.text(egui::pos2(cx(f), r.top() + 8.0), egui::Align2::CENTER_CENTER, f.to_string(), egui::FontId::proportional(11.0), ink);
        }
        painter.rect_filled(egui::Rect::from_min_max(egui::pos2(left, top), egui::pos2(r.right(), top + 6.0 * rh)), 4.0, egui::Color32::from_rgb(40, 34, 28));
        for f in 0..=SHOWN {
            let x = left + f as f32 * cw;
            let w = if f == 1 { 4.0 } else { 1.0 };
            painter.line_segment([egui::pos2(x, top), egui::pos2(x, top + 6.0 * rh)], egui::Stroke::new(w, egui::Color32::from_rgb(150, 150, 150)));
        }
        for s in 0..6usize {
            let y = cy(s);
            painter.text(egui::pos2(r.left() + 8.0, y), egui::Align2::CENTER_CENTER, &note_name(s as u8, 0)[..1], egui::FontId::proportional(11.0), ink);
            painter.line_segment([egui::pos2(left, y), egui::pos2(r.right(), y)], egui::Stroke::new(0.8 + (5 - s) as f32 * -0.1 + s as f32 * 0.35, egui::Color32::from_rgb(190, 180, 150)));
        }
        let pulse = 0.5 + 0.5 * (ui.input(|i| i.time) * 4.0).sin() as f32;
        for s in 0..6u8 {
            for f in 0..=SHOWN as u8 {
                let c = egui::pos2(cx(f as usize), cy(s as usize));
                let done = self.cal.get(s, f).is_some();
                let suggested = self.targets.contains(&(s, f));
                let chosen = (s, f) == self.sel;
                if done {
                    painter.circle_filled(c, 8.0, GREEN);
                } else if suggested {
                    painter.circle_stroke(c, 7.0, egui::Stroke::new(1.5, AMBER));
                } else {
                    painter.circle_filled(c, 2.0, egui::Color32::from_gray(100));
                }
                if chosen {
                    let w = if self.armed { 2.0 + 2.0 * pulse } else { 2.5 };
                    painter.circle_stroke(c, 11.0, egui::Stroke::new(w, if self.armed { egui::Color32::from_rgb(255, 90, 70) } else { egui::Color32::WHITE }));
                }
            }
        }
        if let Some(p) = resp.interact_pointer_pos().filter(|_| resp.clicked()) {
            if p.x > left && p.y > top && p.y < top + 6.0 * rh {
                let f = (((p.x - left) / cw) as usize).min(SHOWN) as u8;
                let s = 5 - (((p.y - top) / rh) as usize).min(5) as u8;
                self.select((s, f), meters);
            }
        }
    }

    /// The recording, with the stretch the detector reads shaded: drag it (or click) to slide it over
    /// the cleanest part. Returns true when it moved.
    fn wave(ui: &mut egui::Ui, shown: Option<&mut Shown>) -> bool {
        let (resp, p) = ui.allocate_painter(egui::vec2(ui.available_width(), 72.0), egui::Sense::click_and_drag());
        let r = resp.rect;
        p.rect_filled(r, 3.0, egui::Color32::from_rgb(24, 24, 28));
        p.line_segment([egui::pos2(r.left(), r.center().y), egui::pos2(r.right(), r.center().y)], egui::Stroke::new(1.0, egui::Color32::from_gray(60)));
        let Some(sh) = shown else { return false };
        let len = sh.clip.len().max(1) as f32;
        let to_x = |i: usize| r.left() + r.width() * i as f32 / len;
        let mut moved = false;
        let max_win = sh.clip.len().saturating_sub(tabnet::WIN);
        if let Some(pos) = resp.interact_pointer_pos() {
            if resp.dragged() || resp.clicked() {
                let centre = ((pos.x - r.left()) / r.width() * len) as isize;
                let want = if resp.clicked() { centre - tabnet::WIN as isize / 2 } else { sh.win as isize + (resp.drag_delta().x / r.width() * len) as isize };
                let win = want.clamp(0, max_win as isize) as usize;
                if win != sh.win {
                    sh.win = win;
                    moved = true;
                }
            }
        }
        let peak = sh.wave.iter().fold(0.05f32, |m, (a, b)| m.max(a.abs()).max(b.abs()));
        let n = sh.wave.len().max(1) as f32;
        let (x0, x1) = (to_x(sh.win), to_x(sh.win + tabnet::WIN).min(r.right()));
        let hot = resp.hovered() || resp.dragged();
        p.rect_filled(egui::Rect::from_min_max(egui::pos2(x0, r.top()), egui::pos2(x1, r.bottom())), 0.0, egui::Color32::from_rgba_unmultiplied(240, 170, 60, if hot { 55 } else { 34 }));
        for (i, (lo, hi)) in sh.wave.iter().enumerate() {
            let x = r.left() + r.width() * (i as f32 + 0.5) / n;
            let h = r.height() * 0.48 / peak;
            p.line_segment([egui::pos2(x, r.center().y - hi * h), egui::pos2(x, r.center().y - lo * h - 0.5)], egui::Stroke::new(1.5, GREEN));
        }
        // handles at both ends of the stretch
        for x in [x0, x1] {
            p.line_segment([egui::pos2(x, r.top()), egui::pos2(x, r.bottom())], egui::Stroke::new(2.0, AMBER));
            p.rect_filled(egui::Rect::from_center_size(egui::pos2(x, r.center().y), egui::vec2(7.0, 24.0)), 2.0, AMBER);
        }
        if hot {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
        }
        resp.on_hover_text("Drag the amber part (or click) to choose which stretch of the note is used: about a third of a second");
        moved
    }

    /// Returns true when the user asked to start the audio.
    pub fn show(&mut self, ui: &mut egui::Ui, meters: Option<&Meters>, input: &str) -> bool {
        let mut want_start = false;
        ui.heading("Calibrate instrument");
        ui.label("The program reads which string and fret you play from a small neural network. It ships trained on a model of guitar strings; recording a few notes of your own guitar teaches it your instrument.");
        ui.weak("Click a spot on the fretboard, pluck that note once, then look at the recording: slide the amber part over the cleanest stretch of the note (drag it, or click), and keep it if it is a good note, or record it again. Nothing is saved until you press Keep. Green = recorded, amber ring = suggested, red = waiting for your pluck.");
        match meters {
            None => {
                ui.horizontal(|ui| {
                    ui.colored_label(AMBER, "Audio is not running.");
                    if ui.button("Start audio").clicked() {
                        want_start = true;
                    }
                });
            }
            Some(m) => {
                ui.horizontal(|ui| {
                    ui.label(format!("Listening on: {input}"));
                    let level = ((20.0 * m.in_peak().max(1e-6).log10() + 60.0) / 60.0).clamp(0.0, 1.0);
                    // the meter is always there and never changes size; a silent input shows in its text
                    // and colour only
                    let silent = m.in_peak() < 0.002;
                    let bar = egui::ProgressBar::new(level).desired_width(220.0).text(if silent { "no signal: check the In device" } else { "guitar signal" });
                    ui.add(if silent { bar.fill(egui::Color32::from_rgb(150, 100, 40)) } else { bar });
                });
            }
        }
        if meters.is_none() && self.armed {
            self.armed = false;
        }
        let busy = self.job.as_ref().is_some_and(|j| !j.done.load(Relaxed));
        ui.add_space(4.0);
        self.instruments_ui(ui, meters, busy);

        // a note that arrived becomes a recording to review, never a stored one
        if self.armed && self.pending.is_none() {
            if let Some(m) = meters {
                if let Some(clip) = m.take_clip() {
                    let (s, f) = self.sel;
                    self.pending = Some(self.analyse(s, f, clip));
                    self.armed = false;
                }
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(60));
            }
        }

        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label("Suggested notes:");
            if ui.selectable_label(!self.full, "Quick (24)").clicked() {
                self.full = false;
                self.targets = targets(false);
            }
            if ui.selectable_label(self.full, "Thorough (48)").clicked() {
                self.full = true;
                self.targets = targets(true);
            }
        });
        self.board(ui, meters);

        let (s, f) = self.sel;
        ui.add_space(2.0);
        ui.label(egui::RichText::new(format!("{}, fret {}  ({})", STRING_NAMES[s as usize], f, note_name(s, f))).size(17.0).strong());
        // one fixed-size area for every state, so nothing moves as notes come and go
        if self.stored.as_ref().map(|x| x.0) != Some(self.sel) {
            self.stored = self.cal.get(s, f).cloned().map(|c| (self.sel, self.analyse(s, f, c)));
        }
        // the waveform: the stretch the detector reads can be slid along it
        let moved = if let Some(p) = self.pending.as_mut() {
            Self::wave(ui, Some(p))
        } else if let Some((_, sh)) = self.stored.as_mut().filter(|x| x.0 == self.sel) {
            Self::wave(ui, Some(sh))
        } else {
            Self::wave(ui, None)
        };
        if moved {
            if let Some(mut p) = self.pending.take() {
                self.rejudge(s, f, &mut p);
                self.pending = Some(p);
            } else if let Some((k, mut sh)) = self.stored.take() {
                self.rejudge(s, f, &mut sh);
                self.stored = Some((k, sh));
            }
        }
        let stored_shown = self.stored.as_ref().filter(|x| x.0 == self.sel).map(|x| &x.1);
        let status = if let Some(p) = &self.pending {
            format!("Just recorded. {}", p.verdict)
        } else if self.armed {
            "Waiting for your pluck… (one clean note, let it ring)".to_string()
        } else if let Some(sh) = stored_shown {
            format!("Recorded. {}", sh.verdict)
        } else {
            "No recording for this spot yet.".to_string()
        };
        let colour = match (&self.pending, stored_shown) {
            (Some(p), _) if !p.matches => AMBER,
            (None, Some(sh)) if !sh.matches => AMBER,
            _ => ui.visuals().text_color(),
        };
        ui.colored_label(colour, status);
        let has_pending = self.pending.is_some();
        let has_stored = stored_shown.is_some();
        let usable = self.pending.as_ref().is_some_and(|p| p.usable);
        let cut_moved = !has_pending && stored_shown.is_some_and(|sh| sh.usable && sh.win != lead());
        let armed = self.armed;
        let mut nav = 0;
        let mut do_keep = false;
        let mut do_arm = false;
        let mut do_cancel = false;
        let mut do_delete = false;
        let mut do_cut = false;
        ui.horizontal(|ui| {
            if ui.add_enabled(usable, egui::Button::new("Keep")).clicked() {
                do_keep = true;
            }
            let label = if has_pending || has_stored { "Record again" } else { "Record this note" };
            if ui.add_enabled(!armed && !busy, egui::Button::new(label)).clicked() {
                do_arm = true;
            }
            if ui.add_enabled(armed, egui::Button::new("Cancel")).clicked() {
                do_cancel = true;
            }
            if ui.add_enabled(cut_moved, egui::Button::new("Apply cut")).on_hover_text("Store the recording cut to the stretch you chose").clicked() {
                do_cut = true;
            }
            if ui.add_enabled(!has_pending && has_stored, egui::Button::new("Delete")).clicked() {
                do_delete = true;
            }
        });
        ui.horizontal(|ui| {
            if ui.button("◀ Previous").clicked() {
                nav = -1;
            }
            if ui.button("Next ▶").clicked() {
                nav = 1;
            }
        });
        if nav != 0 {
            self.step(nav, meters);
        }
        if do_keep {
            self.keep(meters);
        }
        if do_arm {
            self.arm(meters);
        }
        if do_cancel {
            self.disarm(meters);
        }
        if do_cut {
            if let Some((_, sh)) = self.stored.take() {
                self.cal.set(s, f, trimmed(&sh));
                let _ = std::fs::write(tabnet::calibration_path(), self.cal.to_bytes());
            }
        }
        if do_delete {
            self.cal.remove(s, f);
            let _ = std::fs::write(tabnet::calibration_path(), self.cal.to_bytes());
            self.stored = None;
        }
        ui.label(format!("{} spots recorded of {} suggested", self.targets.iter().filter(|t| self.cal.get(t.0, t.1).is_some()).count(), self.targets.len()));
        ui.horizontal(|ui| {
            if ui.add_enabled(!self.cal.clips.is_empty() && !busy, egui::Button::new("Forget all my recordings")).clicked() {
                self.disarm(meters);
                self.cal = Calibration::default();
                self.pending = None;
                self.stored = None;
                let _ = std::fs::remove_file(tabnet::calibration_path());
                self.message = "Recordings removed.".into();
            }
        });

        ui.add_space(4.0);
        ui.add_enabled_ui(!busy && !self.armed, |ui| {
            ui.add(egui::Slider::new(&mut self.steps, 300..=4000).text("training steps"));
            ui.horizontal(|ui| {
                if ui.add_enabled(self.cal.covered() >= 6, egui::Button::new("Train on my guitar")).on_hover_text("Needs a few recorded notes; about a minute").clicked() {
                    self.job = Some(trainer::spawn_calibration(self.cal.clone(), self.steps));
                    self.message.clear();
                }
                if ui.button("Back to the shipped detector").clicked() {
                    let _ = std::fs::remove_file(tabnet::user_model_path());
                    if let Some(m) = meters {
                        m.bump_tab_model();
                    }
                    self.message = "Using the detector that comes with the program.".into();
                }
            });
        });
        if let Some(j) = &self.job {
            if !j.done.load(Relaxed) {
                let steps = j.steps.load(Relaxed).max(1);
                ui.add(egui::ProgressBar::new((j.step.load(Relaxed) as f32 / steps as f32).clamp(0.0, 1.0)).text(j.phase.lock().unwrap().clone()));
                if ui.button("Cancel").clicked() {
                    j.cancel.store(true, Relaxed);
                }
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
            } else {
                self.message = match j.error.lock().unwrap().clone() {
                    Some(e) => format!("Training stopped: {e}"),
                    None => {
                        if let Some(m) = meters {
                            m.bump_tab_model();
                        }
                        self.net = TabNet::current();
                        format!("Done: the detector now finds {:.0}% of the notes in strums mixed from your recordings.", j.accuracy())
                    }
                };
                self.job = None;
            }
        }
        // always one reserved line, so a message appearing never pushes the panel around
        ui.label(if self.message.is_empty() { " " } else { &self.message });
        want_start
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use guitar_fx_core::tabnet::{synth_note, Rng, STRINGS, WIN};

    fn frame(ui: &mut CalibUi, m: &Meters) {
        let ctx = egui::Context::default();
        let mut out = ctx.run_ui(egui::RawInput::default(), |u| {
            ui.show(u, Some(m), "test input");
        });
        out.textures_delta.clear();
    }

    /// Any spot on the board, suggested or not, can be selected, recorded, kept, shown and trained on.
    #[test]
    fn every_spot_on_the_board_can_be_recorded_and_trained_on() {
        let dir = std::env::temp_dir().join(format!("gfx-calib-ui-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // SAFETY: this is the only test in this binary, so nothing else reads the environment meanwhile
        unsafe { std::env::set_var("XDG_CONFIG_HOME", &dir) };
        let m = Meters::default();
        let mut ui = CalibUi::default();
        let mut r = Rng::new(3);
        for s in 0..STRINGS as u8 {
            for f in 0..=SHOWN as u8 {
                ui.select((s, f), Some(&m));
                let clip = synth_note(s as usize, f as usize, WIN + (0.3 * tabnet::RATE) as usize, &mut r);
                ui.pending = Some(ui.analyse(s, f, clip));
                frame(&mut ui, &m);
                ui.keep(Some(&m));
                frame(&mut ui, &m);
            }
        }
        // sliding the stretch along a recording stores what starts there
        let long: Vec<f32> = (0..16_000).map(|i| i as f32 / 16_000.0).collect();
        ui.select((2, 3), Some(&m));
        let mut sh = ui.analyse(2, 3, long.clone());
        sh.win = lead() + 700;
        let kept = trimmed(&sh);
        assert_eq!(kept[0], long[700], "the chosen start becomes the start of the stored note");
        assert_eq!(kept.len(), lead() + tabnet::WIN + (0.2 * tabnet::RATE) as usize);
        sh.win = 100; // earlier than the usual lead-in: padded with silence
        let kept = trimmed(&sh);
        assert_eq!(kept[lead() - 100], long[0]);
        assert!(kept[..lead() - 100].iter().all(|v| *v == 0.0));
        for _ in 0..3 {
            ui.step(1, Some(&m));
            ui.step(-1, Some(&m));
            frame(&mut ui, &m);
        }
        assert!(ui.cal.get(5, 1).is_some() && ui.cal.get(0, 14).is_some());
        let p = Progress::default();
        let (_, pct) = trainer::calibrate_net(&ui.cal, 6, &p).expect("trains on every spot");
        assert!(pct >= 0.0);
    }
}
