//! Train a memory network to copy a built-in effect: `train_effect echo|flanger "params" [taps] [steps]`.
use guitar_fx_core::memnet::Model;
use guitar_fx_core::trainer::{train_teacher, Progress, Shape};

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let effect = a.get(1).map(String::as_str).unwrap_or("flanger");
    let params = a.get(2).map(String::as_str).unwrap_or("");
    let taps = a.get(3).and_then(|s| s.parse().ok()).unwrap_or(1);
    let steps = a.get(4).and_then(|s| s.parse().ok()).unwrap_or(400);
    let shape = if matches!(effect, "flanger" | "chorus") { Shape::Modulated } else { Shape::Echo };
    let p = Progress::default();
    let t = std::time::Instant::now();
    let m: Model = train_teacher(&format!("{effect}-test"), effect, params, shape, taps, steps, &p).unwrap();
    println!("{effect} ({}): {:.1} dB below the signal, {:.1} s", shape.label(), m.accuracy_db, t.elapsed().as_secs_f32());
    println!("c0 {:.3} g {:.3} a {:.3}", m.net.c0, m.net.g, m.net.a);
    for t in &m.net.taps {
        println!("  d {:.2} ({:.2} ms) w {:.3} amp {:.2} rate {:.3} Hz phase {:.3}", t.d, t.d / 16.0, t.w, t.amp, t.rho * 16000.0, t.phi);
    }
}
