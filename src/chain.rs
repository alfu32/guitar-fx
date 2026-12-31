//! The running effect chain, and the control channel a UI uses to change it live.
//!
//! The audio thread owns the `Chain`. Anything else talks to it through a `Control`,
//! which queues `Cmd`s that the chain applies at the start of its next block, so edits
//! land within one audio buffer and never block the audio thread.

use crate::effects::{build, Effect};
use crate::params::{Spec, Value};
use crate::effects::PitchTracker;
use crate::tools::{LoopCmd, LoopState, Looper, Metronome};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use crate::band::{Band, BandCmd, BandEvents};
use crate::listen::{Analysis, ListenTap};
use std::sync::{mpsc, Arc, Mutex};

/// Levels and dropout counter shared with the UI.
/// How many per-effect level meters exist (chain positions beyond this are not metered).
pub const SLOT_METERS: usize = 128;

pub(crate) struct Heard {
    /// (sequence number, pitch class, seconds since the pick)
    pub note: Option<(u32, u8, f32)>,
    /// (sequence number, root pitch class, quality code, seconds since the pick) of a strummed chord
    pub chord: Option<(u32, u8, u8, f32)>,
}

pub struct Meters {
    in_peak: AtomicU32,
    out_peak: AtomicU32,
    xruns: AtomicU32,
    buffered: AtomicU32,
    trimmed: AtomicU32,
    slots: Vec<AtomicU32>,
    pub(crate) beat: AtomicU32,
    pub(crate) loop_state: AtomicU32,
    pub(crate) loop_len: AtomicU32,
    pub(crate) loop_pos: AtomicU32,
    pitch: AtomicU32,
    tuner_on: AtomicBool,
    tuner_mute: AtomicBool,
    listen_on: AtomicBool,
    listen_reset: AtomicU32,
    analysis: Mutex<Analysis>,
    heard_note: AtomicU32,
    heard_note_lag: AtomicU32,
    heard_chord: AtomicU32,
    heard_chord_lag: AtomicU32,
    capturing: AtomicBool,
    clip: Mutex<Option<Vec<f32>>>,
    tab_model: AtomicU32,
    band_pos: AtomicU32,
    band_rec: AtomicU32,
    band_events: Mutex<BandEvents>,
    band_levels: [AtomicU32; 6],
    band_wave: Vec<AtomicU32>,
}

impl Default for Meters {
    fn default() -> Self {
        Self {
            in_peak: AtomicU32::default(),
            out_peak: AtomicU32::default(),
            xruns: AtomicU32::default(),
            buffered: AtomicU32::default(),
            trimmed: AtomicU32::default(),
            beat: AtomicU32::default(),
            loop_state: AtomicU32::default(),
            loop_len: AtomicU32::default(),
            loop_pos: AtomicU32::default(),
            pitch: AtomicU32::default(),
            tuner_on: AtomicBool::default(),
            tuner_mute: AtomicBool::default(),
            listen_on: AtomicBool::default(),
            listen_reset: AtomicU32::default(),
            analysis: Mutex::default(),
            heard_note: AtomicU32::default(),
            heard_note_lag: AtomicU32::default(),
            heard_chord: AtomicU32::default(),
            heard_chord_lag: AtomicU32::default(),
            capturing: AtomicBool::default(),
            clip: Mutex::default(),
            tab_model: AtomicU32::default(),
            band_pos: AtomicU32::default(),
            band_rec: AtomicU32::default(),
            band_events: Mutex::default(),
            band_levels: Default::default(),
            band_wave: (0..crate::band::WAVE_BINS * 6).map(|_| AtomicU32::default()).collect(),
            slots: (0..SLOT_METERS).map(|_| AtomicU32::default()).collect(),
        }
    }
}

impl Meters {
    /// Peak level of the input (before input gain), with a short decay.
    pub fn in_peak(&self) -> f32 {
        f32::from_bits(self.in_peak.load(Relaxed))
    }

    /// Peak level of the output (after output gain), with a short decay.
    pub fn out_peak(&self) -> f32 {
        f32::from_bits(self.out_peak.load(Relaxed))
    }

    /// Peak level leaving the effect at chain position `i` (held with a short decay).
    pub fn slot_peak(&self, i: usize) -> f32 {
        self.slots.get(i).map_or(0.0, |c| f32::from_bits(c.load(Relaxed)))
    }

    /// Samples waiting between the input and output streams (part of the latency).
    pub fn buffered(&self) -> u32 {
        self.buffered.load(Relaxed)
    }

    /// Total samples dropped to keep that queue from growing (see `live.rs`).
    pub fn trimmed(&self) -> u32 {
        self.trimmed.load(Relaxed)
    }

    pub(crate) fn set_buffered(&self, n: u32) {
        self.buffered.store(n, Relaxed);
    }

    pub(crate) fn add_trimmed(&self, n: u32) {
        self.trimmed.fetch_add(n, Relaxed);
    }

    /// (click count, was it the accented first beat) of the metronome; changes on every click.
    pub fn beat(&self) -> (u32, bool) {
        let b = self.beat.load(Relaxed);
        (b >> 1, b & 1 == 1)
    }

    pub fn loop_state(&self) -> LoopState {
        LoopState::from_u32(self.loop_state.load(Relaxed))
    }

    /// (length, position) of the loop in seconds, given the sample rate.
    pub fn loop_seconds(&self, sr: f32) -> (f32, f32) {
        (self.loop_len.load(Relaxed) as f32 / sr, self.loop_pos.load(Relaxed) as f32 / sr)
    }

    /// Fundamental of the input in Hz while the tuner is on; 0 when there is no clear note.
    pub fn pitch(&self) -> f32 {
        f32::from_bits(self.pitch.load(Relaxed))
    }

    /// Switch the tuner on or off; with `mute` the output is silent while it is on.
    pub fn set_tuner(&self, on: bool, mute: bool) {
        self.tuner_on.store(on, Relaxed);
        self.tuner_mute.store(mute, Relaxed);
        if !on {
            self.pitch.store(0, Relaxed);
        }
    }

    /// Switch the Listener (tempo, key and chord analysis of the dry input) on or off.
    pub fn set_listening(&self, on: bool) {
        self.listen_on.store(on, Relaxed);
        if !on {
            self.publish_analysis(&Analysis::default());
        }
    }

    /// Make the Listener forget everything it has heard (key, tempo, chord).
    pub fn reset_listener(&self) {
        self.listen_reset.fetch_add(1, Relaxed);
        self.publish_analysis(&Analysis::default());
    }

    pub(crate) fn listener_resets(&self) -> u32 {
        self.listen_reset.load(Relaxed)
    }

    pub fn listening(&self) -> bool {
        self.listen_on.load(Relaxed)
    }

    /// The latest Listener snapshot.
    pub fn analysis(&self) -> Analysis {
        self.analysis.lock().map(|a| a.clone()).unwrap_or_default()
    }

    pub(crate) fn publish_analysis(&self, a: &Analysis) {
        if let Ok(mut g) = self.analysis.lock() {
            *g = a.clone();
        }
        // the latest single note as plain atomics, for the audio thread (the band) to read
        if let Some(n) = a.note {
            self.heard_note_lag.store(n.lag.to_bits(), Relaxed);
            self.heard_note.store(n.seq << 8 | n.pc as u32, Relaxed);
        } else {
            self.heard_note.store(0, Relaxed);
        }
        match a.tab.and_then(|t| t.chord.map(|c| (t.seq, c, t.lag))) {
            Some((seq, (pc, q), lag)) => {
                self.heard_chord_lag.store(lag.to_bits(), Relaxed);
                self.heard_chord.store((seq & 0xffff) << 16 | 1 << 15 | (pc as u32) << 8 | q as u32, Relaxed);
            }
            None => self.heard_chord.store(0, Relaxed),
        }
    }

    /// Ask the Listener to record the next single note (for calibration), or stop asking.
    pub fn set_capturing(&self, on: bool) {
        self.capturing.store(on, Relaxed);
        *self.clip.lock().unwrap() = None;
    }

    pub(crate) fn set_capturing_done(&self) {
        self.capturing.store(false, Relaxed);
    }

    pub fn capturing(&self) -> bool {
        self.capturing.load(Relaxed)
    }

    pub(crate) fn put_clip(&self, c: Vec<f32>) {
        *self.clip.lock().unwrap() = Some(c);
    }

    /// The note recorded for calibration, once it is complete.
    pub fn take_clip(&self) -> Option<Vec<f32>> {
        self.clip.lock().ok().and_then(|mut c| c.take())
    }

    /// The UI bumps this after saving a new detector; the Listener then reloads it.
    pub fn bump_tab_model(&self) {
        self.tab_model.fetch_add(1, Relaxed);
    }

    pub(crate) fn tab_model_version(&self) -> u32 {
        self.tab_model.load(Relaxed)
    }

    /// The latest single note the guitar played, readable from the audio thread without locking.
    pub(crate) fn heard(&self) -> Heard {
        let n = self.heard_note.load(Relaxed);
        let c = self.heard_chord.load(Relaxed);
        Heard {
            note: (n != 0).then(|| (n >> 8, (n & 0xff) as u8, f32::from_bits(self.heard_note_lag.load(Relaxed)))),
            chord: (c != 0).then(|| (c >> 16, ((c >> 8) & 0x7f) as u8, (c & 0xff) as u8, f32::from_bits(self.heard_chord_lag.load(Relaxed)))),
        }
    }

    /// Where the band is in its loop, in beats.
    pub fn band_pos(&self) -> f32 {
        f32::from_bits(self.band_pos.load(Relaxed))
    }

    /// Which part is being recorded: (0 none / 1 bass / 2 guitar, 0 waiting for the loop start / 1 recording).
    pub fn band_rec(&self) -> (u32, u32) {
        let v = self.band_rec.load(Relaxed);
        (v >> 8, v & 0xff)
    }

    pub(crate) fn set_band_pos(&self, pos: f32, rec: (u32, u32)) {
        self.band_pos.store(pos.to_bits(), Relaxed);
        self.band_rec.store(rec.0 << 8 | rec.1, Relaxed);
    }

    /// The root notes recorded for the bass and the guitar.
    pub fn band_events(&self) -> BandEvents {
        self.band_events.lock().map(|e| e.clone()).unwrap_or_default()
    }

    pub(crate) fn set_band_events(&self, e: &BandEvents) -> bool {
        match self.band_events.try_lock() {
            Ok(mut g) => {
                *g = e.clone();
                true
            }
            Err(_) => false,
        }
    }

    /// Recent peak of the drum, bass and guitar tracks.
    pub fn band_levels(&self) -> [f32; 6] {
        std::array::from_fn(|i| f32::from_bits(self.band_levels[i].load(Relaxed)))
    }

    pub(crate) fn set_band_levels(&self, l: [f32; 6]) {
        for (c, v) in self.band_levels.iter().zip(l) {
            c.store(v.to_bits(), Relaxed);
        }
    }

    /// What each track played over the loop, as peaks (`WAVE_BINS` per track, drums first).
    pub fn band_wave(&self) -> Vec<f32> {
        self.band_wave.iter().map(|c| f32::from_bits(c.load(Relaxed))).collect()
    }

    pub(crate) fn set_band_wave(&self, w: &[f32]) {
        for (c, v) in self.band_wave.iter().zip(w) {
            c.store(v.to_bits(), Relaxed);
        }
    }

    pub fn xruns(&self) -> u32 {
        self.xruns.load(Relaxed)
    }

    pub(crate) fn add_xrun(&self) {
        self.xruns.fetch_add(1, Relaxed);
    }
}

pub struct Slot {
    pub id: u64,
    pub fx: Box<dyn Effect>,
    pub bypass: bool,
}

impl Slot {
    pub fn new(id: u64, spec: &Spec, sr: f32) -> Self {
        Self { id, fx: build(spec, sr), bypass: false }
    }
}

pub enum Cmd {
    /// Change a `live` parameter.
    Set { id: u64, key: &'static str, value: Value },
    Bypass { id: u64, on: bool },
    /// Swap in a freshly built effect (for parameters that are not `live`).
    Replace { id: u64, fx: Box<dyn Effect> },
    Insert { index: usize, slot: Slot },
    Remove { id: u64 },
    Move { id: u64, to: usize },
    Gains { input_db: f32, output_db: f32 },
    Metronome { on: bool, bpm: f32, beats: u32, volume: f32 },
    Looper(LoopCmd),
    Band(BandCmd),
}

#[derive(Clone)]
pub struct Control {
    tx: mpsc::Sender<Cmd>,
    pub meters: Arc<Meters>,
    pub sample_rate: f32,
}

impl Control {
    pub fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd); // fails only once the stream has stopped
    }
}

pub struct Chain {
    slots: Vec<Slot>,
    in_gain: f32,
    out_gain: f32,
    rx: Option<mpsc::Receiver<Cmd>>,
    meters: Arc<Meters>,
    metronome: Option<Metronome>,
    looper: Option<Looper>,
    tuner: Option<PitchTracker>,
    listen: Option<ListenTap>,
    band: Option<Band>,
}

fn db(x: f32) -> f32 {
    10f32.powf(x / 20.0)
}

impl Chain {
    pub fn new(specs: &[Spec], sr: f32, input_db: f32, output_db: f32) -> Self {
        // Spare capacity so live inserts never reallocate on the audio thread.
        let mut slots = Vec::with_capacity(specs.len() + 64);
        slots.extend(specs.iter().enumerate().map(|(i, s)| Slot::new(i as u64, s, sr)));
        Self { slots, in_gain: db(input_db), out_gain: db(output_db), rx: None, meters: Arc::default(), metronome: None, looper: None, tuner: None, listen: None, band: None }
    }

    /// A chain plus the handle that edits it while it runs. Slot ids are the spec indices.
    pub fn controlled(specs: &[Spec], sr: f32, input_db: f32, output_db: f32) -> (Self, Control) {
        let mut chain = Self::new(specs, sr, input_db, output_db);
        let (tx, rx) = mpsc::channel();
        chain.rx = Some(rx);
        chain.metronome = Some(Metronome::new(sr));
        chain.looper = Some(Looper::new(sr, 60.0));
        chain.tuner = Some(PitchTracker::new(sr));
        chain.band = Some(Band::new(sr));
        chain.listen = Some(crate::listen::spawn(sr, chain.meters.clone()));
        let control = Control { tx, meters: chain.meters.clone(), sample_rate: sr };
        (chain, control)
    }

    pub fn meters(&self) -> Arc<Meters> {
        self.meters.clone()
    }

    fn apply(&mut self, cmd: Cmd) {
        let find = |slots: &[Slot], id| slots.iter().position(|s| s.id == id);
        match cmd {
            Cmd::Set { id, key, value } => {
                if let Some(i) = find(&self.slots, id) {
                    self.slots[i].fx.set(key, value);
                }
            }
            Cmd::Bypass { id, on } => {
                if let Some(i) = find(&self.slots, id) {
                    self.slots[i].bypass = on;
                }
            }
            Cmd::Replace { id, fx } => {
                if let Some(i) = find(&self.slots, id) {
                    self.slots[i].fx = fx;
                }
            }
            Cmd::Insert { index, slot } => {
                let at = index.min(self.slots.len());
                self.slots.insert(at, slot);
            }
            Cmd::Remove { id } => {
                if let Some(i) = find(&self.slots, id) {
                    self.slots.remove(i);
                }
            }
            Cmd::Move { id, to } => {
                if let Some(i) = find(&self.slots, id) {
                    let slot = self.slots.remove(i);
                    let at = to.min(self.slots.len());
                    self.slots.insert(at, slot);
                }
            }
            Cmd::Gains { input_db, output_db } => {
                self.in_gain = db(input_db);
                self.out_gain = db(output_db);
            }
            Cmd::Metronome { on, bpm, beats, volume } => {
                if let Some(m) = &mut self.metronome {
                    m.configure(on, bpm, beats, volume);
                }
            }
            Cmd::Band(c) => {
                if let Some(band) = &mut self.band {
                    band.command(c, &self.meters);
                }
            }
            Cmd::Looper(c) => {
                if let Some(l) = &mut self.looper {
                    l.command(c);
                }
            }
        }
    }

    pub fn process(&mut self, buf: &mut [f32]) {
        let mut pending = Vec::new();
        if let Some(rx) = &self.rx {
            while let Ok(cmd) = rx.try_recv() {
                pending.push(cmd);
            }
        }
        for cmd in pending {
            self.apply(cmd);
        }

        let decay = 0.9995f32.powi(buf.len() as i32);
        let peak = |buf: &[f32]| buf.iter().fold(0.0f32, |m, x| m.max(x.abs()));
        let hold = |cell: &AtomicU32, now: f32| {
            let held = f32::from_bits(cell.load(Relaxed)) * decay;
            cell.store(now.max(held).to_bits(), Relaxed);
        };

        hold(&self.meters.in_peak, peak(buf));
        if self.in_gain != 1.0 {
            buf.iter_mut().for_each(|x| *x *= self.in_gain);
        }
        if let (Some(t), true) = (&mut self.tuner, self.meters.tuner_on.load(Relaxed)) {
            if t.push(buf) {
                let f = t.detect().unwrap_or(0.0);
                self.meters.pitch.store(f.to_bits(), Relaxed);
            }
        }
        // the Listener hears the guitar while it is listening or while a calibration note is being
        // recorded; the tap comes before the effects, so they play no part in it
        if let (Some(t), true) = (&mut self.listen, self.meters.listen_on.load(Relaxed) || self.meters.capturing.load(Relaxed)) {
            t.push(buf);
        }
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if !slot.bypass {
                slot.fx.process(buf);
            }
            if let Some(cell) = self.meters.slots.get(i) {
                hold(cell, peak(buf));
            }
        }
        for cell in self.meters.slots.iter().skip(self.slots.len()) {
            cell.store(0, Relaxed);
        }
        if let Some(l) = &mut self.looper {
            l.process(buf, &self.meters);
        }
        if self.out_gain != 1.0 {
            buf.iter_mut().for_each(|x| *x *= self.out_gain);
        }
        if let Some(b) = &mut self.band {
            b.process(buf, &self.meters);
        }
        if self.meters.tuner_on.load(Relaxed) && self.meters.tuner_mute.load(Relaxed) {
            buf.fill(0.0);
        }
        if let Some(m) = &mut self.metronome {
            m.process(buf, &self.meters);
        }
        hold(&self.meters.out_peak, peak(buf));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: f32 = 48000.0;

    fn tone() -> Vec<f32> {
        (0..4800).map(|n| 0.3 * (std::f32::consts::TAU * 220.0 * n as f32 / SR).sin()).collect()
    }

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32).sqrt()
    }

    fn spec(name: &str, raw: &str) -> Spec {
        Spec::parse(name, raw).unwrap()
    }

    /// A decaying plucked note with a few overtones, after a short silence.
    fn pluck(secs: f32) -> Vec<f32> {
        (0..(SR * secs) as usize)
            .map(|n| {
                let t = n as f32 / SR - 0.2;
                if t < 0.0 {
                    return 0.0;
                }
                (1..=5).map(|k| (-1.5 * t).exp() * 0.25 / k as f32 * (std::f32::consts::TAU * 110.0 * k as f32 * t).sin()).sum()
            })
            .collect()
    }

    #[test]
    fn a_calibration_note_is_recorded_with_effects_on_and_the_listener_off() {
        let (mut chain, ctl) = Chain::controlled(&[spec("overdrive", "drive=0.8,level=1")], SR, 0.0, 0.0);
        let m = ctl.meters.clone();
        assert!(!m.listening(), "the Listener window is closed");
        m.set_capturing(true);
        let mut audio = pluck(2.2);
        let mut clip = None;
        for block in audio.chunks_mut(480) {
            chain.process(block);
            std::thread::sleep(std::time::Duration::from_millis(4)); // the worker thread keeps pace
            clip = clip.or_else(|| m.take_clip());
        }
        for _ in 0..200 {
            if clip.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            clip = m.take_clip();
        }
        let clip = clip.expect("the note should have been recorded");
        assert!(clip.len() >= crate::tabnet::WIN, "{} samples", clip.len());
        assert!(!m.capturing(), "the request is done once the note is in");
        // it is the dry guitar: the overdrive would have flattened it to about 1.0
        let peak = clip.iter().fold(0.0f32, |a, v| a.max(v.abs()));
        assert!(peak < 0.7, "peak {peak}");
    }

    #[test]
    fn the_next_calibration_note_is_recorded_too() {
        let (mut chain, ctl) = Chain::controlled(&[], SR, 0.0, 0.0);
        let m = ctl.meters.clone();
        let mut got = 0;
        m.set_capturing(true);
        for k in 0..3 {
            // each note is softer than the one before, like an open low E then a fretted A
            let mut audio = pluck(2.2);
            audio.iter_mut().for_each(|v| *v *= 0.35f32.powi(k));
            let mut clip = None;
            for block in audio.chunks_mut(480) {
                chain.process(block);
                std::thread::sleep(std::time::Duration::from_millis(4));
                clip = clip.or_else(|| m.take_clip());
            }
            for _ in 0..100 {
                if clip.is_some() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
                clip = m.take_clip();
            }
            if clip.is_some() {
                got += 1;
                // what the panel does: ask again the moment a note is in
                m.set_capturing(true);
            }
        }
        assert_eq!(got, 3, "only {got} of 3 notes were recorded");
    }

    #[test]
    fn live_set_changes_the_sound_immediately() {
        let (mut chain, ctl) = Chain::controlled(&[spec("overdrive", "drive=0.0,level=1")], SR, 0.0, 0.0);
        let mut quiet = tone();
        chain.process(&mut quiet);
        ctl.send(Cmd::Set { id: 0, key: "level", value: Value::Num(0.1) });
        let mut softer = tone();
        chain.process(&mut softer);
        assert!(rms(&softer) < rms(&quiet) * 0.3, "{} vs {}", rms(&softer), rms(&quiet));
    }

    #[test]
    fn insert_move_remove_bypass_and_gains() {
        let (mut chain, ctl) = Chain::controlled(&[], SR, 0.0, 0.0);
        let dry = rms(&tone());

        let mut x = tone();
        chain.process(&mut x);
        assert!((rms(&x) - dry).abs() < 1e-4, "empty chain is transparent");

        ctl.send(Cmd::Insert { index: 0, slot: Slot::new(10, &spec("overdrive", "drive=1"), SR) });
        ctl.send(Cmd::Insert { index: 1, slot: Slot::new(11, &spec("tremolo", "depth=1,rate=20"), SR) });
        let mut x = tone();
        chain.process(&mut x);
        assert!((rms(&x) - dry).abs() > 0.01, "effects are applied");

        ctl.send(Cmd::Bypass { id: 10, on: true });
        ctl.send(Cmd::Bypass { id: 11, on: true });
        let mut x = tone();
        chain.process(&mut x);
        assert!((rms(&x) - dry).abs() < 1e-4, "bypassed effects are transparent");

        ctl.send(Cmd::Bypass { id: 10, on: false });
        ctl.send(Cmd::Move { id: 10, to: 1 });
        ctl.send(Cmd::Remove { id: 11 });
        ctl.send(Cmd::Gains { input_db: 0.0, output_db: -6.0 });
        let mut x = tone();
        chain.process(&mut x);
        assert_eq!(chain.slots.len(), 1);
        assert_eq!(chain.slots[0].id, 10);
        assert!(rms(&x) > 0.0);

        ctl.send(Cmd::Replace { id: 10, fx: build(&spec("overdrive", "drive=0"), SR) });
        chain.process(&mut tone());
        assert!(ctl.meters.slot_peak(0) > 0.0 && ctl.meters.slot_peak(5) == 0.0);
        assert!(ctl.meters.out_peak() > 0.0 && ctl.meters.in_peak() > 0.0);
    }

    #[test]
    fn unknown_ids_are_ignored() {
        let (mut chain, ctl) = Chain::controlled(&[spec("chorus", "")], SR, 0.0, 0.0);
        ctl.send(Cmd::Set { id: 99, key: "depth", value: Value::Num(0.1) });
        ctl.send(Cmd::Remove { id: 99 });
        ctl.send(Cmd::Move { id: 99, to: 0 });
        chain.process(&mut tone());
        assert_eq!(chain.slots.len(), 1);
    }
}
