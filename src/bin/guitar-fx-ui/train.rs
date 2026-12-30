//! Setup → Train effects: teach the program an echo or a flanger, from one of its own effects or
//! from recordings of something else (a hardware pedal). Runs the training on its own thread.

use eframe::egui;
use guitar_fx_core::memnet::Model;
use guitar_fx_core::trainer::{self, Progress, Shape};
use guitar_fx_core::{params, paths};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq)]
enum Source {
    Builtin,
    Recordings,
}

const TEACHERS: &[&str] = &["echo", "delay", "flanger", "chorus"];

pub struct TrainUi {
    source: Source,
    teacher: usize,
    settings: String,
    dry: String,
    wet: String,
    shape: Shape,
    name: String,
    taps: usize,
    steps: usize,
    job: Option<Arc<Progress>>,
    message: String,
}

impl Default for TrainUi {
    fn default() -> Self {
        Self {
            source: Source::Builtin,
            teacher: 0,
            settings: String::new(),
            dry: String::new(),
            wet: String::new(),
            shape: Shape::Echo,
            name: "my echo".into(),
            taps: 1,
            steps: 400,
            job: None,
            message: String::new(),
        }
    }
}

impl TrainUi {
    pub fn show(&mut self, ui: &mut egui::Ui) {
        ui.heading("Train effects");
        ui.label("A neural network with memory learns an echo or a flanger from audio alone, then runs in the chain as a Learned Effect.");
        ui.add_space(4.0);
        let busy = self.job.as_ref().is_some_and(|j| !j.done.load(Relaxed));
        ui.add_enabled_ui(!busy, |ui| {
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.source, Source::Builtin, "Copy a built-in effect");
                ui.selectable_value(&mut self.source, Source::Recordings, "Learn from recordings");
            });
            match self.source {
                Source::Builtin => {
                    egui::ComboBox::from_label("effect").selected_text(TEACHERS[self.teacher]).show_ui(ui, |ui| {
                        for (i, t) in TEACHERS.iter().enumerate() {
                            ui.selectable_value(&mut self.teacher, i, *t);
                        }
                    });
                    let keys = params::effect_def(TEACHERS[self.teacher]).map(|d| d.params.iter().map(|p| p.key).collect::<Vec<_>>().join(", ")).unwrap_or_default();
                    ui.horizontal(|ui| {
                        ui.label("settings");
                        ui.add(egui::TextEdit::singleline(&mut self.settings).hint_text("e.g. time=300, feedback=0.5").desired_width(260.0));
                    });
                    ui.weak(format!("keys: {keys}; empty means the defaults"));
                    self.shape = if matches!(TEACHERS[self.teacher], "flanger" | "chorus") { Shape::Modulated } else { Shape::Echo };
                }
                Source::Recordings => {
                    ui.weak("Play the test signal through your pedal or rig, record what comes out, and give both files.");
                    if ui.button("Write the test signal (wav)").clicked() {
                        self.message = match write_test_signal() {
                            Ok(p) => format!("Wrote {p}. Play it through the effect and record the result as a wav file."),
                            Err(e) => e,
                        };
                    }
                    ui.horizontal(|ui| {
                        ui.label("dry wav");
                        ui.add(egui::TextEdit::singleline(&mut self.dry).hint_text("the test signal").desired_width(300.0));
                    });
                    ui.horizontal(|ui| {
                        ui.label("wet wav");
                        ui.add(egui::TextEdit::singleline(&mut self.wet).hint_text("what came back").desired_width(300.0));
                    });
                    egui::ComboBox::from_label("kind").selected_text(self.shape.label()).show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.shape, Shape::Echo, Shape::Echo.label());
                        ui.selectable_value(&mut self.shape, Shape::Modulated, Shape::Modulated.label());
                    });
                }
            }
            ui.horizontal(|ui| {
                ui.label("name");
                ui.add(egui::TextEdit::singleline(&mut self.name).desired_width(200.0));
            });
            if self.shape == Shape::Echo {
                ui.add(egui::Slider::new(&mut self.taps, 1..=8).text("echo taps"));
            }
            ui.add(egui::Slider::new(&mut self.steps, 100..=1500).text("training steps"));
        });

        if !busy {
            if ui.button("Train").clicked() {
                self.start();
            }
        } else if let Some(j) = &self.job {
            let steps = j.steps.load(Relaxed).max(1);
            ui.add(egui::ProgressBar::new((j.step.load(Relaxed) as f32 / steps as f32).clamp(0.0, 1.0)).text(format!("{}: {:.1} dB", j.phase.lock().unwrap(), j.accuracy())));
            if ui.button("Cancel").clicked() {
                j.cancel.store(true, Relaxed);
            }
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
        }
        if let Some(j) = &self.job {
            if j.done.load(Relaxed) {
                self.message = match j.error.lock().unwrap().clone() {
                    Some(e) => format!("Training stopped: {e}"),
                    None => format!("Saved “{}”: {:.1} dB below the signal. Pick it in a Learned Effect.", self.name, j.accuracy()),
                };
                self.job = None;
            }
        }
        if !self.message.is_empty() {
            ui.label(&self.message);
        }

        ui.separator();
        ui.strong("Trained networks");
        let files = paths::memnet_files();
        if files.is_empty() {
            ui.weak("None yet.");
        }
        let mut delete = None;
        for f in &files {
            ui.horizontal(|ui| {
                let info = Model::load(&paths::memnet_dir().join(f)).map(|m| format!("{} · {} tap(s) · {:.0} dB", m.kind, m.net.taps.len(), m.accuracy_db)).unwrap_or_else(|e| e);
                ui.label(f.trim_end_matches(".json"));
                ui.weak(info);
                if ui.small_button("Delete").clicked() {
                    delete = Some(f.clone());
                }
            });
        }
        if let Some(f) = delete {
            let _ = std::fs::remove_file(paths::memnet_dir().join(f));
        }
    }

    fn start(&mut self) {
        let (name, taps, steps, shape) = (self.name.trim().to_string(), self.taps, self.steps, self.shape);
        if name.is_empty() {
            self.message = "Give the network a name.".into();
            return;
        }
        self.message.clear();
        self.job = Some(match self.source {
            Source::Builtin => {
                let (effect, settings) = (TEACHERS[self.teacher].to_string(), self.settings.clone());
                trainer::spawn(move |p| trainer::train_teacher(&name, &effect, &settings, shape, taps, steps, p))
            }
            Source::Recordings => {
                let (dry, wet) = (self.dry.trim().to_string(), self.wet.trim().to_string());
                trainer::spawn(move |p| trainer::train_files(&name, &dry, &wet, shape, taps, steps, p))
            }
        });
    }
}

fn write_test_signal() -> Result<String, String> {
    let path = paths::config_dir().join("test-signal.wav");
    std::fs::create_dir_all(paths::config_dir()).map_err(|e| e.to_string())?;
    let spec = hound::WavSpec { channels: 1, sample_rate: 48000, bits_per_sample: 32, sample_format: hound::SampleFormat::Float };
    let mut w = hound::WavWriter::create(&path, spec).map_err(|e| e.to_string())?;
    for v in trainer::test_signal(48000.0, 6.0) {
        w.write_sample(v).map_err(|e| e.to_string())?;
    }
    w.finalize().map_err(|e| e.to_string())?;
    Ok(path.display().to_string())
}
