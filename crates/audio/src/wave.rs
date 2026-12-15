//! Device mix formats and their conversion to 16-bit stereo.
use windows::Win32::Media::Audio::WAVEFORMATEX;

/// One sample's encoding in a device's mix format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleFormat {
    F32,
    I16,
    I24,
    I32,
}

impl SampleFormat {
    pub fn bytes(self) -> usize {
        match self {
            SampleFormat::F32 | SampleFormat::I32 => 4,
            SampleFormat::I16 => 2,
            SampleFormat::I24 => 3,
        }
    }

    /// One sample at the start of `b`, scaled to i16.
    fn read(self, b: &[u8]) -> i16 {
        match self {
            SampleFormat::F32 => {
                let f = f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                (f.clamp(-1.0, 1.0) * 32767.0).round() as i16
            }
            SampleFormat::I16 => i16::from_le_bytes([b[0], b[1]]),
            SampleFormat::I24 => i16::from_le_bytes([b[1], b[2]]),
            SampleFormat::I32 => i16::from_le_bytes([b[2], b[3]]),
        }
    }
}

/// What a `WAVEFORMATEX` (possibly `WAVEFORMATEXTENSIBLE`) describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MixFormat {
    pub rate: u32,
    pub channels: u16,
    pub sample: SampleFormat,
}

const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

/// Reads a mix format; `None` for one this crate cannot convert.
///
/// # Safety
/// `f` points to a valid `WAVEFORMATEX`, followed by the extensible part when
/// its tag says so (as `GetMixFormat` returns).
pub(crate) unsafe fn mix_format(f: *const WAVEFORMATEX) -> Option<MixFormat> {
    let b = std::slice::from_raw_parts(f as *const u8, 18);
    let u16_at = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]);
    let tag = u16_at(0);
    let channels = u16_at(2);
    let rate = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
    let bits = u16_at(14);
    let cb = u16_at(16);
    // WAVEFORMATEXTENSIBLE: SubFormat (a GUID) at byte 24; its first field
    // is the WAVE_FORMAT_* tag.
    let kind = if tag == WAVE_FORMAT_EXTENSIBLE && cb >= 22 {
        let e = std::slice::from_raw_parts(f as *const u8, 40);
        u32::from_le_bytes([e[24], e[25], e[26], e[27]]) as u16
    } else {
        tag
    };
    let sample = match (kind, bits) {
        (WAVE_FORMAT_IEEE_FLOAT, 32) => SampleFormat::F32,
        (WAVE_FORMAT_PCM, 16) => SampleFormat::I16,
        (WAVE_FORMAT_PCM, 24) => SampleFormat::I24,
        (WAVE_FORMAT_PCM, 32) => SampleFormat::I32,
        _ => return None,
    };
    (channels > 0 && rate > 0).then_some(MixFormat { rate, channels, sample })
}

/// Interleaved frames of `channels` channels in `sample` encoding -> 16-bit
/// stereo (mono doubled; beyond two channels, front left/right kept).
pub fn to_s16_stereo(data: &[u8], sample: SampleFormat, channels: u16, out: &mut Vec<i16>) {
    let n = sample.bytes();
    let frame = n * channels as usize;
    if frame == 0 {
        return;
    }
    for f in data.chunks_exact(frame) {
        let l = sample.read(f);
        let r = if channels > 1 { sample.read(&f[n..]) } else { l };
        out.push(l);
        out.push(r);
    }
}

/// A `WAVEFORMATEX` for 16-bit PCM.
pub(crate) fn pcm16(rate: u32, channels: u16) -> WAVEFORMATEX {
    let align = channels * 2;
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM,
        nChannels: channels,
        nSamplesPerSec: rate,
        nAvgBytesPerSec: rate * align as u32,
        nBlockAlign: align,
        wBitsPerSample: 16,
        cbSize: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float_stereo_becomes_s16() {
        let mut d = Vec::new();
        for f in [1.0f32, -1.0, 0.5, 2.0] {
            d.extend_from_slice(&f.to_le_bytes());
        }
        let mut out = Vec::new();
        to_s16_stereo(&d, SampleFormat::F32, 2, &mut out);
        assert_eq!(out, vec![32767, -32767, 16384, 32767]);
    }

    #[test]
    fn surround_keeps_front_left_right_and_mono_is_doubled() {
        let d: Vec<u8> = [1i16, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12].iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut out = Vec::new();
        to_s16_stereo(&d, SampleFormat::I16, 6, &mut out);
        assert_eq!(out, vec![1, 2, 7, 8]);
        out.clear();
        to_s16_stereo(&5i16.to_le_bytes(), SampleFormat::I16, 1, &mut out);
        assert_eq!(out, vec![5, 5]);
    }

    #[test]
    fn extensible_float_is_recognised() {
        let mut b = [0u8; 40];
        b[0..2].copy_from_slice(&WAVE_FORMAT_EXTENSIBLE.to_le_bytes());
        b[2..4].copy_from_slice(&2u16.to_le_bytes());
        b[4..8].copy_from_slice(&48000u32.to_le_bytes());
        b[14..16].copy_from_slice(&32u16.to_le_bytes());
        b[16..18].copy_from_slice(&22u16.to_le_bytes());
        b[24..28].copy_from_slice(&3u32.to_le_bytes());
        let f = unsafe { mix_format(b.as_ptr() as *const WAVEFORMATEX) };
        assert_eq!(f, Some(MixFormat { rate: 48000, channels: 2, sample: SampleFormat::F32 }));
    }
}
