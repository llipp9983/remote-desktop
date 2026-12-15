//! Checking names a peer sent before they reach the disk.

use std::fmt;
use std::path::PathBuf;

use crate::Limits;

/// Why a peer-sent relative path was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameError {
    Empty,
    Absolute,
    DotDot,
    BadChar,
    Reserved,
    TrailingDotSpace,
    TooLong,
    TooDeep,
}

impl fmt::Display for NameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            NameError::Empty => "empty name or path component",
            NameError::Absolute => "absolute path",
            NameError::DotDot => "'.' or '..' component",
            NameError::BadChar => "character not allowed in a file name",
            NameError::Reserved => "reserved device name",
            NameError::TrailingDotSpace => "component ends with '.' or space",
            NameError::TooLong => "name or path too long",
            NameError::TooDeep => "path too deep",
        })
    }
}

impl std::error::Error for NameError {}

/// Device names Windows reserves in every folder, with or without an extension.
const RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1",
    "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9", "COM¹", "COM²", "COM³", "LPT¹", "LPT²", "LPT³",
    "CONIN$", "CONOUT$",
];

/// Most UTF-16 units in one path component (the NTFS name limit).
const MAX_COMPONENT_UNITS: usize = 255;

/// Turns a peer-sent `'/'`-separated relative path into a local relative
/// path, or refuses it. Only paths that passed here may reach the disk.
pub fn safe_rel_path(wire: &str, limits: &Limits) -> Result<PathBuf, NameError> {
    if wire.is_empty() {
        return Err(NameError::Empty);
    }
    if wire.starts_with('/') {
        return Err(NameError::Absolute);
    }
    if wire.chars().count() > limits.max_path_chars {
        return Err(NameError::TooLong);
    }
    let mut out = PathBuf::new();
    for (depth, part) in wire.split('/').enumerate() {
        if depth >= limits.max_depth {
            return Err(NameError::TooDeep);
        }
        check_component(part)?;
        out.push(part);
    }
    Ok(out)
}

/// Characters refused in names: Windows-invalid ones, C0 and C1 controls,
/// and bidi controls (which can disguise a name, e.g. "fdp.exe" shown as "exe.pdf").
fn bad_char(c: char) -> bool {
    matches!(c, '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*')
        || (c as u32) < 0x20
        || ('\u{80}'..='\u{9f}').contains(&c)
        || ('\u{202a}'..='\u{202e}').contains(&c)
        || ('\u{2066}'..='\u{2069}').contains(&c)
        || c == '\u{200e}'
        || c == '\u{200f}'
        || c == '\u{061c}'
}

fn check_component(part: &str) -> Result<(), NameError> {
    if part.is_empty() {
        return Err(NameError::Empty);
    }
    if part == "." || part == ".." {
        return Err(NameError::DotDot);
    }
    if part.chars().any(bad_char) {
        return Err(NameError::BadChar);
    }
    if part.ends_with('.') || part.ends_with(' ') {
        return Err(NameError::TrailingDotSpace);
    }
    // "nul.tar.gz" is still NUL: the device name is everything before the
    // first dot (Windows also ignores spaces before that dot).
    let stem = part.split('.').next().unwrap_or(part).trim_end_matches(' ');
    if RESERVED.iter().any(|r| r.eq_ignore_ascii_case(stem)) {
        return Err(NameError::Reserved);
    }
    if part.encode_utf16().count() > MAX_COMPONENT_UNITS {
        return Err(NameError::TooLong);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unsafe_names() {
        let l = Limits::default();
        for bad in [
            "", "/a", "a//b", "..", "a/../b", "./a", "C:/x", "a:b", "a\\b", "a/b.", "a/b ", "CON",
            "con.txt", "x/LPT9.log", "COM¹", "nul.tar.gz", "a\u{1}b", "a|b", "a?b", "CONOUT$",
        ] {
            assert!(safe_rel_path(bad, &l).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn rejection_reasons() {
        let l = Limits::default();
        assert_eq!(safe_rel_path("", &l), Err(NameError::Empty));
        assert_eq!(safe_rel_path("a/", &l), Err(NameError::Empty));
        assert_eq!(safe_rel_path("/a", &l), Err(NameError::Absolute));
        assert_eq!(safe_rel_path("a/../b", &l), Err(NameError::DotDot));
        assert_eq!(safe_rel_path("a:b", &l), Err(NameError::BadChar));
        assert_eq!(safe_rel_path("a\u{1f}", &l), Err(NameError::BadChar));
        assert_eq!(safe_rel_path("a\0", &l), Err(NameError::BadChar));
        for c in ['\u{80}', '\u{9f}', '\u{202a}', '\u{202e}', '\u{2066}', '\u{2069}', '\u{200e}', '\u{200f}', '\u{061c}'] {
            assert_eq!(safe_rel_path(&format!("a{c}b.txt"), &l), Err(NameError::BadChar), "{:X}", c as u32);
        }
        assert!(safe_rel_path("a\u{a0}b", &l).is_ok()); // just past C1: NBSP is fine
        assert!(safe_rel_path("a\u{200d}b", &l).is_ok()); // ZWJ (emoji) is fine
        assert_eq!(safe_rel_path("Aux.Txt", &l), Err(NameError::Reserved));
        assert_eq!(safe_rel_path("conin$", &l), Err(NameError::Reserved));
        assert_eq!(safe_rel_path("lpt³.x", &l), Err(NameError::Reserved));
        assert_eq!(safe_rel_path("a/b.", &l), Err(NameError::TrailingDotSpace));
    }

    #[test]
    fn accepts_normal_names() {
        let l = Limits::default();
        assert_eq!(
            safe_rel_path("사진/여름 2026/a.jpg", &l).unwrap(),
            PathBuf::from("사진").join("여름 2026").join("a.jpg")
        );
        assert!(safe_rel_path("CONSOLE.txt", &l).is_ok()); // 예약 이름은 정확한 이름만
        assert!(safe_rel_path(".gitignore", &l).is_ok());
        assert!(safe_rel_path("COM0", &l).is_ok());
        assert!(safe_rel_path("LPT10.txt", &l).is_ok());
    }

    #[test]
    fn depth_and_length_limits() {
        let l = Limits::default();
        let deep = |n: usize| vec!["d"; n].join("/");
        assert!(safe_rel_path(&deep(64), &l).is_ok());
        assert_eq!(safe_rel_path(&deep(65), &l), Err(NameError::TooDeep));

        assert!(safe_rel_path(&"가".repeat(255), &l).is_ok());
        assert_eq!(safe_rel_path(&"a".repeat(256), &l), Err(NameError::TooLong));
        // 255 UTF-16 units: a character outside the BMP counts twice.
        assert_eq!(safe_rel_path(&"😀".repeat(128), &l), Err(NameError::TooLong));

        // Whole path over max_path_chars (each component itself fine).
        let long = vec!["x".repeat(200); 6].join("/"); // 1205 chars
        assert_eq!(safe_rel_path(&long, &l), Err(NameError::TooLong));
    }
}
