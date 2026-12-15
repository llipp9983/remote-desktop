//! Real devices: a quiet tone played by `Player` must come back through
//! `Loopback`. Ignored (needs an output device; makes a faint 1 s beep).
use audio::{Chunk, Loopback, Player};
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[test]
#[ignore]
fn a_played_tone_is_captured() {
    let (tx, rx) = mpsc::channel();
    let cap = Loopback::start(move |c| tx.send(c).is_ok()).unwrap();
    let rate = match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
        Chunk::Format { rate, channels } => {
            assert_eq!(channels, 2);
            rate
        }
        other => panic!("first chunk {other:?}"),
    };
    let player = Player::start().unwrap();
    player.set_format(48_000, 2);
    player.set_volume(1.0);
    // 1 s of 440 Hz at about -34 dBFS, in 10 ms pushes.
    let t0 = Instant::now();
    let mut n = 0u64;
    let mut peak = 0i32;
    let mut first_heard = None;
    while t0.elapsed() < Duration::from_millis(1500) {
        if t0.elapsed() < Duration::from_secs(1) {
            let mut s = Vec::new();
            for _ in 0..480 {
                let v = ((n as f64 * 440.0 * std::f64::consts::TAU / 48_000.0).sin() * 600.0) as i16;
                s.extend([v, v]);
                n += 1;
            }
            player.push(&s);
        }
        while let Ok(c) = rx.try_recv() {
            if let Chunk::Pcm(p) = c {
                let m = p.iter().map(|s| (*s as i32).abs()).max().unwrap_or(0);
                if m > 200 && first_heard.is_none() {
                    first_heard = Some(t0.elapsed());
                }
                peak = peak.max(m);
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(player);
    drop(cap);
    println!("capture rate {rate}, peak {peak}, first heard after {first_heard:?}");
    assert!(peak > 200, "tone not captured (peak {peak})");
}
