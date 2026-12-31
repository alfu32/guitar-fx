//! Run the chain with the band, effects and Listener together on synthetic guitar and report the
//! process memory and the time per block. usage: soak SECONDS [SPEEDUP]
use guitar_fx_core::band::{BandCmd, BandSettings};
use guitar_fx_core::chain::{Chain, Cmd};
use guitar_fx_core::params::Spec;

fn rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status").ok().and_then(|s| s.lines().find(|l| l.starts_with("VmRSS")).and_then(|l| l.split_whitespace().nth(1)?.parse().ok())).unwrap_or(0)
}

fn main() {
    let secs: f32 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(60.0);
    let speed: f32 = std::env::args().nth(2).and_then(|s| s.parse().ok()).unwrap_or(4.0);
    let sr = 48000.0;
    let specs: Vec<Spec> = [("compressor", ""), ("overdrive", "drive=0.5"), ("reverb", "mix=0.3")].iter().map(|(n, r)| Spec::parse(n, r).unwrap()).collect();
    let (mut chain, ctl) = Chain::controlled(&specs, sr, 0.0, 0.0);
    let m = ctl.meters.clone();
    m.set_listening(true);
    ctl.send(Cmd::Band(BandCmd::Settings(BandSettings { on: true, ..Default::default() })));
    let block = 128usize;
    let total = (secs * sr) as usize / block;
    let mut n = 0usize;
    let t0 = std::time::Instant::now();
    let mut worst = 0.0f64;
    let notes = [82.4f32, 110.0, 146.8, 196.0, 247.0, 329.6];
    for b in 0..total {
        let mut buf = vec![0.0f32; block];
        for v in buf.iter_mut() {
            let t = n as f32 / sr;
            // a pluck every 0.4 s, cycling through the strings
            let k = (t / 0.4) as usize;
            let local = t - k as f32 * 0.4;
            let hz = notes[k % 6];
            *v = (1..=4).map(|h| (-4.0 * local).exp() * 0.2 / h as f32 * (std::f32::consts::TAU * hz * h as f32 * local).sin()).sum();
            n += 1;
        }
        let s = std::time::Instant::now();
        chain.process(&mut buf);
        worst = worst.max(s.elapsed().as_secs_f64());
        let _ = m.analysis();
        std::thread::sleep(std::time::Duration::from_secs_f64(block as f64 / sr as f64 / speed as f64));
        if b % (total / 12).max(1) == 0 {
            println!("{:5.1}s  rss {:7} kB  worst block {:.2} ms", n as f32 / sr, rss_kb(), worst * 1e3);
        }
    }
    println!("done in {:.1}s", t0.elapsed().as_secs_f32());
}
