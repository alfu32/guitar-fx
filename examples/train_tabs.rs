//! Train the tab detector on synthetic strings and report how it does: `train_tabs [steps]`.
use guitar_fx_core::tabnet::*;
fn main() {
    let steps: usize = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(600);
    let save = std::env::args().nth(2);
    let mut net = TabNet::new(1);
    let bank = Bank::synthetic(10, 5);
    println!("bank ready");
    let t = std::time::Instant::now();
    train(&mut net, &bank, steps, 64, 3e-3, 7, |s, l| {
        if s % 50 == 0 {
            println!("step {s:5}  loss {l:.3}  {:.0}s", t.elapsed().as_secs_f32());
        }
        true
    });
    let (exact, pitch, strings) = evaluate(&net, &Bank::synthetic(4, 77), 500, 999);
    for (i, b) in evaluate_by_size(&net, &Bank::synthetic(4, 77), 600, 5).iter().enumerate() {
        println!("{} string(s): {} examples, tab exact {:.0}%, right notes {:.0}%", i + 1, b.0, 100.0 * b.1 as f32 / b.0.max(1) as f32, 100.0 * b.2 as f32 / b.0.max(1) as f32);
    }
    // chords: does the detected set of notes spell the same chord as the true one?
    let fft = Fft::new();
    let mut r = Rng::new(31);
    let bank = Bank::synthetic(4, 78);
    let (mut n, mut ok) = (0, 0);
    while n < 400 {
        let ex = example(&bank, &mut r, &fft);
        let mut want = Tab::default();
        for s in 0..STRINGS {
            want.frets[s] = (ex.y[s] > 0).then(|| ex.y[s] - 1);
        }
        if want.count() < 3 {
            continue;
        }
        n += 1;
        ok += (chord_of(&net.detect(&ex.x).notes()) == chord_of(&want.notes())) as usize;
    }
    println!("chords (3+ strings) named the same as the truth: {:.0}%", 100.0 * ok as f32 / n as f32);
    if let Some(path) = save {
        net.save(std::path::Path::new(&path)).unwrap();
        println!("saved {path}");
    }
    println!("all six strings right {:.1}%   right notes on any strings {:.1}%   strings right {:.1}%", exact * 100.0, pitch * 100.0, strings * 100.0);
}


