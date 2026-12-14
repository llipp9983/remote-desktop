#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

pub fn abs_to_sendinput(x: u16, y: u16, monitor: Rect, virtual_desk: Rect) -> (i32, i32) {
    let conv = |v: u16, mon_origin: i32, mon_len: i32, vd_origin: i32, vd_len: i32| -> i32 {
        if vd_len <= 0 {
            return 0;
        }
        let num = (mon_origin as i64 - vd_origin as i64) * 65535 + v as i64 * mon_len as i64;
        (num / vd_len as i64).clamp(0, 65535) as i32
    };
    (
        conv(x, monitor.x, monitor.w, virtual_desk.x, virtual_desk.w),
        conv(y, monitor.y, monitor.h, virtual_desk.y, virtual_desk.h),
    )
}

pub fn view_to_abs(px: f32, py: f32, image: (f32, f32, f32, f32)) -> Option<(u16, u16)> {
    let (ix, iy, iw, ih) = image;
    if iw <= 0.0 || ih <= 0.0 {
        return None;
    }
    let nx = (px - ix) / iw;
    let ny = (py - iy) / ih;
    if !(0.0..=1.0).contains(&nx) || !(0.0..=1.0).contains(&ny) {
        return None;
    }
    Some(((nx * 65535.0).round() as u16, (ny * 65535.0).round() as u16))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abs_maps_primary_monitor_corners() {
        let mon = Rect { x: 0, y: 0, w: 1920, h: 1080 };
        let vd = Rect { x: 0, y: 0, w: 3840, h: 1080 };
        assert_eq!(abs_to_sendinput(0, 0, mon, vd), (0, 0));
        assert_eq!(abs_to_sendinput(65535, 65535, mon, vd), (32767, 65535));
    }

    #[test]
    fn abs_maps_monitor_left_of_primary() {
        let mon = Rect { x: -1920, y: 0, w: 1920, h: 1080 };
        let vd = Rect { x: -1920, y: 0, w: 3840, h: 1080 };
        assert_eq!(abs_to_sendinput(0, 0, mon, vd), (0, 0));
        assert_eq!(abs_to_sendinput(65535, 65535, mon, vd), (32767, 65535));
        // Primary monitor (right of it) starts at the middle of the virtual desk.
        let prim = Rect { x: 0, y: 0, w: 1920, h: 1080 };
        assert_eq!(abs_to_sendinput(0, 0, prim, vd), (32767, 0));
    }

    #[test]
    fn view_to_abs_letterboxed() {
        let img = (40.0, 22.5, 1920.0, 1080.0);
        assert_eq!(view_to_abs(40.0, 22.5, img), Some((0, 0)));
        assert_eq!(view_to_abs(10.0, 10.0, img), None);
        assert_eq!(view_to_abs(1960.0, 1102.5, img), Some((65535, 65535)));
        assert_eq!(view_to_abs(1961.0, 500.0, img), None);
    }
}
