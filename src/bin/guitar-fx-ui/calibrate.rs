//! Setup → Calibrate instrument: pluck each string at a few frets so the tab detector can learn
//! the voice of this guitar, then train it on those notes.

use eframe::egui;
use guitar_fx_core::chain::Meters;
use guitar_fx_core::tabnet::{self, Calibration, Fft, TabNet, MAX_FRET, OPEN};
use guitar_fx_core::trainer::{self, Progress};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;

const STRING_NAMES: [&str; 6] = ["low E (6th string)", "A (5th string)", "D (4th string)", "G (3rd string)", "B (2nd string)", "high E (1st string)"];
const NOTE_NAMES: [&str; 12] = ["C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B"];

pub struct CalibUi {
    full: bool,
    cal: Calibration,
    targets: Vec<(u8, u8)>,
    idx: usize,
    active: bool,
    message: String,
    job: Option<Arc<Progress>>,
    steps: usize,
    net: Arc<TabNet>,
    fft: Fft,
}

impl Default for CalibUi {
    fn default() -> Self {
        let cal = std::fs::read(tabnet::calibration_path()).ok().and_then(|b| Calibration::from_bytes(&b).ok()).unwrap_or_default();
        let mut s = Self {
            full: false,
            cal,
            targets: Vec::new(),
            idx: 0,
            active: false,
            message: String::new(),
            job: None,
            steps: 1200,
            net: TabNet::shipped(),
            fft: Fft::new(),
        };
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

impl CalibUi {
    pub fn show(&mut self, ui: &mut egui::Ui, meters: Option<&Meters>) {
        ui.heading("Calibrate instrument");
        ui.label("The program reads which string and fret you play from a small neural network. It ships trained on a model of guitar strings; recording a few notes of your own guitar teaches it your instrument, and it gets much better at telling the same note apart on different strings.");
        ui.add_space(4.0);
        let busy = self.job.as_ref().is_some_and(|j| !j.done.load(Relaxed));

        // collect a note that arrived
        if self.active {
            match meters {
                None => {
                    self.active = false;
                    self.message = "Press Start so the program can hear the guitar.".into();
                }
                Some(m) => {
                    if let Some(clip) = m.take_clip() {
                        self.accept(clip);
                    }
                    if self.active && !m.capturing() {
                        m.set_capturing(true);
                    }
                    ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
                }
            }
        }

        ui.add_enabled_ui(!busy && !self.active, |ui| {
            ui.horizontal(|ui| {
                if ui.selectable_label(!self.full, "Quick (24 notes)").clicked() {
                    self.full = false;
                    self.targets = targets(false);
                }
                if ui.selectable_label(self.full, "Thorough (48 notes)").clicked() {
                    self.full = true;
                    self.targets = targets(true);
                }
            });
        });
        ui.label(format!("{} of your notes recorded ({} string-and-fret spots covered)", self.cal.clips.len(), self.cal.covered()));

        if self.active {
            let (s, f) = self.targets[self.idx.min(self.targets.len() - 1)];
            ui.add_space(4.0);
            ui.label(egui::RichText::new(format!("Pluck the {} at fret {}  ({})", STRING_NAMES[s as usize], f, note_name(s, f))).size(20.0).strong());
            ui.weak("One clean note, then let it ring. It moves on by itself when it has heard it.");
            ui.add(egui::ProgressBar::new(self.idx as f32 / self.targets.len() as f32).text(format!("{} / {}", self.idx, self.targets.len())));
            ui.horizontal(|ui| {
                if ui.button("Skip this note").clicked() {
                    self.idx += 1;
                    self.next(meters);
                }
                if ui.button("Stop").clicked() {
                    self.stop(meters);
                }
            });
        } else if !busy {
            ui.horizontal(|ui| {
                if ui.button(if self.cal.clips.is_empty() { "Start" } else { "Record more notes" }).clicked() {
                    self.idx = 0;
                    self.message.clear();
                    if meters.is_none() {
                        self.message = "Press Start (top left) first so the program can hear the guitar.".into();
                    } else {
                        self.active = true;
                        self.next(meters);
                    }
                }
                if ui.add_enabled(!self.cal.clips.is_empty(), egui::Button::new("Forget my recordings")).clicked() {
                    self.cal = Calibration::default();
                    let _ = std::fs::remove_file(tabnet::calibration_path());
                    self.message = "Recordings removed.".into();
                }
            });
        }

        ui.add_space(4.0);
        ui.add_enabled_ui(!busy && !self.active, |ui| {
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
        if !self.message.is_empty() {
            ui.label(&self.message);
        }
    }

    fn next(&mut self, meters: Option<&Meters>) {
        if self.idx >= self.targets.len() {
            self.stop(meters);
            self.message = format!("All {} notes recorded. Press “Train on my guitar”.", self.targets.len());
            return;
        }
        if let Some(m) = meters {
            m.set_capturing(true);
        }
    }

    fn stop(&mut self, meters: Option<&Meters>) {
        self.active = false;
        if let Some(m) = meters {
            m.set_capturing(false);
        }
    }

    /// A note was recorded: make sure it is the one that was asked for before keeping it.
    fn accept(&mut self, clip: Vec<f32>) {
        let (s, f) = self.targets[self.idx.min(self.targets.len() - 1)];
        let start = (0.06 * tabnet::RATE) as usize;
        if clip.len() < start + tabnet::WIN {
            return;
        }
        let rms = (clip.iter().map(|v| v * v).sum::<f32>() / clip.len() as f32).sqrt();
        if rms < 0.002 {
            self.message = "That was too quiet; pluck a little harder.".into();
            return;
        }
        let probs = self.net.note_probs(&self.fft.features(&clip[start..start + tabnet::WIN]));
        let want = OPEN[s as usize] as usize + f as usize;
        let p = probs.get(want - tabnet::NOTE_LO).copied().unwrap_or(0.0);
        debug_assert!(f as usize <= MAX_FRET);
        if p < 0.2 {
            self.message = format!("That did not sound like {}. Try the {} at fret {} again.", note_name(s, f), STRING_NAMES[s as usize], f);
            return;
        }
        self.message.clear();
        self.cal.add(s, f, clip);
        let _ = std::fs::create_dir_all(guitar_fx_core::paths::config_dir());
        let _ = std::fs::write(tabnet::calibration_path(), self.cal.to_bytes());
        self.idx += 1;
    }
}
