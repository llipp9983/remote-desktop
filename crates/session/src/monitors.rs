//! The host's monitor list as the viewer sees it: screen order, labels, and the
//! timing rules of monitor switching.
use media::DisplayInfo;
use proto::MonitorInfo;
use std::time::Duration;

/// How often the host re-reads its monitor list (hot-plug, resolution change) and
/// pushes it again when it changed.
pub const MONITOR_POLL: Duration = Duration::from_secs(2);
/// `SelectMonitor` requests closer together than this are ignored.
pub const SELECT_INTERVAL: Duration = Duration::from_millis(300);

/// The displays in screen order: left to right, equal `x` top to bottom. The
/// primary display is the one whose desktop rectangle starts at (0, 0). (The
/// "1, 2" numbers of Windows' display settings cannot be read reliably through
/// DXGI; the physical arrangement is the more intuitive order anyway.)
pub fn order(displays: &[DisplayInfo]) -> Vec<MonitorInfo> {
    let mut sorted: Vec<&DisplayInfo> = displays.iter().collect();
    sorted.sort_by_key(|d| (d.x, d.y));
    sorted
        .into_iter()
        .map(|d| MonitorInfo {
            device: d.device.clone(),
            width: d.width,
            height: d.height,
            primary: d.x == 0 && d.y == 0,
        })
        .collect()
}

/// Button label of `list[i]`: "모니터 {i+1}", plus " (주)" for the primary.
pub fn label(list: &[MonitorInfo], i: usize) -> String {
    if list.get(i).is_some_and(|m| m.primary) {
        format!("모니터 {} (주)", i + 1)
    } else {
        format!("모니터 {}", i + 1)
    }
}

/// The primary monitor's device in `list` (`None` if none starts at (0, 0)).
pub fn primary(list: &[MonitorInfo]) -> Option<&str> {
    list.iter().find(|m| m.primary).map(|m| m.device.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use media::DisplayInfo;

    fn d(index: u32, device: &str, x: i32, y: i32, width: u32, height: u32) -> DisplayInfo {
        DisplayInfo { index, device: device.into(), x, y, width, height }
    }

    #[test]
    fn ordered_left_to_right_primary_marked() {
        let displays = [
            d(0, r"\\.\DISPLAY1", 0, 0, 2560, 1440),
            d(1, r"\\.\DISPLAY2", -1920, 0, 1920, 1080),
            d(2, r"\\.\DISPLAY3", 2560, -200, 1920, 1080),
        ];
        let m = order(&displays);
        assert_eq!(
            m.iter().map(|x| x.device.as_str()).collect::<Vec<_>>(),
            [r"\\.\DISPLAY2", r"\\.\DISPLAY1", r"\\.\DISPLAY3"]
        );
        assert_eq!(label(&m, 0), "모니터 1");
        assert_eq!(label(&m, 1), "모니터 2 (주)");
        assert_eq!(label(&m, 2), "모니터 3");
        assert_eq!((m[1].width, m[1].height, m[1].primary), (2560, 1440, true));
        assert!(!m[0].primary && !m[2].primary);
    }

    #[test]
    fn same_x_ordered_top_to_bottom() {
        let displays = [d(0, "lower", 0, 1080, 1920, 1080), d(1, "upper", 0, -1080, 1920, 1080)];
        let m = order(&displays);
        assert_eq!(m[0].device, "upper");
        assert_eq!(m[1].device, "lower");
        assert!(m.iter().all(|x| !x.primary));
    }

    #[test]
    fn intervals_match_plan() {
        assert_eq!(MONITOR_POLL, std::time::Duration::from_secs(2));
        assert_eq!(SELECT_INTERVAL, std::time::Duration::from_millis(300));
    }
}
