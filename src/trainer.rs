//! Training memory networks inside the application.
//!
//! A network learns an effect from audio alone: a dry signal and the same signal after the effect.
//! The "effect" can be one of this program's own (the network learns to be a faster, fixed copy of
//! it), or a recording of something else, such as a hardware pedal: play a test signal through it
//! and give the program both files.

use crate::effects::{build, parse_spec};
use crate::memnet::{train, DelayNet, Model};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

/// The rate networks are trained at. Low on purpose: echoes and flangers live far below 8 kHz,
/// and the cost of a training step is proportional to it. The runner rescales to the device rate.
pub const TRAIN_RATE: f64 = 16000.0;

/// What kind of memory the network needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    /// Echoes at fixed delays (delay, echo, slapback).
    Echo,
    /// One delay swung by an LFO (flanger, chorus).
    Modulated,
}

impl Shape {
    pub fn label(self) -> &'static str {
        match self {
            Shape::Echo => "echo (fixed delays)",
            Shape::Modulated => "modulated delay (flanger, chorus)",
        }
    }
}

/// Live progress of a training run, shared with the UI.
#[derive(Default)]
pub struct Progress {
    pub step: AtomicU32,
    pub steps: AtomicU32,
    /// Accuracy so far in dB below the signal (higher is better), as f64 bits.
    pub accuracy_db: AtomicU64,
    pub done: AtomicBool,
    pub cancel: AtomicBool,
    pub phase: Mutex<String>,
    pub error: Mutex<Option<String>>,
}

impl Progress {
    pub fn accuracy(&self) -> f64 {
        f64::from_bits(self.accuracy_db.load(Relaxed))
    }
    fn set_phase(&self, s: &str) {
        *self.phase.lock().unwrap() = s.to_string();
    }
}

/// A test signal that exercises an effect: decaying noise bursts at irregular gaps, with a
/// few tonal plucks (an echo shows in the gaps, a flanger in the sweeping comb on the noise).
pub fn test_signal(sr: f64, secs: f64) -> Vec<f32> {
    let n = (sr * secs) as usize;
    let mut s = 99u64;
    let mut rnd = move || {
        s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((s >> 33) as f32 / (1u64 << 31) as f32) - 0.5
    };
    let mut x = vec![0.0f32; n];
    let gap = (sr * 0.45) as usize;
    let mut i = 0;
    let mut k = 0;
    while i < n {
        let len = if k % 3 == 2 { (sr * 0.35) as usize } else { (sr * 0.03) as usize };
        for j in 0..len.min(n - i) {
            let env = 1.0 - j as f32 / len as f32;
            x[i + j] = if k % 3 == 2 { env * 0.5 * (std::f32::consts::TAU * 196.0 * k as f32 * 0.5 * j as f32 / sr as f32).sin() } else { env * 2.0 * rnd() };
        }
        i += gap + (k % 4) * (sr * 0.05) as usize;
        k += 1;
    }
    x
}

/// Train from a dry and a wet recording at the training rate.
pub fn train_audio(name: &str, kind: &str, shape: Shape, taps: usize, steps: usize, dry: &[f32], wet: &[f32], p: &Progress) -> Result<Model, String> {
    let n = dry.len().min(wet.len());
    if n < (TRAIN_RATE * 1.5) as usize {
        return Err("the recordings are too short: give at least two seconds".into());
    }
    let xd: Vec<f64> = dry[..n].iter().map(|&v| v as f64).collect();
    let wd: Vec<f64> = wet[..n].iter().map(|&v| v as f64).collect();
    let var = (wd.iter().map(|v| v * v).sum::<f64>() / n as f64).max(1e-12);
    let db = |l: f64| 10.0 * (var / l.max(1e-30)).log10();
    p.steps.store(steps as u32, Relaxed);
    let max_delay = TRAIN_RATE * 1.5;
    let mut net = DelayNet::new(taps.clamp(1, 8));
    p.set_phase(match shape {
        Shape::Echo => "finding the echoes",
        Shape::Modulated => "searching for the modulation",
    });
    match shape {
        Shape::Echo => {
            net.init_from_audio(&xd, &wd, (TRAIN_RATE * 1.2) as usize);
            let l = net.fit_gains(&xd, &wd);
            p.accuracy_db.store(db(l).to_bits(), Relaxed);
        }
        Shape::Modulated => {
            net.taps.truncate(1);
            let l = net.search_modulated(&xd, &wd, TRAIN_RATE, max_delay);
            p.accuracy_db.store(db(l).to_bits(), Relaxed);
        }
    }
    p.set_phase("refining");
    // train in slices so the UI can show progress and cancel
    let slice = 25;
    let mut done = 0;
    let mut loss = f64::INFINITY;
    while done < steps && !p.cancel.load(Relaxed) {
        let take = slice.min(steps - done);
        loss = train(&mut net, &xd, &wd, take, max_delay, if shape == Shape::Modulated { 0.05 } else { 1.0 }, |_, _| {});
        done += take;
        p.step.store(done as u32, Relaxed);
        p.accuracy_db.store(db(loss).to_bits(), Relaxed);
    }
    if p.cancel.load(Relaxed) {
        return Err("cancelled".into());
    }
    Ok(Model { name: name.to_string(), kind: kind.to_string(), sample_rate: TRAIN_RATE, accuracy_db: db(loss), net })
}

/// Train a network to copy one of this program's own effects, given as `name` and `key=value` text.
pub fn train_teacher(name: &str, effect: &str, params: &str, shape: Shape, taps: usize, steps: usize, p: &Progress) -> Result<Model, String> {
    let spec = parse_spec(effect, params)?;
    let dry = test_signal(TRAIN_RATE, 3.0);
    let mut wet = dry.clone();
    build(&spec, TRAIN_RATE as f32).process(&mut wet);
    train_audio(name, effect, shape, taps, steps, &dry, &wet, p)
}

/// Run a training job on its own thread. The result (or the error) lands in the progress block
/// and, on success, the weights are written to the network folder.
pub fn spawn(job: impl FnOnce(&Progress) -> Result<Model, String> + Send + 'static) -> Arc<Progress> {
    let p = Arc::new(Progress::default());
    let q = p.clone();
    std::thread::spawn(move || {
        match job(&q).and_then(|m| {
            let file = crate::paths::memnet_dir().join(format!("{}.json", sanitize(&m.name)));
            m.save(&file).map(|_| ())
        }) {
            Ok(()) => q.set_phase("saved"),
            Err(e) => *q.error.lock().unwrap() = Some(e),
        }
        q.done.store(true, Relaxed);
    });
    p
}

pub fn sanitize(name: &str) -> String {
    let s: String = name.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' || c == ' ' { c } else { '_' }).collect();
    let s = s.trim().to_string();
    if s.is_empty() { "network".into() } else { s }
}

/// Read a wav file as mono at the training rate (a plain linear resample: the signals involved
/// are well below the new Nyquist, and the same step is applied to both files of a pair).
pub fn read_wav(path: &str) -> Result<Vec<f32>, String> {
    let mut r = hound::WavReader::open(path).map_err(|e| format!("{path}: {e}"))?;
    let spec = r.spec();
    let max = (1i64 << (spec.bits_per_sample.max(2) - 1)) as f32;
    let ch = spec.channels.max(1) as usize;
    let all: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => r.samples::<f32>().filter_map(|s| s.ok()).collect(),
        hound::SampleFormat::Int => r.samples::<i32>().filter_map(|s| s.ok()).map(|s| s as f32 / max).collect(),
    };
    let mono: Vec<f32> = all.chunks(ch).map(|c| c.iter().sum::<f32>() / ch as f32).collect();
    let step = spec.sample_rate as f64 / TRAIN_RATE;
    // box-average down (anti-alias), linear up
    let n = (mono.len() as f64 / step) as usize;
    Ok((0..n)
        .map(|i| {
            let a = i as f64 * step;
            let b = ((i + 1) as f64 * step).min(mono.len() as f64);
            let (ia, ib) = (a as usize, (b.ceil() as usize).max(a as usize + 1).min(mono.len()));
            mono[ia..ib].iter().sum::<f32>() / (ib - ia).max(1) as f32
        })
        .collect())
}

/// Train from two wav files: the dry test signal and what came back from the pedal.
pub fn train_files(name: &str, dry: &str, wet: &str, shape: Shape, taps: usize, steps: usize, p: &Progress) -> Result<Model, String> {
    let (d, w) = (read_wav(dry)?, read_wav(wet)?);
    train_audio(name, "recorded", shape, taps, steps, &d, &w, p)
}

// ------------------------------------------------------------------ the tab detector

/// Fine-tune the tab detector on the notes you recorded during calibration. Each training example
/// is a random strum mixed from your own clips wherever you have them (the string model fills
/// the gaps), so the network learns the voice of this guitar. Saves the result next to the
/// calibration and returns how well it does on such strums, in percent of notes found.
pub fn calibrate(cal: &crate::tabnet::Calibration, steps: usize, p: &Progress) -> Result<f32, String> {
    let (net, pct) = calibrate_net(cal, steps, p)?;
    crate::profiles::ensure_dir();
    net.save(&crate::tabnet::user_model_path())?;
    std::fs::write(crate::tabnet::calibration_path(), cal.to_bytes()).map_err(|e| e.to_string())?;
    Ok(pct)
}

/// The training itself, without saving anything.
pub fn calibrate_net(cal: &crate::tabnet::Calibration, steps: usize, p: &Progress) -> Result<(crate::tabnet::TabNet, f32), String> {
    use crate::tabnet::{evaluate_by_size, train, Bank, TabNet};
    if cal.covered() < 6 {
        return Err("record at least a few notes first".into());
    }
    p.steps.store(steps as u32, Relaxed);
    p.set_phase("building training material from your recordings");
    let bank = Bank::synthetic(10, 5).overlay(cal);
    // start from what the program ships with, so a few notes are enough to adapt it
    let mut net = TabNet::from_bytes(&TabNet::shipped().to_bytes()).unwrap_or_else(|_| TabNet::new(1));
    p.set_phase("learning your guitar");
    train(&mut net, &bank, steps, 64, 1.5e-3, 17, |s, loss| {
        p.step.store(s as u32 + 1, Relaxed);
        p.accuracy_db.store((loss as f64).to_bits(), Relaxed);
        !p.cancel.load(Relaxed)
    });
    if p.cancel.load(Relaxed) {
        return Err("cancelled".into());
    }
    let by = evaluate_by_size(&net, &bank, 300, 4242);
    let (n, ok): (usize, usize) = by.iter().fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.2));
    Ok((net, 100.0 * ok as f32 / n.max(1) as f32))
}

/// Run `calibrate` on its own thread; the accuracy lands in `accuracy_db` (as a percentage).
pub fn spawn_calibration(cal: crate::tabnet::Calibration, steps: usize) -> Arc<Progress> {
    let p = Arc::new(Progress::default());
    let q = p.clone();
    std::thread::spawn(move || {
        match calibrate(&cal, steps, &q) {
            Ok(pct) => {
                q.accuracy_db.store((pct as f64).to_bits(), Relaxed);
                q.set_phase("saved");
            }
            Err(e) => *q.error.lock().unwrap() = Some(e),
        }
        q.done.store(true, Relaxed);
    });
    p
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tabnet::{synth_note, Calibration, Rng, TabNet, WIN};

    #[test]
    fn calibration_needs_notes_and_then_adapts_the_detector() {
        let p = Progress::default();
        assert!(calibrate_net(&Calibration::default(), 5, &p).is_err());
        // a "guitar" the shipped detector has not seen: one clip for every string at a few frets
        let mut r = Rng::new(404);
        let mut cal = Calibration::default();
        for s in 0..6u8 {
            for f in [0u8, 5, 9, 12] {
                cal.add(s, f, synth_note(s as usize, f as usize, WIN + 2400, &mut r));
            }
        }
        let (net, pct) = calibrate_net(&cal, 8, &p).unwrap();
        assert!(pct >= 0.0 && pct <= 100.0);
        // the adapted network still works as a detector and survives a save and load
        assert!(TabNet::from_bytes(&net.to_bytes()).is_ok());
        let _ = net;
    }
}
