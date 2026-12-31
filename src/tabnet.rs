//! The tab detector: a small neural network, trained from scratch, that listens to one pluck or
//! strum and says which fret is held on each of the six strings (or that the string is silent).
//!
//! Pitch alone cannot do it. The same note lives on several strings, and a chord is several notes
//! at once, so the network reads the whole log-frequency spectrum of the attack (the pitches, and
//! how the overtones sit: wound strings, plain strings and thick strings sound different) and
//! answers with six heads, one per string, each choosing among "off" and frets 0 to 20.
//!
//! Training data comes from two places. A physical model of plucked strings makes unlimited
//! labelled examples with no instrument at all. Calibration then fine-tunes on your own guitar:
//! you pluck each string at a few frets, and those real recordings are mixed into new chords
//! (sound adds linearly, so a chord is the sum of its notes) to make a training set in the voice
//! of your instrument.

use std::f32::consts::{PI, TAU};

/// Sample rate the detector works at (the Listener's decimated rate).
pub const RATE: f32 = 12000.0;
/// Length of the analysed window, in samples at `RATE`.
pub const WIN: usize = 4096;
/// Frets 0..=MAX_FRET are classes 1..; class 0 is "string not sounding".
pub const MAX_FRET: usize = 20;
pub const CLASSES: usize = MAX_FRET + 2;
pub const STRINGS: usize = 6;
/// MIDI note of each open string, low E to high E.
pub const OPEN: [u8; STRINGS] = [40, 45, 50, 55, 59, 64];

const LOW_MIDI: f32 = 38.0; // D2
const HIGH_MIDI: f32 = 90.0; // F#6
const PER_SEMI: usize = 4;
const NLOG: usize = ((HIGH_MIDI - LOW_MIDI) as usize) * PER_SEMI;
/// Candidate fundamentals scored by harmonic salience: D2 up to the top of the high string's range.
const NSAL: usize = 52;
const NLS: usize = NLOG + NSAL;
/// Every (string, fret) is a candidate. Each one is described by the spectrum around its own pitch.
pub const NCAND: usize = STRINGS * (MAX_FRET + 1);
/// Per candidate: 8 overtones at the pitch and a semitone either side (24), the harmonic salience
/// around the pitch, the string (6) and the fret (1).
pub const CAND_DIM: usize = 24 + SAL_OFFSETS.len() + STRINGS + 1;
/// Where else the salience is read for a note: the pitches that share or mask its overtones.
const SAL_OFFSETS: [i32; 19] = [-24, -19, -12, -7, -5, -4, -3, -2, -1, 0, 1, 2, 3, 4, 5, 7, 12, 19, 24];
pub const NFEAT: usize = NCAND * CAND_DIM;

// ------------------------------------------------------------------------------------ features

/// Log-frequency features from the magnitude spectrum of a `WIN`-sample window: four bins to the
/// semitone from D2 up, compressed so that overtones count as much as the fundamental.
fn log_spectrum(mag: &[f32], out: &mut [f32]) {
    let bin_hz = RATE / WIN as f32;
    let mut top = 1e-9f32;
    for (i, o) in out.iter_mut().enumerate().take(NLOG) {
        let midi = LOW_MIDI + (i as f32 + 0.5) / PER_SEMI as f32;
        let hz = 440.0 * 2f32.powf((midi - 69.0) / 12.0);
        let k = hz / bin_hz;
        let (a, b) = (k.floor() as usize, k.floor() as usize + 1);
        let f = k - k.floor();
        let m = if b < mag.len() { mag[a] * (1.0 - f) + mag[b] * f } else { 0.0 };
        *o = m;
        top = top.max(m);
    }
    for o in out.iter_mut().take(NLOG) {
        *o = (1.0 + 30.0 * *o / top).ln() / 31.0f32.ln();
    }
    // harmonic salience: a note is likely if its overtones (x2 .. x6) are there too. Each
    // candidate sums the strongest nearby bin at its overtone positions.
    const HARM: [(f32, f32); 6] = [(0.0, 1.0), (12.0, 0.9), (19.02, 0.8), (24.0, 0.7), (27.86, 0.5), (31.02, 0.4)];
    for m in 0..NSAL {
        let mut sum = 0.0;
        let mut wsum = 0.0;
        for (off, w) in HARM {
            let at = (m as f32 + off) * PER_SEMI as f32 - 0.5; // bin i is centred on LOW + (i + 0.5) / 4
            let lo = (at.round() as isize - 1).max(0) as usize;
            let hi = ((at.round() as usize) + 1).min(NLOG - 1);
            if lo >= NLOG {
                continue;
            }
            let v = out[lo..=hi].iter().cloned().fold(0.0f32, f32::max);
            sum += w * v;
            wsum += w;
        }
        out[NLOG + m] = if wsum > 0.0 { sum / wsum } else { 0.0 };
    }
}

/// The input of the network: one short description for each of the 126 candidates.
pub fn features(mag: &[f32], out: &mut [f32]) {
    let mut ls = vec![0.0f32; NLS];
    log_spectrum(mag, &mut ls);
    let (log, sal) = ls.split_at(NLOG);
    let at = |midi: f32| -> f32 {
        let i = (midi - LOW_MIDI) * PER_SEMI as f32 - 0.5;
        if i < 1.0 || i >= (NLOG - 2) as f32 {
            return 0.0;
        }
        let c = i.round() as usize;
        log[c - 1].max(log[c]).max(log[c + 1])
    };
    let sal_at = |midi: i32| -> f32 {
        let i = midi - LOW_MIDI as i32;
        if i < 0 || i as usize >= NSAL { 0.0 } else { sal[i as usize] }
    };
    for s in 0..STRINGS {
        for f in 0..=MAX_FRET {
            let m = (OPEN[s] as usize + f) as i32;
            let o = &mut out[(s * (MAX_FRET + 1) + f) * CAND_DIM..][..CAND_DIM];
            let mut k = 0;
            for d in [-1.0f32, 0.0, 1.0] {
                for h in 1..=8 {
                    o[k] = at(m as f32 + d + 12.0 * (h as f32).log2());
                    k += 1;
                }
            }
            for d in SAL_OFFSETS {
                o[k] = sal_at(m + d);
                k += 1;
            }
            for t in 0..STRINGS {
                o[k] = (t == s) as u8 as f32;
                k += 1;
            }
            o[k] = f as f32 / MAX_FRET as f32;
        }
    }
}

/// A plain radix-2 FFT, for the detector's own use (training runs in its own thread).
pub struct Fft {
    cos: Vec<f32>,
    sin: Vec<f32>,
    rev: Vec<u32>,
    hann: Vec<f32>,
}

impl Fft {
    pub fn new() -> Self {
        let n = WIN;
        let bits = n.trailing_zeros();
        Self {
            cos: (0..n / 2).map(|k| (TAU * k as f32 / n as f32).cos()).collect(),
            sin: (0..n / 2).map(|k| (TAU * k as f32 / n as f32).sin()).collect(),
            rev: (0..n as u32).map(|i| i.reverse_bits() >> (32 - bits)).collect(),
            hann: (0..n).map(|i| 0.5 - 0.5 * (TAU * i as f32 / n as f32).cos()).collect(),
        }
    }

    /// Magnitude spectrum (WIN/2 bins) of the first `WIN` samples of `x`.
    pub fn magnitude(&self, x: &[f32]) -> Vec<f32> {
        let n = WIN;
        let mut re = vec![0.0f32; n];
        let mut im = vec![0.0f32; n];
        for i in 0..n {
            re[self.rev[i] as usize] = x.get(i).copied().unwrap_or(0.0) * self.hann[i];
        }
        let mut len = 2;
        while len <= n {
            let half = len / 2;
            let step = n / len;
            for start in (0..n).step_by(len) {
                for k in 0..half {
                    let (wr, wi) = (self.cos[k * step], -self.sin[k * step]);
                    let (a, b) = (start + k, start + k + half);
                    let tr = re[b] * wr - im[b] * wi;
                    let ti = re[b] * wi + im[b] * wr;
                    re[b] = re[a] - tr;
                    im[b] = im[a] - ti;
                    re[a] += tr;
                    im[a] += ti;
                }
            }
            len <<= 1;
        }
        (0..n / 2).map(|k| (re[k] * re[k] + im[k] * im[k]).sqrt()).collect()
    }

    pub fn features(&self, x: &[f32]) -> Vec<f32> {
        let mut f = vec![0.0; NFEAT];
        features(&self.magnitude(x), &mut f);
        f
    }
}

impl Default for Fft {
    fn default() -> Self {
        Self::new()
    }
}

// ------------------------------------------------------------------------------------ tabs

/// What the network heard: the fret on each string, low E first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Tab {
    pub frets: [Option<u8>; STRINGS],
}

impl Tab {
    pub fn notes(&self) -> Vec<u8> {
        (0..STRINGS).filter_map(|s| self.frets[s].map(|f| OPEN[s] + f)).collect()
    }
    pub fn count(&self) -> usize {
        self.frets.iter().flatten().count()
    }
}

/// The chord a set of MIDI notes spells: root pitch class and a quality code
/// (0 major, 1 minor, 2 dominant 7th, 3 minor 7th, 4 power chord), the way the band names them.
pub fn chord_of(notes: &[u8]) -> Option<(u8, u8)> {
    if notes.len() < 2 {
        return None;
    }
    const SHAPES: [(&[u8], u8); 5] = [(&[0, 4, 7], 0), (&[0, 3, 7], 1), (&[0, 4, 7, 10], 2), (&[0, 3, 7, 10], 3), (&[0, 7], 4)];
    let bass = *notes.iter().min()? % 12;
    let mut have = [false; 12];
    for n in notes {
        have[(*n % 12) as usize] = true;
    }
    let mut best: Option<(f32, u8, u8)> = None;
    for root in 0..12u8 {
        for (shape, q) in SHAPES {
            let pcs: Vec<u8> = shape.iter().map(|i| (root + i) % 12).collect();
            let hit = pcs.iter().filter(|p| have[**p as usize]).count();
            let extra = (0..12).filter(|p| have[*p] && !pcs.contains(&(*p as u8))).count();
            if hit < pcs.len() || (shape.len() < 3 && notes.len() > 2 && hit == shape.len() && extra > 0) {
                continue;
            }
            let score = shape.len() as f32 - 1.5 * extra as f32 + if root == bass { 0.6 } else { 0.0 } + if q == 4 { -0.3 } else { 0.0 };
            if best.is_none_or(|b| score > b.0) {
                best = Some((score, root, q));
            }
        }
    }
    best.map(|b| (b.1, b.2))
}

// ------------------------------------------------------------------------------------ rng

#[derive(Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(0x9E3779B97F4A7C15) | 1)
    }
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn f(&mut self) -> f32 {
        (self.next() >> 40) as f32 / (1u64 << 24) as f32
    }
    pub fn range(&mut self, a: f32, b: f32) -> f32 {
        a + (b - a) * self.f()
    }
    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
    pub fn normal(&mut self) -> f32 {
        let (a, b) = (self.f().max(1e-7), self.f());
        (-2.0 * a.ln()).sqrt() * (TAU * b).cos()
    }
}

// ------------------------------------------------------------------------------------ synthetic notes

/// A plucked string by additive synthesis: stiff-string partials (slightly sharp, more so on thick
/// strings and high up the series), a comb from where the string was plucked, and overtones that
/// die faster than the fundamental. The numbers are jittered on every call so the network meets a
/// different "guitar" each time and cannot lean on one exact timbre.
pub fn synth_note(string: usize, fret: usize, len: usize, r: &mut Rng) -> Vec<f32> {
    let midi = (OPEN[string] as usize + fret) as f32;
    let f0 = 440.0 * 2f32.powf((midi - 69.0) / 12.0) * 2f32.powf(r.normal() * 0.004 / 12.0);
    // thick wound strings: little inharmonicity per partial but a darker, shorter sound
    let wound = string < 4 || (string == 3 && r.f() < 0.5);
    let b = if wound { r.range(0.00004, 0.00016) } else { r.range(0.0001, 0.0005) } * (1.0 + 0.04 * fret as f32);
    let pos = r.range(0.08, 0.3); // pluck position along the string
    let tilt = if wound { r.range(0.9, 1.5) } else { r.range(0.6, 1.1) };
    let decay = r.range(2.0, 6.0) / (1.0 + 0.04 * fret as f32);
    let mut out = vec![0.0f32; len];
    let mut k = 1;
    while k < 40 {
        let kf = k as f32;
        let f = f0 * kf * (1.0 + b * kf * kf).sqrt();
        if f > RATE * 0.45 {
            break;
        }
        let comb = (PI * kf * pos).sin().abs().max(0.05);
        let amp = comb / kf.powf(tilt);
        let phase = r.range(0.0, TAU);
        let d = decay * (1.0 + 0.35 * kf);
        // an oscillator by rotation and an envelope by repeated multiplication: no sin or exp per sample
        let (cw, sw) = ((TAU * f / RATE).cos(), (TAU * f / RATE).sin());
        let (mut c, mut sn) = (phase.cos(), phase.sin());
        let fall = (-d / RATE).exp();
        let mut env = amp;
        for o in out.iter_mut() {
            *o += env * sn;
            let nc = c * cw - sn * sw;
            sn = sn * cw + c * sw;
            c = nc;
            env *= fall;
        }
        k += 1;
    }
    // the pick: a few milliseconds of noise at the start
    for (i, o) in out.iter_mut().enumerate().take((0.006 * RATE) as usize) {
        *o += r.normal() * 0.04 * (1.0 - i as f32 / (0.006 * RATE));
    }
    let peak = out.iter().fold(1e-9f32, |m, v| m.max(v.abs()));
    out.iter_mut().for_each(|v| *v /= peak);
    out
}

/// Note recordings by (string, fret), several variants each. Built once, then examples are
/// mixed from it: a model of plucked strings, with your own recordings laid over it where you
/// have calibrated.
pub struct Bank {
    clips: Vec<Vec<Vec<f32>>>,
}

impl Bank {
    /// `variants` clips per string and fret from the physical model.
    pub fn synthetic(variants: usize, seed: u64) -> Bank {
        let mut r = Rng::new(seed);
        let len = WIN + (0.2 * RATE) as usize;
        Bank {
            clips: (0..STRINGS * (MAX_FRET + 1))
                .map(|i| (0..variants).map(|_| synth_note(i / (MAX_FRET + 1), i % (MAX_FRET + 1), len, &mut r)).collect())
                .collect(),
        }
    }

    /// Your recordings replace the model wherever you made them.
    pub fn overlay(mut self, cal: &Calibration) -> Bank {
        let len = WIN + (0.2 * RATE) as usize;
        let mut replaced = vec![false; self.clips.len()];
        for (s, f, clip) in &cal.clips {
            let i = *s as usize * (MAX_FRET + 1) + *f as usize;
            if i >= self.clips.len() {
                continue;
            }
            if !replaced[i] {
                self.clips[i].clear();
                replaced[i] = true;
            }
            let mut c = clip.clone();
            c.resize(len, 0.0);
            let peak = c.iter().fold(1e-9f32, |m, v| m.max(v.abs()));
            c.iter_mut().for_each(|v| *v /= peak);
            self.clips[i].push(c);
        }
        self
    }

    fn pick(&self, string: usize, fret: usize, r: &mut Rng) -> &[f32] {
        let v = &self.clips[string * (MAX_FRET + 1) + fret];
        &v[r.below(v.len())]
    }
}

/// Real recordings of single notes, at `RATE`, taken during calibration.
#[derive(Default, Clone)]
pub struct Calibration {
    pub clips: Vec<(u8, u8, Vec<f32>)>,
}

impl Calibration {
    pub fn add(&mut self, string: u8, fret: u8, clip: Vec<f32>) {
        self.clips.push((string, fret, clip));
    }

    /// The recording of this spot, replacing any earlier one (re-recording a note).
    pub fn set(&mut self, string: u8, fret: u8, clip: Vec<f32>) {
        self.remove(string, fret);
        self.add(string, fret, clip);
    }

    pub fn remove(&mut self, string: u8, fret: u8) {
        self.clips.retain(|c| (c.0, c.1) != (string, fret));
    }

    pub fn get(&self, string: u8, fret: u8) -> Option<&Vec<f32>> {
        self.clips.iter().find(|c| (c.0, c.1) == (string, fret)).map(|c| &c.2)
    }

    /// Which (string, fret) pairs have a recording.
    pub fn covered(&self) -> usize {
        let mut seen: Vec<(u8, u8)> = self.clips.iter().map(|c| (c.0, c.1)).collect();
        seen.sort();
        seen.dedup();
        seen.len()
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut v = b"GFXC1".to_vec();
        v.extend((self.clips.len() as u32).to_le_bytes());
        for (s, f, c) in &self.clips {
            v.push(*s);
            v.push(*f);
            v.extend((c.len() as u32).to_le_bytes());
            for x in c {
                v.extend(x.to_le_bytes());
            }
        }
        v
    }

    pub fn from_bytes(b: &[u8]) -> Result<Calibration, String> {
        let bad = || "unreadable calibration file".to_string();
        if b.len() < 9 || &b[..5] != b"GFXC1" {
            return Err(bad());
        }
        let n = u32::from_le_bytes(b[5..9].try_into().unwrap()) as usize;
        let mut at = 9;
        let mut clips = Vec::new();
        for _ in 0..n {
            if at + 6 > b.len() {
                return Err(bad());
            }
            let (s, f) = (b[at], b[at + 1]);
            let len = u32::from_le_bytes(b[at + 2..at + 6].try_into().unwrap()) as usize;
            at += 6;
            if at + 4 * len > b.len() {
                return Err(bad());
            }
            clips.push((s, f, (0..len).map(|i| f32::from_le_bytes(b[at + 4 * i..at + 4 * i + 4].try_into().unwrap())).collect()));
            at += 4 * len;
        }
        Ok(Calibration { clips })
    }
}

// ------------------------------------------------------------------------------------ examples

/// One training example: the features of the attack window and the six class labels.
pub struct Example {
    pub x: Vec<f32>,
    pub y: [u8; STRINGS],
}

/// A random strum or pluck: one to six strings, frets within a hand's span.
fn random_tab(r: &mut Rng) -> Tab {
    let k = match r.below(20) {
        0..=6 => 1,
        7..=9 => 2,
        10..=12 => 3,
        13..=15 => 4,
        16..=17 => 5,
        _ => 6,
    };
    let first = r.below(STRINGS + 1 - k);
    let base = r.below(13);
    let mut tab = Tab::default();
    for s in first..first + k {
        let f = if r.f() < 0.25 { 0 } else { base + r.below(5) };
        tab.frets[s] = Some(f.min(MAX_FRET) as u8);
    }
    // sometimes skip a string inside the shape (muted or not played)
    if k >= 4 && r.f() < 0.2 {
        let s = first + 1 + r.below(k - 2);
        tab.frets[s] = None;
    }
    tab
}

/// Render a tab as audio (strummed over a few milliseconds) and cut the analysis window.
pub fn render(tab: &Tab, bank: &Bank, r: &mut Rng, fft: &Fft) -> Vec<f32> {
    let len = WIN + (0.2 * RATE) as usize;
    let mut mix = vec![0.0f32; len];
    let down = r.f() < 0.5;
    let spread = if tab.count() > 1 { r.range(0.0, 0.03) } else { 0.0 };
    let order: Vec<usize> = (0..STRINGS).filter(|s| tab.frets[*s].is_some()).collect();
    for (n, &s) in order.iter().enumerate() {
        let f = tab.frets[s].unwrap() as usize;
        let rank = if down { n } else { order.len() - 1 - n };
        let delay = (rank as f32 / order.len().max(1) as f32 * spread * RATE) as usize;
        let gain = r.range(0.6, 1.0);
        let clip = bank.pick(s, f, r);
        for (i, v) in clip.iter().enumerate() {
            if i + delay < len {
                mix[i + delay] += v * gain;
            }
        }
    }
    // analysis window starts shortly after the pick, as it will live
    let start = (r.range(0.04, 0.08) * RATE) as usize;
    let mut w: Vec<f32> = mix[start..start + WIN].to_vec();
    let rms = (w.iter().map(|v| v * v).sum::<f32>() / WIN as f32).sqrt().max(1e-9);
    let noise = rms * 10f32.powf(r.range(-50.0, -30.0) / 20.0);
    for v in &mut w {
        *v += r.normal() * noise;
    }
    fft.features(&w)
}

pub fn example(bank: &Bank, r: &mut Rng, fft: &Fft) -> Example {
    let tab = random_tab(r);
    let x = render(&tab, bank, r, fft);
    let mut y = [0u8; STRINGS];
    for s in 0..STRINGS {
        y[s] = tab.frets[s].map_or(0, |f| f + 1);
    }
    Example { x, y }
}

// ------------------------------------------------------------------------------------ network

struct Dense {
    n_in: usize,
    n_out: usize,
    w: Vec<f32>,
    b: Vec<f32>,
}

impl Dense {
    fn new(n_in: usize, n_out: usize, r: &mut Rng) -> Self {
        let s = (2.0 / n_in as f32).sqrt();
        Dense { n_in, n_out, w: (0..n_in * n_out).map(|_| r.normal() * s).collect(), b: vec![0.0; n_out] }
    }

    fn forward(&self, x: &[f32], out: &mut [f32]) {
        for o in 0..self.n_out {
            let row = &self.w[o * self.n_in..(o + 1) * self.n_in];
            out[o] = self.b[o] + row.iter().zip(x).map(|(a, b)| a * b).sum::<f32>();
        }
    }
}

pub const HIDDEN: [usize; 2] = [64, 32];
/// The notes the pitch network looks for: the lowest open string up to the highest fret of the top one.
pub const NOTE_LO: usize = 40;
pub const NOTE_HI: usize = 64 + MAX_FRET;
pub const NNOTES: usize = NOTE_HI - NOTE_LO + 1;
/// A candidate's first this-many features describe the pitch alone (overtones and salience).
const PITCH_DIM: usize = 24 + SAL_OFFSETS.len();

/// Three dense layers with a single output: features -> ReLU -> ReLU -> score.
struct Net3 {
    l: [Dense; 3],
}

struct Act {
    a1: Vec<f32>,
    a2: Vec<f32>,
}

impl Net3 {
    fn new(n_in: usize, r: &mut Rng) -> Self {
        Net3 { l: [Dense::new(n_in, HIDDEN[0], r), Dense::new(HIDDEN[0], HIDDEN[1], r), Dense::new(HIDDEN[1], 1, r)] }
    }

    fn forward(&self, x: &[f32]) -> (f32, Act) {
        let mut a1 = vec![0.0; HIDDEN[0]];
        self.l[0].forward(x, &mut a1);
        a1.iter_mut().for_each(|v| *v = v.max(0.0));
        let mut a2 = vec![0.0; HIDDEN[1]];
        self.l[1].forward(&a1, &mut a2);
        a2.iter_mut().for_each(|v| *v = v.max(0.0));
        let mut z = [0.0];
        self.l[2].forward(&a2, &mut z);
        (z[0], Act { a1, a2 })
    }

    fn score(&self, x: &[f32]) -> f32 {
        self.forward(x).0
    }

    /// Adds the gradient of a loss with dLoss/dscore = `d` into `g` (six arrays: w, b for each layer).
    fn backward(&self, x: &[f32], act: &Act, d: f32, g: &mut [Vec<f32>]) {
        let mut d2 = vec![0.0f32; HIDDEN[1]];
        for j in 0..HIDDEN[1] {
            g[4][j] += d * act.a2[j];
            if act.a2[j] > 0.0 {
                d2[j] = d * self.l[2].w[j];
            }
        }
        g[5][0] += d;
        let mut d1 = vec![0.0f32; HIDDEN[0]];
        for j in 0..HIDDEN[1] {
            if d2[j] == 0.0 {
                continue;
            }
            g[3][j] += d2[j];
            for i in 0..HIDDEN[0] {
                g[2][j * HIDDEN[0] + i] += d2[j] * act.a1[i];
                if act.a1[i] > 0.0 {
                    d1[i] += d2[j] * self.l[1].w[j * HIDDEN[0] + i];
                }
            }
        }
        let n_in = self.l[0].n_in;
        for i in 0..HIDDEN[0] {
            if d1[i] == 0.0 {
                continue;
            }
            g[1][i] += d1[i];
            for k in 0..n_in {
                g[0][i * n_in + k] += d1[i] * x[k];
            }
        }
    }

    fn zeros(&self) -> Vec<Vec<f32>> {
        self.l.iter().flat_map(|l| [vec![0.0; l.w.len()], vec![0.0; l.b.len()]]).collect()
    }

    fn params(&mut self) -> Vec<&mut Vec<f32>> {
        self.l.iter_mut().flat_map(|l| [&mut l.w, &mut l.b]).collect()
    }

    fn write(&self, v: &mut Vec<u8>) {
        for l in &self.l {
            for x in l.w.iter().chain(&l.b) {
                v.extend(x.to_le_bytes());
            }
        }
    }

    fn size(&self) -> usize {
        self.l.iter().map(|l| (l.w.len() + l.b.len()) * 4).sum()
    }

    fn read(&mut self, b: &[u8], at: &mut usize) {
        for l in &mut self.l {
            for x in l.w.iter_mut().chain(l.b.iter_mut()) {
                *x = f32::from_le_bytes(b[*at..*at + 4].try_into().unwrap());
                *at += 4;
            }
        }
    }
}

/// Two small networks and a search.
///
/// - The *pitch* network looks at the spectrum around each possible note (its overtones, its
///   neighbours) and says whether that note is sounding. It does not care which string.
/// - The *string* network scores each (string, fret) that could play a note, from the same
///   spectrum plus which string it is: wound and plain strings, and your own guitar once you
///   have calibrated, differ in how their overtones sit.
/// - The decode picks the sounding notes, then gives each note its own string, choosing the
///   combination the string network likes best among shapes a hand can actually hold.
pub struct TabNet {
    pitch: Net3,
    string: Net3,
}

impl TabNet {
    pub fn new(seed: u64) -> Self {
        let mut r = Rng::new(seed);
        TabNet { pitch: Net3::new(PITCH_DIM, &mut r), string: Net3::new(CAND_DIM, &mut r) }
    }

    /// The candidate that stands for a note in the pitch network (any string that can play it).
    fn rep(note: usize) -> usize {
        for s in 0..STRINGS {
            if note >= OPEN[s] as usize && note - OPEN[s] as usize <= MAX_FRET {
                return s * (MAX_FRET + 1) + note - OPEN[s] as usize;
            }
        }
        unreachable!("note {note} is outside the fretboard")
    }

    /// Probability that each note NOTE_LO.. is sounding.
    pub fn note_probs(&self, x: &[f32]) -> Vec<f32> {
        (NOTE_LO..=NOTE_HI)
            .map(|m| {
                let c = Self::rep(m);
                1.0 / (1.0 + (-self.pitch.score(&x[c * CAND_DIM..c * CAND_DIM + PITCH_DIM])).exp())
            })
            .collect()
    }

    /// The (string, fret) pairs that can play a note.
    fn places(note: usize) -> Vec<(usize, usize)> {
        (0..STRINGS).filter(|&s| note >= OPEN[s] as usize && note - OPEN[s] as usize <= MAX_FRET).map(|s| (s, note - OPEN[s] as usize)).collect()
    }

    pub fn detect(&self, x: &[f32]) -> Tab {
        let probs = self.note_probs(x);
        let mut notes: Vec<(usize, f32)> = probs.iter().enumerate().filter(|(_, p)| **p > 0.5).map(|(i, p)| (i + NOTE_LO, *p)).collect();
        notes.sort_by(|a, b| b.1.total_cmp(&a.1));
        notes.truncate(STRINGS);
        notes.sort_by_key(|n| n.0);
        // log-probability of each place of each note, from the string network
        let options: Vec<Vec<(usize, usize, f32)>> = notes
            .iter()
            .map(|&(m, _)| {
                let pl = Self::places(m);
                let z: Vec<f32> = pl.iter().map(|&(s, f)| self.string.score(&x[(s * (MAX_FRET + 1) + f) * CAND_DIM..][..CAND_DIM])).collect();
                let mx = z.iter().cloned().fold(f32::MIN, f32::max);
                let lse = mx + z.iter().map(|v| (v - mx).exp()).sum::<f32>().ln();
                pl.iter().zip(&z).map(|(&(s, f), v)| (s, f, v - lse)).collect()
            })
            .collect();
        let mut best: (f32, Vec<(usize, usize)>) = (f32::MIN, Vec::new());
        let mut cur: Vec<(usize, usize)> = Vec::new();
        fn go(i: usize, options: &[Vec<(usize, usize, f32)>], used: u8, cur: &mut Vec<(usize, usize)>, score: f32, best: &mut (f32, Vec<(usize, usize)>)) {
            if i == options.len() {
                // a hand spans about four frets above the lowest fretted note
                let fretted: Vec<usize> = cur.iter().map(|c| c.1).filter(|f| *f > 0).collect();
                let span = fretted.iter().max().zip(fretted.iter().min()).map_or(0, |(a, b)| a - b);
                let total = score - 1.5 * span.saturating_sub(4) as f32;
                if total > best.0 {
                    *best = (total, cur.clone());
                }
                return;
            }
            for &(s, f, lp) in &options[i] {
                if used & (1 << s) == 0 {
                    cur.push((s, f));
                    go(i + 1, options, used | 1 << s, cur, score + lp, best);
                    cur.pop();
                }
            }
        }
        go(0, &options, 0, &mut cur, 0.0, &mut best);
        let mut tab = Tab::default();
        for (s, f) in best.1 {
            tab.frets[s] = Some(f as u8);
        }
        tab
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut v = b"GFXT3".to_vec();
        self.pitch.write(&mut v);
        self.string.write(&mut v);
        v
    }

    pub fn from_bytes(b: &[u8]) -> Result<TabNet, String> {
        let mut net = TabNet::new(1);
        if b.len() != 5 + net.pitch.size() + net.string.size() || &b[..5] != b"GFXT3" {
            return Err("not a tab detector file for this version".into());
        }
        let mut at = 5;
        net.pitch.read(b, &mut at);
        net.string.read(b, &mut at);
        Ok(net)
    }

    pub fn save(&self, path: &std::path::Path) -> Result<(), String> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        std::fs::write(path, self.to_bytes()).map_err(|e| e.to_string())
    }

    pub fn load(path: &std::path::Path) -> Result<TabNet, String> {
        TabNet::from_bytes(&std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?)
    }
}

/// Where the detector fine-tuned on your guitar, and your calibration recordings, are kept.
/// They belong to the active calibration profile (see `profiles`).
pub fn user_model_path() -> std::path::PathBuf {
    crate::profiles::model_path()
}

pub fn calibration_path() -> std::path::PathBuf {
    crate::profiles::recordings_path()
}

static DEFAULT_BYTES: &[u8] = include_bytes!("tabnet_default.bin");

impl TabNet {
    /// The detector that comes with the program, trained on the string model alone.
    pub fn shipped() -> std::sync::Arc<TabNet> {
        static CELL: std::sync::OnceLock<std::sync::Arc<TabNet>> = std::sync::OnceLock::new();
        CELL.get_or_init(|| std::sync::Arc::new(TabNet::from_bytes(DEFAULT_BYTES).unwrap_or_else(|_| TabNet::new(1)))).clone()
    }

    /// Your calibrated detector if you have made one, otherwise the shipped one.
    pub fn current() -> std::sync::Arc<TabNet> {
        TabNet::load(&user_model_path()).map(std::sync::Arc::new).unwrap_or_else(|_| TabNet::shipped())
    }
}

// ------------------------------------------------------------------------------------ training

struct AdamState {
    m: Vec<Vec<f32>>,
    v: Vec<Vec<f32>>,
}

fn adam(params: Vec<&mut Vec<f32>>, g: &[Vec<f32>], st: &mut AdamState, t: i32, lr: f32, batch: usize) {
    let (b1, b2) = (0.9f32, 0.999f32);
    let (c1, c2) = (1.0 - b1.powi(t), 1.0 - b2.powi(t));
    for (k, p) in params.into_iter().enumerate() {
        for i in 0..p.len() {
            let gi = g[k][i] / batch as f32;
            st.m[k][i] = b1 * st.m[k][i] + (1.0 - b1) * gi;
            st.v[k][i] = b2 * st.v[k][i] + (1.0 - b2) * gi * gi;
            p[i] -= lr * (st.m[k][i] / c1) / ((st.v[k][i] / c2).sqrt() + 1e-8);
        }
    }
}

/// Train (or keep training) both networks with Adam on freshly drawn examples; `bank` decides
/// whether they come from the string model alone or with calibration recordings laid over it.
/// `progress` gets (step, loss) after each step and returns false to stop.
pub fn train(net: &mut TabNet, bank: &Bank, steps: usize, batch: usize, lr: f32, seed: u64, mut progress: impl FnMut(usize, f32) -> bool) {
    let fft = Fft::new();
    let mut r = Rng::new(seed);
    let zeros = |n: &Net3| -> AdamState { AdamState { m: n.zeros(), v: n.zeros() } };
    let (mut sp, mut ss) = (zeros(&net.pitch), zeros(&net.string));
    for step in 0..steps {
        let data: Vec<Example> = (0..batch).map(|_| example(bank, &mut r, &fft)).collect();
        let (mut gp, mut gs) = (net.pitch.zeros(), net.string.zeros());
        let mut loss = 0.0;
        for ex in &data {
            // which notes sound
            let mut want = [false; NNOTES];
            for s in 0..STRINGS {
                if ex.y[s] > 0 {
                    want[OPEN[s] as usize + ex.y[s] as usize - 1 - NOTE_LO] = true;
                }
            }
            for (i, &w) in want.iter().enumerate() {
                let c = TabNet::rep(i + NOTE_LO);
                let x = &ex.x[c * CAND_DIM..c * CAND_DIM + PITCH_DIM];
                let (z, act) = net.pitch.forward(x);
                let p = 1.0 / (1.0 + (-z).exp());
                loss -= if w { p.max(1e-9).ln() } else { (1.0 - p).max(1e-9).ln() };
                net.pitch.backward(x, &act, p - w as u8 as f32, &mut gp);
            }
            // which string plays each sounding note
            for s in 0..STRINGS {
                if ex.y[s] == 0 {
                    continue;
                }
                let note = OPEN[s] as usize + ex.y[s] as usize - 1;
                let pl = TabNet::places(note);
                let outs: Vec<(f32, Act)> = pl.iter().map(|&(s2, f2)| net.string.forward(&ex.x[(s2 * (MAX_FRET + 1) + f2) * CAND_DIM..][..CAND_DIM])).collect();
                let mx = outs.iter().map(|o| o.0).fold(f32::MIN, f32::max);
                let sum: f32 = outs.iter().map(|o| (o.0 - mx).exp()).sum();
                for (k, &(s2, f2)) in pl.iter().enumerate() {
                    let p = (outs[k].0 - mx).exp() / sum;
                    let hit = s2 == s;
                    if hit {
                        loss -= p.max(1e-9).ln();
                    }
                    net.string.backward(&ex.x[(s2 * (MAX_FRET + 1) + f2) * CAND_DIM..][..CAND_DIM], &outs[k].1, p - hit as u8 as f32, &mut gs);
                }
            }
        }
        let lr = lr * (0.05 + 0.95 * 0.5 * (1.0 + (PI * step as f32 / steps.max(1) as f32).cos()));
        adam(net.pitch.params(), &gp, &mut sp, step as i32 + 1, lr, batch);
        adam(net.string.params(), &gs, &mut ss, step as i32 + 1, lr, batch);
        if !progress(step, loss / batch as f32) {
            break;
        }
    }
}

/// How well a network does on fresh examples: (all strings right, same notes right on any string,
/// fraction of strings right).
pub fn evaluate(net: &TabNet, bank: &Bank, n: usize, seed: u64) -> (f32, f32, f32) {
    let by = evaluate_by_size(net, bank, n, seed);
    let tot: usize = by.iter().map(|b| b.0).sum::<usize>().max(1);
    let f = |g: fn(&(usize, usize, usize)) -> usize| by.iter().map(g).sum::<usize>() as f32;
    (f(|b| b.1) / tot as f32, f(|b| b.2) / tot as f32, 0.0)
}

/// (examples, tabs exactly right, right notes on any strings) for 1..=6 strings sounding.
pub fn evaluate_by_size(net: &TabNet, bank: &Bank, n: usize, seed: u64) -> [(usize, usize, usize); STRINGS] {
    let fft = Fft::new();
    let mut r = Rng::new(seed);
    let mut out = [(0, 0, 0); STRINGS];
    for _ in 0..n {
        let ex = example(bank, &mut r, &fft);
        let got = net.detect(&ex.x);
        let mut want = Tab::default();
        for s in 0..STRINGS {
            want.frets[s] = (ex.y[s] > 0).then(|| ex.y[s] - 1);
        }
        let k = want.count().clamp(1, STRINGS) - 1;
        out[k].0 += 1;
        out[k].1 += (got == want) as usize;
        let (mut a, mut b) = (got.notes(), want.notes());
        a.sort();
        b.sort();
        out[k].2 += (a == b) as usize;
    }
    out
}

#[allow(dead_code)]
fn evaluate_old(net: &TabNet, bank: &Bank, n: usize, seed: u64) -> (f32, f32, f32) {
    let fft = Fft::new();
    let mut r = Rng::new(seed);
    let (mut exact, mut pitch, mut strings) = (0, 0, 0);
    for _ in 0..n {
        let ex = example(bank, &mut r, &fft);
        let got = net.detect(&ex.x);
        let mut want = Tab::default();
        for s in 0..STRINGS {
            want.frets[s] = (ex.y[s] > 0).then(|| ex.y[s] - 1);
        }
        exact += (got == want) as usize;
        let (mut a, mut b) = (got.notes(), want.notes());
        a.sort();
        b.sort();
        pitch += (a == b) as usize;
        strings += (0..STRINGS).filter(|s| got.frets[*s] == want.frets[*s]).count();
    }
    (exact as f32 / n as f32, pitch as f32 / n as f32, strings as f32 / (n * STRINGS) as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The calibration panel only moves on when the shipped detector hears the note it asked for.
    #[test]
    fn every_calibration_note_is_recognised_by_the_shipped_detector() {
        let net = TabNet::shipped();
        let fft = Fft::new();
        let mut r = Rng::new(7);
        let mut missed = vec![];
        for s in 0..STRINGS {
            for f in [0usize, 5, 9, 12] {
                let want = OPEN[s] as usize + f;
                let note = synth_note(s, f, WIN + (0.3 * RATE) as usize, &mut r);
                let start = (0.06 * RATE) as usize;
                let p = net.note_probs(&fft.features(&note[start..start + WIN]));
                if p[want - NOTE_LO] < 0.2 {
                    missed.push((s, f, p[want - NOTE_LO]));
                }
            }
        }
        assert!(missed.is_empty(), "not recognised: {missed:?}");
    }

    #[test]
    fn chords_are_named_from_their_notes() {
        assert_eq!(chord_of(&[40, 47, 52, 56, 59, 64]), Some((4, 0))); // E major
        assert_eq!(chord_of(&[45, 52, 57, 60, 64]), Some((9, 1))); // A minor
        assert_eq!(chord_of(&[40, 47]), Some((4, 4))); // E5
        assert_eq!(chord_of(&[43, 47, 50, 53]), Some((7, 2))); // G7
        assert_eq!(chord_of(&[40]), None);
    }

    #[test]
    fn calibration_file_round_trips() {
        let mut c = Calibration::default();
        c.add(2, 5, vec![0.1, -0.2, 0.3]);
        let back = Calibration::from_bytes(&c.to_bytes()).unwrap();
        assert_eq!(back.clips, c.clips);
        assert!(Calibration::from_bytes(b"junk").is_err());
    }

    #[test]
    fn a_synthetic_note_has_its_pitch() {
        let mut r = Rng::new(3);
        let fft = Fft::new();
        let note = synth_note(1, 7, WIN, &mut r); // A string, 7th fret = E3 = 164.8 Hz
        let mag = fft.magnitude(&note);
        let k = (1..mag.len() / 4).max_by(|&a, &b| mag[a].total_cmp(&mag[b])).unwrap();
        let hz = k as f32 * RATE / WIN as f32;
        assert!((hz - 164.8).abs() < 6.0, "peak at {hz} Hz");
    }

    #[test]
    fn weights_round_trip() {
        let net = TabNet::new(5);
        let back = TabNet::from_bytes(&net.to_bytes()).unwrap();
        let x = vec![0.3; NFEAT];
        assert_eq!(net.note_probs(&x), back.note_probs(&x));
        assert_eq!(net.detect(&x), back.detect(&x));
    }
}
