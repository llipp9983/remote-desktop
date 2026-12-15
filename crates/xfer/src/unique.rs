//! " (1)", " (2)"… names, and moving into place without ever replacing.

use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS};
use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVE_FILE_FLAGS};

/// Most numbered names tried before giving up.
const MAX_ATTEMPTS: u32 = 10_000;

/// `name` for attempt 0, else the number goes before the last extension:
/// `"a.txt"`, 1 → `"a (1).txt"`. A leading dot alone is not an extension.
pub fn unique_name(name: &str, attempt: u32) -> String {
    if attempt == 0 {
        return name.to_owned();
    }
    match name.rfind('.') {
        Some(i) if i > 0 => format!("{} ({attempt}){}", &name[..i], &name[i..]),
        _ => format!("{name} ({attempt})"),
    }
}

/// Moves `from` (file or folder) into `to_dir` under `name`, or the first
/// free `unique_name(name, n)`; never replaces anything. Returns the name used.
pub fn move_no_replace(from: &Path, to_dir: &Path, name: &str) -> io::Result<String> {
    let src = wide(&verbatim(from)?);
    let dir = verbatim(to_dir)?;
    for attempt in 0..MAX_ATTEMPTS {
        let candidate = unique_name(name, attempt);
        let dst = wide(&dir.join(&candidate));
        // No MOVEFILE_REPLACE_EXISTING (never overwrite), no MOVEFILE_COPY_ALLOWED
        // (staging is on the destination volume; a move is a rename).
        // SAFETY: both buffers are NUL-terminated and outlive the call.
        let r = unsafe { MoveFileExW(PCWSTR(src.as_ptr()), PCWSTR(dst.as_ptr()), MOVE_FILE_FLAGS(0)) };
        match r {
            Ok(()) => return Ok(candidate),
            Err(e) => {
                let e = io::Error::from(e);
                let code = e.raw_os_error();
                if code == Some(ERROR_ALREADY_EXISTS.0 as i32) || code == Some(ERROR_FILE_EXISTS.0 as i32) {
                    continue;
                }
                return Err(e);
            }
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("no free name for {name:?}")))
}

/// Absolute path with the `\\?\` prefix, so long paths work in Win32 calls.
pub(crate) fn verbatim(p: &Path) -> io::Result<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    let abs = std::path::absolute(p)?;
    let units: Vec<u16> = abs.as_os_str().encode_wide().collect();
    let starts = |prefix: &str| units.starts_with(&prefix.encode_utf16().collect::<Vec<_>>());
    if starts(r"\\?\") || starts(r"\\.\") {
        return Ok(abs);
    }
    let out: Vec<u16> = if starts(r"\\") {
        r"\\?\UNC\".encode_utf16().chain(units[2..].iter().copied()).collect()
    } else {
        r"\\?\".encode_utf16().chain(units.iter().copied()).collect()
    };
    Ok(PathBuf::from(OsString::from_wide(&out)))
}

pub(crate) fn wide(p: &Path) -> Vec<u16> {
    p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn unique_names() {
        assert_eq!(unique_name("a.txt", 0), "a.txt");
        assert_eq!(unique_name("a.txt", 1), "a (1).txt");
        assert_eq!(unique_name("archive.tar.gz", 2), "archive.tar (2).gz");
        assert_eq!(unique_name("사진", 1), "사진 (1)");
        assert_eq!(unique_name(".gitignore", 1), ".gitignore (1)");
        assert_eq!(unique_name("a (1).txt", 1), "a (1) (1).txt");
        assert_eq!(unique_name(".config.json", 3), ".config (3).json");
    }

    #[test]
    fn move_never_replaces() {
        let t = tempfile::tempdir().unwrap();
        let (src, dest) = (t.path().join("src"), t.path().join("dest"));
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join("a.txt"), "old").unwrap();
        fs::write(dest.join("a (1).txt"), "old1").unwrap();
        fs::write(src.join("a.txt"), "new").unwrap();

        let got = move_no_replace(&src.join("a.txt"), &dest, "a.txt").unwrap();
        assert_eq!(got, "a (2).txt");
        assert_eq!(fs::read_to_string(dest.join("a.txt")).unwrap(), "old");
        assert_eq!(fs::read_to_string(dest.join("a (1).txt")).unwrap(), "old1");
        assert_eq!(fs::read_to_string(dest.join("a (2).txt")).unwrap(), "new");
        assert!(!src.join("a.txt").exists());

        // Folders follow the same rule.
        fs::create_dir(dest.join("사진")).unwrap();
        fs::create_dir_all(src.join("사진")).unwrap();
        fs::write(src.join("사진").join("b.txt"), "b").unwrap();
        let got = move_no_replace(&src.join("사진"), &dest, "사진").unwrap();
        assert_eq!(got, "사진 (1)");
        assert_eq!(fs::read_to_string(dest.join("사진 (1)").join("b.txt")).unwrap(), "b");

        // A file without an extension next to a folder of the same name.
        fs::write(src.join("사진"), "f").unwrap();
        let got = move_no_replace(&src.join("사진"), &dest, "사진").unwrap();
        assert_eq!(got, "사진 (2)");
    }

    #[test]
    fn move_into_free_name_keeps_it() {
        let t = tempfile::tempdir().unwrap();
        fs::write(t.path().join("x"), "x").unwrap();
        fs::create_dir(t.path().join("d")).unwrap();
        let got = move_no_replace(&t.path().join("x"), &t.path().join("d"), "y.bin").unwrap();
        assert_eq!(got, "y.bin");
        assert!(t.path().join("d").join("y.bin").is_file());
    }

    #[test]
    fn verbatim_prefixes() {
        assert_eq!(verbatim(Path::new(r"C:\a\b")).unwrap(), PathBuf::from(r"\\?\C:\a\b"));
        assert_eq!(verbatim(Path::new(r"\\srv\share\x")).unwrap(), PathBuf::from(r"\\?\UNC\srv\share\x"));
        assert_eq!(verbatim(Path::new(r"\\?\C:\a")).unwrap(), PathBuf::from(r"\\?\C:\a"));
        assert!(verbatim(Path::new("rel")).unwrap().is_absolute());
    }

    #[test]
    fn move_missing_source_is_error() {
        let t = tempfile::tempdir().unwrap();
        assert!(move_no_replace(&t.path().join("nope"), t.path(), "a").is_err());
    }
}
