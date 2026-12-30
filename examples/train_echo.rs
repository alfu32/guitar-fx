//! Teach a `DelayNet` to be an echo, from audio alone: `train_echo [taps] [steps]`.
//! The teacher is the built-in echo effect; the network only ever sees the dry and wet signals.
use guitar_fx_core::effects::{build, parse_spec};
use guitar_fx_core::memnet::{train, DelayNet};

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let taps: usize = a.get(1).and_then(|s| s.parse().ok()).unwrap_or(1);
    let steps: usize = a.get(2).and_then(|s| s.parse().ok()).unwrap_or(600);
    let sr = 16000.0_f32;
    // Training signal: short noise bursts and decaying plucks, one every ~0.4 s.
    let n = (sr * 3.0) as usize;
    let mut s = 99u64;
    let mut x = vec![0.0f32; n];
    for (i, v) in x.iter_mut().enumerate() {
        s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let noise = ((s >> 33) as f32 / (1u64 << 31) as f32) - 0.5;
        let t = i % 6400;
        if t < 400 {
            *v = noise * (1.0 - t as f32 / 400.0);
        }
    }
    let spec = parse_spec("echo", "mix=0.5,time=250,feedback=0.5,tone=0.5").unwrap();
    let mut wet = x.clone();
    build(&spec, sr).process(&mut wet);
    let xd: Vec<f64> = x.iter().map(|&v| v as f64).collect();
    let wd: Vec<f64> = wet.iter().map(|&v| v as f64).collect();

    let mut net = DelayNet::new(taps);
    net.init_from_audio(&xd, &wd, (sr * 0.6) as usize);
    println!("seeded from cross-correlation: {:?}", net.taps);
    let var: f64 = wd.iter().map(|v| v * v).sum::<f64>() / wd.len() as f64;
    let loss = train(&mut net, &xd, &wd, steps, sr as f64 * 1.5, 1.0, |s, l| println!("step {s:4}  loss {l:.3e}  ({:.1} dB below signal)", 10.0 * (var / l.max(1e-30)).log10()));
    println!("learned: c0 {:.3} g {:.3} damping {:.3}", net.c0, net.g, net.a);
    for t in &net.taps {
        println!("  tap: delay {:.2} samples = {:.2} ms, weight {:.3}", t.d, t.d / sr as f64 * 1000.0, t.w);
    }
    println!("final loss {loss:.3e}  (teacher: time 250 ms = {} samples, feedback 0.5)", (0.25 * sr) as usize);
}
