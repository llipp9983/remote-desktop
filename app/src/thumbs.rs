//! Small pictures of each computer's screen, for the list of computers: made
//! from the viewer's latest frame every so often, kept as
//! `<data dir>/thumbs/<device id>.png`.
use media::Nv12Frame;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Width of a stored picture (the list shows it at about 96 px).
pub const WIDTH: u32 = 240;

pub fn path(dir: &Path, id: Uuid) -> PathBuf {
    dir.join("thumbs").join(format!("{id}.png"))
}

/// `frame` shrunk to `WIDTH` wide (same shape), RGBA. `None` for an empty frame.
pub fn shrink(f: &Nv12Frame) -> Option<(u32, u32, Vec<u8>)> {
    if f.width < 2 || f.height < 2 {
        return None;
    }
    let w = WIDTH.min(f.width);
    let h = ((f.height as u64 * w as u64 / f.width as u64) as u32).max(1);
    let stride = f.stride as usize;
    let mut out = Vec::with_capacity((w * h * 4) as usize);
    for oy in 0..h {
        let sy = (oy as u64 * f.height as u64 / h as u64) as usize;
        for ox in 0..w {
            let sx = (ox as u64 * f.width as u64 / w as u64) as usize;
            let y = *f.y.get(sy * stride + sx)?;
            let c = (sy / 2) * stride + (sx & !1);
            let (u, v) = (*f.uv.get(c)?, *f.uv.get(c + 1)?);
            let [r, g, b] = crate::render::nv12_to_rgb(y, u, v);
            out.extend_from_slice(&[r, g, b, 255]);
        }
    }
    Some((w, h, out))
}

/// Writes the picture of `id`'s screen (best effort, via a temporary file).
pub fn save(dir: &Path, id: Uuid, f: &Nv12Frame) {
    let Some((w, h, rgba)) = shrink(f) else { return };
    let path = path(dir, id);
    let _ = std::fs::create_dir_all(path.parent().unwrap());
    let tmp = path.with_extension("png.new");
    let ok = (|| -> Result<(), png::EncodingError> {
        let file = std::io::BufWriter::new(std::fs::File::create(&tmp)?);
        let mut enc = png::Encoder::new(file, w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header()?.write_image_data(&rgba)?;
        Ok(())
    })();
    if ok.is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// The stored picture of `id`'s screen: (width, height, RGBA).
pub fn load(dir: &Path, id: Uuid) -> Option<(u32, u32, Vec<u8>)> {
    let file = std::fs::File::open(path(dir, id)).ok()?;
    let mut dec = png::Decoder::new(std::io::BufReader::new(file));
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
    let mut reader = dec.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    if info.color_type != png::ColorType::Rgba || info.bit_depth != png::BitDepth::Eight {
        return None;
    }
    buf.truncate(info.buffer_size());
    Some((info.width, info.height, buf))
}

pub fn remove(dir: &Path, id: Uuid) {
    let _ = std::fs::remove_file(path(dir, id));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(w: u32, h: u32, y: u8) -> Nv12Frame {
        let stride = w + 32; // padded rows, as decoders give them
        Nv12Frame { width: w, height: h, stride, y: vec![y; (stride * h) as usize], uv: vec![128; (stride * h / 2) as usize] }
    }

    #[test]
    fn a_frame_shrinks_to_the_stored_width_keeping_its_shape() {
        let (w, h, px) = shrink(&frame(1920, 1080, 235)).unwrap();
        assert_eq!((w, h), (240, 135));
        assert_eq!(px.len(), (240 * 135 * 4) as usize);
        assert_eq!(&px[..4], &[255, 255, 255, 255]); // limited-range white
    }

    #[test]
    fn a_small_frame_is_not_enlarged() {
        let (w, h, _) = shrink(&frame(100, 60, 16)).unwrap();
        assert_eq!((w, h), (100, 60));
    }

    #[test]
    fn a_saved_picture_loads_back() {
        let d = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4();
        assert!(load(d.path(), id).is_none());
        save(d.path(), id, &frame(640, 360, 16));
        let (w, h, px) = load(d.path(), id).unwrap();
        assert_eq!((w, h), (240, 135));
        assert!(px[..3].iter().all(|&c| c <= 2) && px[3] == 255); // black
        remove(d.path(), id);
        assert!(load(d.path(), id).is_none());
    }
}
