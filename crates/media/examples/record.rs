//! `cargo run -p media --example record -- [seconds]`: captures display 0 for
//! `seconds` (default 5), encodes H.264 and writes `out.h264` (Annex B, playable
//! with `ffplay out.h264`). A resolution change mid-recording continues in the same
//! file with a new keyframe. Afterwards the file is decoded back to time the decoder.
use media::{CaptureResult, Capturer, Decoder, Encoder, Gpu, Nv12Converter};
use std::io::Write;
use std::time::{Duration, Instant};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let seconds: u64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(5);
    for line in media::describe_displays()? {
        println!("display {line}");
    }
    let gpu = Gpu::for_output(0)?;
    let mut cap = Capturer::new(&gpu, 0)?;
    let (mut w, mut h) = cap.size();
    let mut conv = Nv12Converter::new(&gpu, w, h)?;
    let mut enc = Encoder::new(&gpu, w, h, 60, 20_000)?;
    println!(
        "capturing {w}x{h} on {} with {} (hardware: {})",
        gpu.adapter_name(),
        enc.name(),
        enc.is_hardware()
    );

    let mut file = std::fs::File::create("out.h264")?;
    let mut stream = Vec::new();
    let (mut frames, mut keyframes, mut bytes) = (0u32, 0u32, 0usize);
    let mut encode_time = Duration::ZERO;
    let mut need_key = true;
    let end = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < end {
        match cap.next_frame(16)? {
            CaptureResult::Frame(bgra) => {
                let nv12 = conv.convert(&bgra)?;
                let t = Instant::now();
                let out = enc.encode(&nv12, need_key)?;
                encode_time += t.elapsed();
                need_key = false;
                frames += 1;
                if let Some(f) = out {
                    keyframes += f.keyframe as u32;
                    bytes += f.data.len();
                    file.write_all(&f.data)?;
                    stream.push(f.data);
                }
            }
            CaptureResult::NoChange => {}
            CaptureResult::Recreated { width, height } => {
                println!("capture recreated: {width}x{height}");
                if (width, height) != (w, h) {
                    (w, h) = (width, height);
                    conv = Nv12Converter::new(&gpu, w, h)?;
                    enc = Encoder::new(&gpu, w, h, 60, 20_000)?;
                }
                need_key = true;
            }
        }
    }
    println!(
        "{frames} frames in {seconds} s, {keyframes} keyframes, {:.1} Mbit/s, average encode {:?}",
        bytes as f64 * 8.0 / seconds as f64 / 1e6,
        encode_time / frames.max(1)
    );

    for (label, mut dec) in [
        ("default", Decoder::new()?),
        ("software", Decoder::new_software()?),
    ] {
        let mut decode_time = Duration::ZERO;
        let mut decoded = 0;
        let mut last = (0, 0);
        for au in &stream {
            let t = Instant::now();
            if let Some(f) = dec.decode(au)? {
                decoded += 1;
                last = (f.width, f.height);
            }
            decode_time += t.elapsed();
        }
        println!(
            "{label} decoder (hardware: {}): {decoded}/{} frames, last {}x{}, average decode+copy {:?}",
            dec.is_hardware(),
            stream.len(),
            last.0,
            last.1,
            decode_time / (stream.len() as u32).max(1)
        );
    }
    println!("wrote out.h264");
    Ok(())
}
