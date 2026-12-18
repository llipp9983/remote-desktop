//! Clipboard pictures: `CF_DIB` (a `BITMAPINFOHEADER` and its pixels) to PNG
//! and back. Pictures travel between the PCs as PNG; programs that paste
//! pictures read `CF_DIB` (or the `CF_BITMAP` Windows makes from it) or the
//! registered `PNG` format.

/// `BITMAPINFOHEADER` size.
const HEADER: usize = 40;
const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;
/// Widest or tallest picture taken (also bounds the memory a header can ask for).
const MAX_SIDE: u32 = 32_768;

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn i32_at(b: &[u8], at: usize) -> Option<i32> {
    u32_at(b, at).map(|v| v as i32)
}

/// The PNG of a `CF_DIB` block: 24- and 32-bit pictures only (screenshots,
/// browsers and image editors use those); `None` for anything else.
pub(crate) fn dib_to_png(dib: &[u8]) -> Option<Vec<u8>> {
    let size = u32_at(dib, 0)? as usize;
    if size < HEADER {
        return None;
    }
    let width = i32_at(dib, 4)?;
    let height = i32_at(dib, 8)?;
    let bits = u16::from_le_bytes(dib.get(14..16)?.try_into().ok()?);
    let compression = u32_at(dib, 16)?;
    let colors = u32_at(dib, 32)? as usize;
    if width <= 0 || height == 0 || width as u32 > MAX_SIDE || height.unsigned_abs() > MAX_SIDE {
        return None;
    }
    if !matches!(bits, 24 | 32) || !(compression == BI_RGB || compression == BI_BITFIELDS && bits == 32) {
        return None;
    }
    // Three colour masks follow a plain header with BI_BITFIELDS; the masks
    // Windows uses for 32-bit pictures are the BGRA order read below.
    let masks = if compression == BI_BITFIELDS && size == HEADER { 12 } else { 0 };
    let start = size + masks + colors * 4;
    let (w, h) = (width as usize, height.unsigned_abs() as usize);
    let bpp = bits as usize / 8;
    let stride = (w * bpp).div_ceil(4) * 4;
    let pixels = dib.get(start..start.checked_add(stride.checked_mul(h)?)?)?;
    let mut rgba = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        // Positive height: the rows are stored bottom-up.
        let row = if height > 0 { h - 1 - y } else { y };
        for px in pixels[row * stride..][..w * bpp].chunks_exact(bpp) {
            rgba.extend_from_slice(&[px[2], px[1], px[0], if bpp == 4 { px[3] } else { 255 }]);
        }
    }
    // Most programs leave the 4th byte of 32-bit pictures at 0: that is not
    // a see-through picture.
    if bpp == 4 && rgba.as_chunks::<4>().0.iter().all(|p| p[3] == 0) {
        rgba.as_chunks_mut::<4>().0.iter_mut().for_each(|p| p[3] = 255);
    }
    encode_png(w as u32, h as u32, &rgba)
}

fn encode_png(w: u32, h: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::Fast);
    let mut writer = enc.write_header().ok()?;
    writer.write_image_data(rgba).ok()?;
    writer.finish().ok()?;
    Some(out)
}

/// The width and height of a PNG, read from its header.
fn png_size(png: &[u8]) -> Option<(u32, u32)> {
    if png.get(..8)? != b"\x89PNG\r\n\x1a\n" || png.get(12..16)? != b"IHDR" {
        return None;
    }
    Some((u32::from_be_bytes(png.get(16..20)?.try_into().ok()?), u32::from_be_bytes(png.get(20..24)?.try_into().ok()?)))
}

/// A `CF_DIB` block (32-bit, bottom-up, `BI_RGB`) of a PNG.
pub(crate) fn png_to_dib(png_bytes: &[u8]) -> Option<Vec<u8>> {
    let (w, h) = png_size(png_bytes)?;
    if w == 0 || h == 0 || w > MAX_SIDE || h > MAX_SIDE {
        return None;
    }
    let mut dec = png::Decoder::new(std::io::Cursor::new(png_bytes));
    dec.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = dec.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    let (w, h) = (info.width as usize, info.height as usize);
    let channels = match info.color_type {
        png::ColorType::Rgba => 4,
        png::ColorType::Rgb => 3,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Grayscale => 1,
        png::ColorType::Indexed => return None,
    };
    let mut dib = Vec::with_capacity(HEADER + w * h * 4);
    dib.extend_from_slice(&(HEADER as u32).to_le_bytes());
    dib.extend_from_slice(&(w as i32).to_le_bytes());
    dib.extend_from_slice(&(h as i32).to_le_bytes());
    dib.extend_from_slice(&1u16.to_le_bytes()); // planes
    dib.extend_from_slice(&32u16.to_le_bytes());
    dib.extend_from_slice(&BI_RGB.to_le_bytes());
    dib.extend_from_slice(&((w * h * 4) as u32).to_le_bytes());
    dib.extend_from_slice(&[0u8; 16]); // resolution, colours
    for y in (0..h).rev() {
        for px in buf[y * info.line_size..][..w * channels].chunks_exact(channels) {
            let (r, g, b, a) = match channels {
                4 => (px[0], px[1], px[2], px[3]),
                3 => (px[0], px[1], px[2], 255),
                2 => (px[0], px[0], px[0], px[1]),
                _ => (px[0], px[0], px[0], 255),
            };
            dib.extend_from_slice(&[b, g, r, a]);
        }
    }
    Some(dib)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 2x2 24-bit bottom-up DIB: red, green on top; blue, white below.
    fn dib24() -> Vec<u8> {
        let mut d = Vec::new();
        d.extend_from_slice(&40u32.to_le_bytes());
        d.extend_from_slice(&2i32.to_le_bytes());
        d.extend_from_slice(&2i32.to_le_bytes());
        d.extend_from_slice(&1u16.to_le_bytes());
        d.extend_from_slice(&24u16.to_le_bytes());
        d.extend_from_slice(&[0u8; 24]);
        // Bottom row first, BGR, padded to 8 bytes.
        d.extend_from_slice(&[255, 0, 0, 255, 255, 255, 0, 0]);
        d.extend_from_slice(&[0, 0, 255, 0, 255, 0, 0, 0]);
        d
    }

    fn pixels(png_bytes: &[u8]) -> Vec<u8> {
        let mut r = png::Decoder::new(std::io::Cursor::new(png_bytes)).read_info().unwrap();
        let mut buf = vec![0; r.output_buffer_size().unwrap()];
        let n = r.next_frame(&mut buf).unwrap().buffer_size();
        buf.truncate(n);
        buf
    }

    #[test]
    fn a_24_bit_picture_becomes_a_png_the_right_way_up() {
        let png = dib_to_png(&dib24()).unwrap();
        assert_eq!(png_size(&png), Some((2, 2)));
        assert_eq!(
            pixels(&png),
            [255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255]
        );
    }

    #[test]
    fn a_png_comes_back_as_the_same_picture() {
        let png = dib_to_png(&dib24()).unwrap();
        let dib = png_to_dib(&png).unwrap();
        assert_eq!(u32_at(&dib, 0), Some(40));
        assert_eq!(dib.len(), 40 + 16);
        // And back again: the same pixels.
        assert_eq!(pixels(&dib_to_png(&dib).unwrap()), pixels(&png));
    }

    #[test]
    fn a_32_bit_picture_with_no_alpha_is_opaque() {
        let mut d = Vec::new();
        d.extend_from_slice(&40u32.to_le_bytes());
        d.extend_from_slice(&1i32.to_le_bytes());
        d.extend_from_slice(&(-1i32).to_le_bytes()); // top-down
        d.extend_from_slice(&1u16.to_le_bytes());
        d.extend_from_slice(&32u16.to_le_bytes());
        d.extend_from_slice(&BI_BITFIELDS.to_le_bytes());
        d.extend_from_slice(&[0u8; 20]);
        d.extend_from_slice(&[0, 0, 0xFF, 0, 0, 0xFF, 0, 0, 0xFF, 0, 0, 0]); // masks
        d.extend_from_slice(&[10, 20, 30, 0]);
        assert_eq!(pixels(&dib_to_png(&d).unwrap()), [30, 20, 10, 255]);
    }

    #[test]
    fn broken_or_unsupported_pictures_are_skipped() {
        assert_eq!(dib_to_png(&[]), None);
        let mut short = dib24();
        short.truncate(50);
        assert_eq!(dib_to_png(&short), None, "pixels missing");
        let mut eight_bit = dib24();
        eight_bit[14] = 8;
        assert_eq!(dib_to_png(&eight_bit), None);
        let mut huge = dib24();
        huge[4..8].copy_from_slice(&100_000i32.to_le_bytes());
        assert_eq!(dib_to_png(&huge), None);
        assert_eq!(png_to_dib(b"not a png"), None);
    }
}
