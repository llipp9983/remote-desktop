use media::windows::Win32::Graphics::Direct3D11::{
    ID3D11Texture2D, D3D11_BIND_SHADER_RESOURCE, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT,
};
use media::windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use media::{CaptureResult, Capturer, Decoder, Encoder, Gpu, Nv12Converter};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};

/// One desktop duplication of an output per process at a time: capture tests take
/// turns.
static DESKTOP: Mutex<()> = Mutex::new(());
/// The latency test measures alone: it takes this for writing, every other test
/// that uses the GPU/encoders for reading.
static TIMING: RwLock<()> = RwLock::new(());

fn shared() -> std::sync::RwLockReadGuard<'static, ()> {
    TIMING.read().unwrap_or_else(|e| e.into_inner())
}

/// A `w`x`h` BGRA texture filled with one color (`bgra` = [B, G, R, A]).
fn solid_bgra_texture(gpu: &Gpu, w: u32, h: u32, bgra: [u8; 4]) -> ID3D11Texture2D {
    let pixels: Vec<u8> = bgra
        .iter()
        .copied()
        .cycle()
        .take((w * h * 4) as usize)
        .collect();
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: pixels.as_ptr() as *const _,
        SysMemPitch: w * 4,
        SysMemSlicePitch: 0,
    };
    let mut tex = None;
    unsafe {
        gpu.device
            .CreateTexture2D(&desc, Some(&init), Some(&mut tex))
    }
    .unwrap();
    tex.unwrap()
}

fn tex_size(tex: &ID3D11Texture2D) -> (u32, u32) {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { tex.GetDesc(&mut desc) };
    (desc.Width, desc.Height)
}

#[test]
fn encode_decode_solid_color_1080p() {
    let _timing = shared();
    let gpu = Gpu::for_output(0).unwrap();
    let bgra = solid_bgra_texture(&gpu, 1920, 1080, [0, 0, 255, 255]); // red
    let mut conv = Nv12Converter::new(&gpu, 1920, 1080).unwrap();
    let mut enc = Encoder::new(&gpu, 1920, 1080, 60, 20_000).unwrap();
    let mut dec = Decoder::new().unwrap();
    let mut got = None;
    for i in 0..10 {
        if let Some(f) = enc.encode(&conv.convert(&bgra).unwrap(), i == 0).unwrap() {
            if i == 0 {
                assert!(f.keyframe);
            }
            if let Some(n) = dec.decode(&f.data).unwrap() {
                got = Some(n);
            }
        }
    }
    let n = got.expect("decoder produced a frame");
    assert_eq!((n.width, n.height), (1920, 1080));
    let y = n.y[(540 * n.stride + 960) as usize] as i32;
    assert!(
        (y - 63).abs() <= 6,
        "Y of pure red (BT.709 limited) ≈ 63, got {y}"
    );
}

/// Encodes `count` frames of a solid color at `w`x`h` (first one a keyframe) and
/// returns every decoded frame size.
fn feed(gpu: &Gpu, dec: &mut Decoder, w: u32, h: u32, count: u32) -> Vec<(u32, u32)> {
    let bgra = solid_bgra_texture(gpu, w, h, [255, 0, 0, 255]);
    let mut conv = Nv12Converter::new(gpu, w, h).unwrap();
    let mut enc = Encoder::new(gpu, w, h, 60, 8_000).unwrap();
    let mut sizes = Vec::new();
    for i in 0..count {
        if let Some(f) = enc.encode(&conv.convert(&bgra).unwrap(), i == 0).unwrap() {
            if let Some(n) = dec.decode(&f.data).unwrap() {
                assert_eq!(n.y.len(), (n.stride * n.height) as usize);
                assert_eq!(n.uv.len(), (n.stride * n.height / 2) as usize);
                sizes.push((n.width, n.height));
            }
        }
    }
    sizes
}

#[test]
fn decoder_follows_resolution_change() {
    let _timing = shared();
    let gpu = Gpu::for_output(0).unwrap();
    let mut dec = Decoder::new().unwrap();
    let small = feed(&gpu, &mut dec, 1280, 720, 5);
    assert!(!small.is_empty(), "no 720p output");
    assert!(small.iter().all(|&s| s == (1280, 720)), "{small:?}");
    let big = feed(&gpu, &mut dec, 1920, 1080, 5);
    assert!(!big.is_empty(), "no 1080p output after the change");
    assert_eq!(*big.last().unwrap(), (1920, 1080), "{big:?}");
}

#[test]
fn every_encode_call_returns_its_own_frame() {
    let _timing = shared();
    let gpu = Gpu::for_output(0).unwrap();
    let red = solid_bgra_texture(&gpu, 1280, 720, [0, 0, 255, 255]); // Y ≈ 63
    let green = solid_bgra_texture(&gpu, 1280, 720, [0, 255, 0, 255]); // Y ≈ 173
    let mut conv = Nv12Converter::new(&gpu, 1280, 720).unwrap();
    let mut enc = Encoder::new(&gpu, 1280, 720, 60, 8_000).unwrap();
    let mut dec = Decoder::new().unwrap();
    for i in 0..60 {
        let (src, want) = if (i / 3) % 2 == 0 {
            (&red, 63)
        } else {
            (&green, 173)
        };
        let f = enc
            .encode(&conv.convert(src).unwrap(), i == 0)
            .unwrap()
            .unwrap_or_else(|| panic!("call {i} returned no frame"));
        let n = dec
            .decode(&f.data)
            .unwrap()
            .unwrap_or_else(|| panic!("frame {i} did not decode"));
        let y = n.y[(360 * n.stride + 640) as usize] as i32;
        assert!((y - want).abs() <= 8, "call {i}: Y {y}, expected ≈ {want}");
    }
}

#[test]
fn missing_output_costs_one_wait_then_resyncs() {
    let _timing = shared();
    let gpu = Gpu::for_output(0).unwrap();
    let a = solid_bgra_texture(&gpu, 1280, 720, [0, 0, 255, 255]);
    let b = solid_bgra_texture(&gpu, 1280, 720, [0, 255, 0, 255]);
    let mut conv = Nv12Converter::new(&gpu, 1280, 720).unwrap();
    let mut enc = Encoder::new(&gpu, 1280, 720, 60, 8_000).unwrap();
    assert!(enc
        .encode(&conv.convert(&a).unwrap(), true)
        .unwrap()
        .is_some());
    // The MFT "swallowed" a frame: the next call waits once, still returns its frame.
    enc.simulate_missing_output();
    assert!(enc
        .encode(&conv.convert(&b).unwrap(), false)
        .unwrap()
        .is_some());
    // ...and later calls no longer wait OUTPUT_WAIT (40 ms).
    for i in 0..10 {
        let src = if i % 2 == 0 { &a } else { &b };
        let nv12 = conv.convert(src).unwrap();
        let t = Instant::now();
        assert!(enc.encode(&nv12, false).unwrap().is_some(), "call {i}");
        let took = t.elapsed();
        assert!(
            took < Duration::from_millis(30),
            "call {i} took {took:?}: counters did not resync"
        );
    }
}

#[test]
fn poll_returns_none_when_idle() {
    let _timing = shared();
    let gpu = Gpu::for_output(0).unwrap();
    let a = solid_bgra_texture(&gpu, 1280, 720, [0, 0, 255, 255]);
    let mut conv = Nv12Converter::new(&gpu, 1280, 720).unwrap();
    let mut enc = Encoder::new(&gpu, 1280, 720, 60, 8_000).unwrap();
    let t = Instant::now();
    assert!(enc.poll().unwrap().is_none(), "fresh encoder");
    for _ in 0..3 {
        assert!(enc
            .encode(&conv.convert(&a).unwrap(), false)
            .unwrap()
            .is_some());
        std::thread::sleep(Duration::from_millis(10));
        assert!(
            enc.poll().unwrap().is_none(),
            "everything was already returned"
        );
    }
    let mut sw = Encoder::new_software(&gpu, 1280, 720, 60, 8_000).unwrap();
    assert!(sw.poll().unwrap().is_none());
    assert!(t.elapsed() < Duration::from_secs(2), "poll must not block");
}

#[test]
fn encoder_reports_hardware_on_this_pc() {
    let _timing = shared();
    // RTX 3070 Ti: NVENC through the MF hardware H.264 MFT.
    assert!(
        Encoder::new(&Gpu::for_output(0).unwrap(), 1920, 1080, 60, 20_000)
            .unwrap()
            .is_hardware()
    );
}

#[test]
fn dropped_encoders_release_their_hardware_session() {
    let _timing = shared();
    // GeForce NVENC allows only a few concurrent sessions: a leaked MFT (e.g. kept
    // alive by a pending BeginGetEvent) would push later encoders to software.
    let gpu = Gpu::for_output(0).unwrap();
    let bgra = solid_bgra_texture(&gpu, 640, 360, [0, 0, 255, 255]);
    let mut conv = Nv12Converter::new(&gpu, 640, 360).unwrap();
    for i in 0..16 {
        let mut enc = Encoder::new(&gpu, 640, 360, 60, 2_000).unwrap();
        assert!(enc.is_hardware(), "encoder {i} fell back to software");
        enc.encode(&conv.convert(&bgra).unwrap(), true).unwrap();
    }
}

#[test]
fn software_encoder_fallback_roundtrips() {
    let _timing = shared();
    let gpu = Gpu::for_output(0).unwrap();
    let bgra = solid_bgra_texture(&gpu, 1280, 720, [0, 0, 255, 255]);
    let mut conv = Nv12Converter::new(&gpu, 1280, 720).unwrap();
    let mut enc = Encoder::new_software(&gpu, 1280, 720, 60, 8_000).unwrap();
    assert!(!enc.is_hardware());
    let mut dec = Decoder::new().unwrap();
    let mut got = None;
    for i in 0..10 {
        if let Some(f) = enc.encode(&conv.convert(&bgra).unwrap(), i == 0).unwrap() {
            if let Some(n) = dec.decode(&f.data).unwrap() {
                got = Some(n);
            }
        }
    }
    let n = got.expect("decoder produced a frame");
    assert_eq!((n.width, n.height), (1280, 720));
    let y = n.y[(360 * n.stride + 640) as usize] as i32;
    assert!((y - 63).abs() <= 6, "got {y}");
}

#[test]
fn forced_keyframe_is_flagged() {
    let _timing = shared();
    let gpu = Gpu::for_output(0).unwrap();
    let a = solid_bgra_texture(&gpu, 1280, 720, [0, 0, 255, 255]);
    let b = solid_bgra_texture(&gpu, 1280, 720, [0, 255, 0, 255]);
    let mut conv = Nv12Converter::new(&gpu, 1280, 720).unwrap();
    let mut enc = Encoder::new(&gpu, 1280, 720, 60, 8_000).unwrap();
    let mut frames = Vec::new();
    for i in 0..320 {
        let src = if i % 2 == 0 { &a } else { &b };
        let f = enc
            .encode(&conv.convert(src).unwrap(), i == 0 || i == 130)
            .unwrap()
            .unwrap_or_else(|| panic!("call {i} did not return its frame"));
        frames.push(f);
    }
    let keys: Vec<usize> = frames
        .iter()
        .enumerate()
        .filter(|(_, f)| f.keyframe)
        .map(|(i, _)| i)
        .collect();
    // GOP is infinite and each call returns its own frame: keyframes exactly where
    // requested, none in the 190 frames (>3 s at 60 fps) after the second.
    assert_eq!(keys, [0, 130]);
    // Keyframes are self-contained: SPS first, profile_idc 100 = High.
    let sps = sps_profile(&frames[0].data).expect("keyframe carries an SPS");
    assert_eq!(sps, 100, "profile_idc");
    // No B-frames.
    for (i, f) in frames.iter().enumerate() {
        let t = first_slice_type(&f.data).expect("frame has a slice");
        assert!(t % 5 != 1, "frame {i} is a B slice (slice_type {t})");
    }
}

/// slice_type of the first coded slice (NAL 1 or 5) in an Annex B stream.
fn first_slice_type(data: &[u8]) -> Option<u32> {
    let pos = data
        .windows(4)
        .position(|w| w[..3] == [0, 0, 1] && matches!(w[3] & 0x1f, 1 | 5))?;
    let bits = &data[pos + 4..];
    let mut at = 0usize;
    let mut bit = || -> Option<u32> {
        let b = (bits.get(at / 8)? >> (7 - at % 8)) & 1;
        at += 1;
        Some(b as u32)
    };
    let mut ue = || -> Option<u32> {
        let mut zeros = 0;
        while bit()? == 0 {
            zeros += 1;
        }
        let mut v = 0;
        for _ in 0..zeros {
            v = (v << 1) | bit()?;
        }
        Some((1 << zeros) - 1 + v)
    };
    let _first_mb = ue()?;
    ue()
}

/// profile_idc of the first SPS NAL unit in an Annex B stream.
fn sps_profile(data: &[u8]) -> Option<u8> {
    data.windows(5)
        .find(|w| w[..3] == [0, 0, 1] && w[3] & 0x1f == 7)
        .map(|w| w[4])
}

#[test]
#[ignore = "needs the real interactive desktop"]
fn capture_returns_frame_of_desktop_size() {
    let _timing = shared();
    let _turn = DESKTOP.lock().unwrap_or_else(|e| e.into_inner());
    let gpu = Gpu::for_output(0).unwrap();
    let mut cap = Capturer::new(&gpu, 0).unwrap();
    let (w, h) = cap.size();
    assert!(w >= 640 && h >= 480, "{w}x{h}");
    let start = Instant::now();
    let tex = loop {
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "no frame within 1 s"
        );
        match cap.next_frame(100).unwrap() {
            CaptureResult::Frame(t) => break t,
            CaptureResult::NoChange => {}
            CaptureResult::Recreated { .. } => {}
        }
    };
    assert_eq!(tex_size(&tex), cap.size());
}

#[test]
#[ignore = "needs the real interactive desktop"]
fn capture_recovers_after_access_lost() {
    let _timing = shared();
    let _turn = DESKTOP.lock().unwrap_or_else(|e| e.into_inner());
    let gpu = Gpu::for_output(0).unwrap();
    let mut cap = Capturer::new(&gpu, 0).unwrap();
    let size = cap.size();
    cap.simulate_access_lost();
    let start = Instant::now();
    let mut recreated = false;
    let tex = loop {
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "no frame after recreate"
        );
        match cap.next_frame(100).unwrap() {
            CaptureResult::Recreated { width, height } => {
                assert_eq!((width, height), size);
                recreated = true;
            }
            CaptureResult::Frame(t) => {
                assert!(recreated, "Frame before Recreated");
                break t;
            }
            CaptureResult::NoChange => {}
        }
    };
    assert_eq!(tex_size(&tex), size);
}

#[test]
fn software_decoder_follows_resolution_change() {
    let _timing = shared();
    let gpu = Gpu::for_output(0).unwrap();
    let mut dec = Decoder::new_software().unwrap();
    assert!(!dec.is_hardware());
    assert!(feed(&gpu, &mut dec, 1280, 720, 3).contains(&(1280, 720)));
    assert_eq!(
        feed(&gpu, &mut dec, 1920, 1080, 3).last(),
        Some(&(1920, 1080))
    );
}

#[test]
fn decoder_uses_dxva_on_this_pc() {
    let _timing = shared();
    assert!(Decoder::new().unwrap().is_hardware());
}

#[test]
fn encode_latency_under_8ms_1080p() {
    let _timing = TIMING.write().unwrap_or_else(|e| e.into_inner());
    let gpu = Gpu::for_output(0).unwrap();
    let a = solid_bgra_texture(&gpu, 1920, 1080, [0, 0, 255, 255]);
    let b = solid_bgra_texture(&gpu, 1920, 1080, [255, 255, 0, 255]);
    let mut conv = Nv12Converter::new(&gpu, 1920, 1080).unwrap();
    let mut enc = Encoder::new(&gpu, 1920, 1080, 60, 20_000).unwrap();
    enc.encode(&conv.convert(&a).unwrap(), true).unwrap();
    let mut total = Duration::ZERO;
    let mut outputs = 0;
    for i in 0..30 {
        let nv12 = conv.convert(if i % 2 == 0 { &b } else { &a }).unwrap();
        let t = Instant::now();
        if enc.encode(&nv12, false).unwrap().is_some() {
            outputs += 1;
        }
        total += t.elapsed();
    }
    let avg = total / 30;
    eprintln!("average encode {avg:?}, {outputs}/30 calls returned a frame");
    assert_eq!(
        outputs, 30,
        "encoder lags: only {outputs}/30 calls returned their frame"
    );
    assert!(avg < Duration::from_millis(8), "average encode {avg:?}");
}
