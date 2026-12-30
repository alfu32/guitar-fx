//! Memory networks: small neural networks that can remember, trained from scratch.
//!
//! A WaveNet (the Neural Amp Modeler) only sees a few milliseconds of past input, so it can model
//! an amp but never an echo or a reverb. `DelayNet` is a recurrent network whose recurrence is a
//! bank of learnable delay lines, the way an echo actually works:
//!
//! ```text
//!   u[n]  = sum_k w_k * v[n - d_k(n)]       (K taps; each delay is fractional, learnable, and may
//!                                            swing with an LFO: d_k(n) = d + amp * sin(2 pi (phi + rho n)))
//!   lp[n] = (1 - a) * u[n] + a * lp[n - 1]  (a learnable one-pole lowpass in the loop: darker repeats)
//!   v[n]  = x[n] + lp[n]                    (the recurrent state)
//!   y[n]  = c0 * x[n] + g * lp[n]
//! ```
//!
//! The delays, LFO settings, tap weights, damping and gains are the weights of the network. Gradients are exact
//! (backpropagation through time, written by hand, checked against finite differences in the tests),
//! including the gradient with respect to each delay time through the linear interpolation.
//! Training uses Adam. Delay times are a non-convex problem (a sharp echo only gives a gradient when
//! the delay is already close), so `init_from_audio` seeds them from the cross-correlation of the
//! wet and dry signals and gradient descent refines them.

/// One tap of the delay bank.
#[derive(Clone, Debug, PartialEq)]
pub struct Tap {
    /// Delay in samples, at least 1 (the loop must be causal).
    pub d: f64,
    /// Feedback weight.
    pub w: f64,
    /// Swing of the delay in samples (0 for a plain echo; a flanger or chorus modulates).
    pub amp: f64,
    /// LFO rate in cycles per sample.
    pub rho: f64,
    /// LFO phase at sample 0, in cycles.
    pub phi: f64,
}

impl Tap {
    pub fn fixed(d: f64, w: f64) -> Self {
        Self { d, w, amp: 0.0, rho: 0.0, phi: 0.0 }
    }

    /// The delay at sample `n`, and the LFO angle.
    #[inline]
    fn delay_at(&self, n: usize) -> (f64, f64) {
        let th = std::f64::consts::TAU * (self.phi + self.rho * n as f64);
        (self.d + self.amp * th.sin(), th)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct DelayNet {
    pub c0: f64,
    pub g: f64,
    /// Damping coefficient of the loop lowpass, 0 (no damping) to just below 1.
    pub a: f64,
    pub taps: Vec<Tap>,
}

/// Everything the backward pass needs from the forward pass.
pub struct Trace {
    pub y: Vec<f64>,
    v: Vec<f64>,
    lp: Vec<f64>,
    u: Vec<f64>,
    r: Vec<Vec<f64>>,
}

#[inline]
fn at(v: &[f64], i: isize) -> f64 {
    if i < 0 { 0.0 } else { v[i as usize] }
}

impl DelayNet {
    pub fn new(taps: usize) -> Self {
        Self {
            c0: 1.0,
            g: 0.3,
            a: 0.2,
            taps: (0..taps).map(|k| Tap::fixed(800.0 * (k as f64 + 1.0), 0.3)).collect(),
        }
    }

    pub fn n_params(&self) -> usize {
        3 + 5 * self.taps.len()
    }

    pub fn params(&self) -> Vec<f64> {
        let mut p = vec![self.c0, self.g, self.a];
        for t in &self.taps {
            p.extend([t.d, t.w, t.amp, t.rho, t.phi]);
        }
        p
    }

    pub fn set_params(&mut self, p: &[f64]) {
        self.c0 = p[0];
        self.g = p[1];
        self.a = p[2];
        for (k, t) in self.taps.iter_mut().enumerate() {
            let q = &p[3 + 5 * k..8 + 5 * k];
            (t.d, t.w, t.amp, t.rho, t.phi) = (q[0], q[1], q[2], q[3], q[4]);
        }
    }

    /// Keep the weights in the region where the network is causal and stable.
    pub fn clamp(&mut self, max_delay: f64) {
        self.a = self.a.clamp(0.0, 0.995);
        let mut sum = 0.0;
        for t in &mut self.taps {
            t.d = t.d.clamp(1.0, max_delay);
            t.amp = t.amp.clamp(0.0, t.d - 1.0); // the delay must never drop below one sample
            t.rho = t.rho.clamp(0.0, 0.01);
            t.w = t.w.clamp(-0.98, 0.98);
            sum += t.w.abs();
        }
        if sum > 0.98 {
            for t in &mut self.taps {
                t.w *= 0.98 / sum; // the loop gain must stay below 1 or the echoes grow
            }
        }
    }

    pub fn forward(&self, x: &[f64]) -> Trace {
        let n = x.len();
        let k = self.taps.len();
        let (mut y, mut v, mut lp, mut u) = (vec![0.0; n], vec![0.0; n], vec![0.0; n], vec![0.0; n]);
        let mut r = vec![vec![0.0; n]; k];
        for i in 0..n {
            let mut sum = 0.0;
            for (j, t) in self.taps.iter().enumerate() {
                let dn = t.delay_at(i).0;
                let di = dn.floor();
                let f = dn - di;
                let p = i as isize - di as isize;
                let rv = (1.0 - f) * at(&v, p) + f * at(&v, p - 1);
                r[j][i] = rv;
                sum += t.w * rv;
            }
            u[i] = sum;
            lp[i] = (1.0 - self.a) * sum + self.a * if i > 0 { lp[i - 1] } else { 0.0 };
            v[i] = x[i] + lp[i];
            y[i] = self.c0 * x[i] + self.g * lp[i];
        }
        Trace { y, v, lp, u, r }
    }

    /// Gradient of the loss with respect to `params()`, given dLoss/dy for every sample.
    pub fn backward(&self, x: &[f64], tr: &Trace, gy: &[f64]) -> Vec<f64> {
        let n = x.len();
        let mut grad = vec![0.0; self.n_params()];
        let mut gv = vec![0.0; n];
        let mut carry = 0.0; // a * dLoss/dlp[i + 1]
        for i in (0..n).rev() {
            grad[0] += gy[i] * x[i];
            grad[1] += gy[i] * tr.lp[i];
            let glp = gv[i] + gy[i] * self.g + carry;
            let prev = if i > 0 { tr.lp[i - 1] } else { 0.0 };
            grad[2] += glp * (prev - tr.u[i]);
            let gu = (1.0 - self.a) * glp;
            carry = self.a * glp;
            for (j, t) in self.taps.iter().enumerate() {
                grad[4 + 5 * j] += gu * tr.r[j][i];
                let gr = gu * t.w;
                let (dn, th) = t.delay_at(i);
                let di = dn.floor();
                let f = dn - di;
                let p = i as isize - di as isize;
                if p >= 0 {
                    gv[p as usize] += gr * (1.0 - f);
                }
                if p - 1 >= 0 {
                    gv[(p - 1) as usize] += gr * f;
                }
                let gdn = gr * (at(&tr.v, p - 1) - at(&tr.v, p));
                grad[3 + 5 * j] += gdn;
                grad[5 + 5 * j] += gdn * th.sin();
                let dth = gdn * t.amp * th.cos() * std::f64::consts::TAU;
                grad[6 + 5 * j] += dth * i as f64;
                grad[7 + 5 * j] += dth;
            }
        }
        grad
    }

    /// Mean squared error against a target, and its gradient.
    pub fn loss_and_grad(&self, x: &[f64], target: &[f64]) -> (f64, Vec<f64>) {
        let tr = self.forward(x);
        let n = x.len() as f64;
        let mut loss = 0.0;
        let gy: Vec<f64> = tr
            .y
            .iter()
            .zip(target)
            .map(|(y, t)| {
                loss += (y - t) * (y - t) / n;
                2.0 * (y - t) / n
            })
            .collect();
        (loss, self.backward(x, &tr, &gy))
    }

    /// Seed the delay times from the cross-correlation of the wet signal with the dry one: the
    /// strongest lags are where the echoes are. Fractional position by parabolic interpolation.
    pub fn init_from_audio(&mut self, x: &[f64], wet: &[f64], max_lag: usize) {
        let n = x.len();
        let max_lag = max_lag.min(n.saturating_sub(2));
        let resid: Vec<f64> = wet.iter().zip(x).map(|(w, d)| w - d).collect(); // the wet part, assuming unity dry
        let corr: Vec<f64> = (0..=max_lag).map(|l| (l..n).map(|i| resid[i] * x[i - l]).sum::<f64>()).collect();
        let norm: f64 = x.iter().map(|s| s * s).sum::<f64>().max(1e-12);
        let mut taken: Vec<usize> = Vec::new();
        for t in &mut self.taps {
            let best = (2..max_lag)
                .filter(|l| taken.iter().all(|&p| (*l as isize - p as isize).unsigned_abs() > 8))
                .max_by(|&a, &b| corr[a].abs().total_cmp(&corr[b].abs()));
            let Some(l) = best else { break };
            taken.push(l);
            let (a, b, c) = (corr[l - 1].abs(), corr[l].abs(), corr[l + 1].abs());
            let den = a - 2.0 * b + c;
            let off = if den.abs() > 1e-12 { 0.5 * (a - c) / den } else { 0.0 };
            t.d = l as f64 + off.clamp(-0.5, 0.5);
            t.w = (corr[l] / norm).clamp(-0.9, 0.9);
        }
        self.c0 = 1.0;
    }
}

/// The Adam optimiser.
pub struct Adam {
    m: Vec<f64>,
    v: Vec<f64>,
    t: i32,
    pub lr: Vec<f64>,
}

impl Adam {
    /// `lr` is one learning rate per parameter (delays move in samples, weights in fractions).
    pub fn new(lr: Vec<f64>) -> Self {
        Self { m: vec![0.0; lr.len()], v: vec![0.0; lr.len()], t: 0, lr }
    }

    pub fn step(&mut self, p: &mut [f64], g: &[f64]) {
        const B1: f64 = 0.9;
        const B2: f64 = 0.999;
        self.t += 1;
        for i in 0..p.len() {
            self.m[i] = B1 * self.m[i] + (1.0 - B1) * g[i];
            self.v[i] = B2 * self.v[i] + (1.0 - B2) * g[i] * g[i];
            let mh = self.m[i] / (1.0 - B1.powi(self.t));
            let vh = self.v[i] / (1.0 - B2.powi(self.t));
            p[i] -= self.lr[i] * mh / (vh.sqrt() + 1e-8);
        }
    }
}

/// Train a network on dry/wet audio with Adam. `lr_scale` scales the learning rates (use less
/// after a search has already put the weights close). The best weights seen are kept, so a
/// training run can only improve the network. Returns the best loss.
pub fn train(net: &mut DelayNet, x: &[f64], wet: &[f64], steps: usize, max_delay: f64, lr_scale: f64, log: impl Fn(usize, f64)) -> f64 {
    let mut lr = vec![0.01, 0.01, 0.005];
    for _ in &net.taps {
        lr.push(0.05); // delay, in samples
        lr.push(0.003); // weight
        lr.push(0.05); // modulation swing, in samples
        lr.push(2e-7); // LFO rate, in cycles per sample (a Hz or so is 6e-5)
        lr.push(0.002); // LFO phase, in cycles
    }
    lr.iter_mut().for_each(|l| *l *= lr_scale);
    let mut opt = Adam::new(lr);
    let mut best = (f64::INFINITY, net.params());
    for s in 0..steps {
        let (loss, g) = net.loss_and_grad(x, wet);
        if loss < best.0 {
            best = (loss, net.params());
        }
        let mut p = net.params();
        opt.step(&mut p, &g);
        net.set_params(&p);
        net.clamp(max_delay);
        if s % 50 == 0 || s + 1 == steps {
            log(s, loss);
        }
    }
    let (loss, _) = net.loss_and_grad(x, wet);
    if loss < best.0 {
        best = (loss, net.params());
    }
    net.set_params(&best.1);
    best.0
}

impl DelayNet {
    /// Least-squares dry and wet gains for the current delays: y = c0 x + g lp.
    pub fn fit_gains(&mut self, x: &[f64], target: &[f64]) -> f64 {
        let tr = self.forward(x);
        let (mut xx, mut xl, mut ll, mut xt, mut lt) = (0.0, 0.0, 0.0, 0.0, 0.0);
        for i in 0..x.len() {
            xx += x[i] * x[i];
            xl += x[i] * tr.lp[i];
            ll += tr.lp[i] * tr.lp[i];
            xt += x[i] * target[i];
            lt += tr.lp[i] * target[i];
        }
        let det = xx * ll - xl * xl;
        if det.abs() > 1e-18 {
            self.c0 = (xt * ll - lt * xl) / det;
            self.g = (lt * xx - xt * xl) / det;
        }
        let tr = self.forward(x);
        tr.y.iter().zip(target).map(|(y, t)| (y - t) * (y - t)).sum::<f64>() / x.len() as f64
    }

    /// Find a modulated single tap (a flanger or a chorus). Delay-modulation rate and phase make a
    /// very bumpy loss: on broadband audio a delay that is a few samples off already scrambles the
    /// comb, so gradient descent only works once it starts at the answer. Coarse to fine fixes that:
    /// on audio lowpassed at 150 Hz a delay may be tens of samples off and still look right, so a
    /// grid of centre delays, swings, rates and phases finds the neighbourhood there; then the same
    /// numbers are refined on 400 Hz, 1 kHz, 3 kHz and finally the full band.
    pub fn search_modulated(&mut self, x: &[f64], target: &[f64], sr: f64, max_delay: f64) -> f64 {
        self.a = 0.0;
        self.taps.truncate(1);
        let stages = [150.0, 400.0, 1000.0, 3000.0, 0.0];
        let mut best = (f64::INFINITY, self.taps[0].clone());
        let (xs, ts) = (lowpass(x, stages[0], sr), lowpass(target, stages[0], sr));
        let n = 30;
        for &centre in &[20.0, 40.0, 64.0, 90.0] {
            for &amp in &[6.0, 16.0, 32.0, 50.0] {
                if centre > max_delay || amp > centre - 1.0 {
                    continue;
                }
                for ri in 0..n {
                    let hz = 0.05 * (6.0f64 / 0.05).powf(ri as f64 / (n - 1) as f64);
                    for pi in 0..6 {
                        self.taps[0] = Tap { d: centre, w: 0.3, amp, rho: hz / sr, phi: pi as f64 / 6.0 };
                        let loss = self.fit_gains(&xs, &ts);
                        if loss < best.0 {
                            best = (loss, self.taps[0].clone());
                        }
                    }
                }
            }
        }
        self.taps[0] = best.1;
        let mut loss = best.0;
        for (si, &fc) in stages.iter().enumerate() {
            let (xs, ts) = if fc > 0.0 { (lowpass(x, fc, sr), lowpass(target, fc, sr)) } else { (x.to_vec(), target.to_vec()) };
            // pattern search: nudge each of the five numbers in turn, keep what helps, shrink the steps
            let scale = 1.0 / (1.0 + si as f64 * 2.0);
            let mut step = [6.0 * scale, 0.1, 6.0 * scale, 0.12 / sr * scale, 0.08 * scale];
            loss = self.fit_gains(&xs, &ts);
            for _ in 0..30 {
                for k in 0..5 {
                    for dir in [1.0, -1.0] {
                        let mut t = self.taps[0].clone();
                        match k {
                            0 => t.d += dir * step[0],
                            1 => t.w += dir * step[1],
                            2 => t.amp += dir * step[2],
                            3 => t.rho += dir * step[3],
                            _ => t.phi += dir * step[4],
                        }
                        let mut probe = self.clone();
                        probe.taps[0] = t;
                        probe.clamp(max_delay);
                        let l = probe.fit_gains(&xs, &ts);
                        if l < loss {
                            loss = l;
                            *self = probe;
                            break;
                        }
                    }
                }
                for s in &mut step {
                    *s *= 0.85;
                }
            }
        }
        loss
    }
}

/// A steep-ish lowpass: four one-pole stages. Cutoff 0 means no filtering.
pub fn lowpass(x: &[f64], fc: f64, sr: f64) -> Vec<f64> {
    if fc <= 0.0 {
        return x.to_vec();
    }
    let a = 1.0 - (-std::f64::consts::TAU * fc / sr).exp();
    let mut y = x.to_vec();
    for _ in 0..4 {
        let mut z = 0.0;
        for v in &mut y {
            z += a * (*v - z);
            *v = z;
        }
    }
    y
}

// ------------------------------------------------------------------- running it live

/// A trained network running sample by sample, at any sample rate.
pub struct Runner {
    net: DelayNet,
    ratio: f64, // device rate / training rate
    v: Vec<f64>,
    mask: usize,
    lp: f64,
    n: u64,
}

impl Runner {
    pub fn new(net: DelayNet, trained_at: f64, sr: f64) -> Self {
        let ratio = sr / trained_at;
        let reach = net.taps.iter().map(|t| (t.d + t.amp) * ratio).fold(1.0, f64::max) + 4.0;
        let len = (reach as usize + 1).next_power_of_two();
        Self { net, ratio, v: vec![0.0; len], mask: len - 1, lp: 0.0, n: 0 }
    }

    pub fn process(&mut self, buf: &mut [f32]) {
        let n = &self.net;
        for s in buf {
            let x = *s as f64;
            let t = self.n as f64 / self.ratio; // time in training samples
            let mut u = 0.0;
            for tap in &n.taps {
                let th = std::f64::consts::TAU * (tap.phi + tap.rho * t);
                let dn = ((tap.d + tap.amp * th.sin()) * self.ratio).max(1.0);
                let di = dn.floor();
                let f = dn - di;
                let p = self.n as i64 - di as i64;
                let at = |i: i64| if i < 0 { 0.0 } else { self.v[i as usize & self.mask] };
                u += tap.w * ((1.0 - f) * at(p) + f * at(p - 1));
            }
            // the damping lowpass is defined per training sample; keep its time constant in seconds
            let a = n.a.powf(1.0 / self.ratio);
            self.lp = (1.0 - a) * u + a * self.lp;
            self.v[self.n as usize & self.mask] = x + self.lp;
            let y = n.c0 * x + n.g * self.lp;
            *s = if y.is_finite() { y as f32 } else { 0.0 };
            self.n += 1;
        }
    }
}

// ------------------------------------------------------------------- weight files

/// A trained network with what a person needs to know about it.
pub struct Model {
    pub name: String,
    pub kind: String,
    pub sample_rate: f64,
    /// How far below the target's own level the error settled, in dB.
    pub accuracy_db: f64,
    pub net: DelayNet,
}

impl Model {
    pub fn to_json(&self) -> serde_json::Value {
        use serde_json::json;
        json!({
            "format": "guitar-fx-memnet", "version": 1,
            "name": self.name, "kind": self.kind, "sample_rate": self.sample_rate, "accuracy_db": self.accuracy_db,
            "c0": self.net.c0, "g": self.net.g, "a": self.net.a,
            "taps": self.net.taps.iter().map(|t| json!({"d": t.d, "w": t.w, "amp": t.amp, "rho": t.rho, "phi": t.phi})).collect::<Vec<_>>(),
        })
    }

    pub fn from_json(v: &serde_json::Value) -> Result<Model, String> {
        if v["format"] != "guitar-fx-memnet" {
            return Err("not a guitar-fx memory network".into());
        }
        let f = |v: &serde_json::Value, k: &str| v[k].as_f64().ok_or_else(|| format!("missing {k}"));
        let taps = v["taps"]
            .as_array()
            .ok_or("missing taps")?
            .iter()
            .map(|t| Ok(Tap { d: f(t, "d")?, w: f(t, "w")?, amp: f(t, "amp")?, rho: f(t, "rho")?, phi: f(t, "phi")? }))
            .collect::<Result<Vec<_>, String>>()?;
        if taps.is_empty() || taps.len() > 16 {
            return Err("a network needs between 1 and 16 taps".into());
        }
        let mut net = DelayNet { c0: f(v, "c0")?, g: f(v, "g")?, a: f(v, "a")?, taps };
        net.clamp(1.0e6);
        Ok(Model {
            name: v["name"].as_str().unwrap_or("").to_string(),
            kind: v["kind"].as_str().unwrap_or("").to_string(),
            sample_rate: f(v, "sample_rate")?,
            accuracy_db: v["accuracy_db"].as_f64().unwrap_or(0.0),
            net,
        })
    }

    pub fn save(&self, path: &std::path::Path) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        std::fs::write(path, serde_json::to_string_pretty(&self.to_json()).unwrap()).map_err(|e| e.to_string())
    }

    pub fn load(path: &std::path::Path) -> Result<Model, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Model::from_json(&serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?)
    }

    pub fn runner(&self, sr: f64) -> Runner {
        Runner::new(self.net.clone(), self.sample_rate, sr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signal(n: usize) -> Vec<f64> {
        let mut s = 12345u64;
        (0..n)
            .map(|i| {
                s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let noise = ((s >> 33) as f64 / (1u64 << 31) as f64) - 0.5;
                if i % 97 < 12 { noise } else { 0.0 }
            })
            .collect()
    }

    #[test]
    fn runner_matches_forward_and_weights_round_trip() {
        let x = signal(3000);
        let mut net = DelayNet::new(2);
        net.taps[0] = Tap { d: 123.4, w: 0.45, amp: 9.0, rho: 0.0021, phi: 0.2 };
        net.taps[1] = Tap::fixed(461.8, -0.25);
        let want = net.forward(&x).y;
        let model = Model { name: "t".into(), kind: "test".into(), sample_rate: 16000.0, accuracy_db: 1.0, net };
        let back = Model::from_json(&model.to_json()).unwrap();
        assert_eq!(back.net, model.net);
        let mut buf: Vec<f32> = x.iter().map(|&v| v as f32).collect();
        for chunk in buf.chunks_mut(64) {
            // (the runner is built once; chunking must not matter)
            let _ = chunk;
        }
        let mut r = back.runner(16000.0);
        for chunk in buf.chunks_mut(64) {
            r.process(chunk);
        }
        let err = buf.iter().zip(&want).map(|(a, b)| (*a as f64 - b).abs()).fold(0.0, f64::max);
        assert!(err < 1e-5, "runner differs from the trainer's forward pass by {err}");
    }

    #[test]
    fn gradients_match_finite_differences() {
        let x = signal(400);
        let mut net = DelayNet::new(2);
        net.taps[0] = Tap { d: 23.4, w: 0.45, amp: 6.0, rho: 0.013, phi: 0.2 };
        net.taps[1] = Tap { d: 61.8, w: -0.25, amp: 0.0, rho: 0.0, phi: 0.0 };
        net.a = 0.3;
        net.g = 0.7;
        let target: Vec<f64> = signal(400).iter().map(|s| s * 0.5).collect();
        let (_, g) = net.loss_and_grad(&x, &target);
        let p0 = net.params();
        for i in 0..p0.len() {
            // the interpolated read has kinks where a delay crosses a whole sample; a small step
            // keeps the finite difference on one side of them
            let eps = 1e-9;
            let (mut a, mut b) = (net.clone(), net.clone());
            let (mut pa, mut pb) = (p0.clone(), p0.clone());
            pa[i] += eps;
            pb[i] -= eps;
            a.set_params(&pa);
            b.set_params(&pb);
            let num = (a.loss_and_grad(&x, &target).0 - b.loss_and_grad(&x, &target).0) / (2.0 * eps);
            assert!((num - g[i]).abs() < 1e-4 * (1.0 + num.abs()), "param {i}: numeric {num} analytic {}", g[i]);
        }
    }
}
