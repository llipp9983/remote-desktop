//! Walking the local files and folders a push will send.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use proto::EntryHeader;
use windows::core::PCWSTR;
use windows::Win32::Storage::FileSystem::{FindClose, FindFirstFileW, FILE_ATTRIBUTE_REPARSE_POINT, WIN32_FIND_DATAW};

use crate::unique::{verbatim, wide};
use crate::{unique_name, Limits};

/// One entry to send: its wire header and where it is on this disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalEntry {
    pub header: EntryHeader,
    pub abs: PathBuf,
}

/// Lists `roots` and everything under them in pre-order (a folder before its
/// contents, names in order within a folder). Top-level names are the roots'
/// file names, numbered `unique_name`-style when two are the same. Symbolic
/// links, junctions and mount points are skipped, never followed; other
/// reparse points (OneDrive cloud files, dedup) are ordinary files. Entries
/// below a root that cannot be read are skipped and logged; a root that
/// cannot be read is an error.
pub fn walk(roots: &[PathBuf], limits: &Limits) -> io::Result<Vec<LocalEntry>> {
    let mut out = Vec::new();
    let mut tops: HashSet<String> = HashSet::new();
    for root in roots {
        // "junc\\" would make symlink_metadata follow the junction: rebuild
        // the path from its components, which drops trailing separators.
        let root: PathBuf = root.components().collect();
        let root = &root;
        let meta = fs::symlink_metadata(root)?;
        if is_link(root, &meta) {
            eprintln!("xfer: skipped link {}", root.display());
            continue;
        }
        let Some(name) = root.file_name() else {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("no file name: {}", root.display())));
        };
        let name = name.to_string_lossy().into_owned();
        // Windows names are case-insensitive: "A.TXT" clashes with "a.txt".
        let top = (0..)
            .map(|n| unique_name(&name, n))
            .find(|cand| !tops.contains(&cand.to_lowercase()))
            .expect("some numbered name is free");
        tops.insert(top.to_lowercase());

        // Explicit stack (children pushed in reverse) instead of recursion.
        let mut stack = vec![(top, root.clone(), meta, true)];
        while let Some((path, abs, meta, is_root)) = stack.pop() {
            if out.len() >= limits.max_entries as usize {
                return Err(too_many(limits.max_entries));
            }
            let dir = meta.is_dir();
            if dir {
                let kids = match list_dir(&abs) {
                    Ok(kids) => kids,
                    Err(e) if is_root => return Err(e),
                    Err(e) => {
                        eprintln!("xfer: skipped unreadable folder {}: {e}", abs.display());
                        continue;
                    }
                };
                for (kid_name, kid_abs, kid_meta) in kids.into_iter().rev() {
                    stack.push((format!("{path}/{kid_name}"), kid_abs, kid_meta, false));
                }
            } else if !meta.is_file() {
                continue;
            }
            let header = EntryHeader {
                path,
                dir,
                size: if dir { 0 } else { meta.len() },
                mtime_ms: mtime_ms(&meta),
            };
            out.push(LocalEntry { header, abs });
        }
    }
    Ok(out)
}

/// A folder's files and folders sorted by name, links left out. Children
/// that vanish or cannot be read are skipped and logged.
fn list_dir(abs: &Path) -> io::Result<Vec<(String, PathBuf, fs::Metadata)>> {
    let mut kids = Vec::new();
    for ent in fs::read_dir(abs)? {
        let ent = match ent {
            Ok(ent) => ent,
            Err(e) => {
                // The iterator may keep returning the same error: stop here,
                // keeping what was listed so far.
                eprintln!("xfer: listing {} stopped early: {e}", abs.display());
                break;
            }
        };
        let kid_abs = ent.path();
        let kid_meta = match fs::symlink_metadata(&kid_abs) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("xfer: skipped {}: {e}", kid_abs.display());
                continue;
            }
        };
        if is_link(&kid_abs, &kid_meta) {
            eprintln!("xfer: skipped link {}", kid_abs.display());
            continue;
        }
        if !kid_meta.is_dir() && !kid_meta.is_file() {
            continue;
        }
        kids.push((ent.file_name().to_string_lossy().into_owned(), kid_abs, kid_meta));
    }
    kids.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(kids)
}

/// Symbolic link, junction or mount point: a reparse point whose tag is a
/// name surrogate. Cloud (OneDrive) and other reparse points are not links.
fn is_link(abs: &Path, meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0 {
        return false;
    }
    match reparse_tag(abs) {
        Ok(tag) => is_name_surrogate(tag),
        Err(e) => {
            // Unknown: skipping is the safe side (never follow a link).
            eprintln!("xfer: reparse tag of {} unknown ({e}); treated as a link", abs.display());
            true
        }
    }
}

/// `IsReparseTagNameSurrogate`.
pub(crate) fn is_name_surrogate(tag: u32) -> bool {
    tag & 0x2000_0000 != 0
}

/// The reparse tag, from `FindFirstFileW`'s `dwReserved0` (does not open the
/// file, so a cloud file is not downloaded).
fn reparse_tag(abs: &Path) -> io::Result<u32> {
    let w = wide(&verbatim(abs)?);
    let mut data = WIN32_FIND_DATAW::default();
    // SAFETY: `w` is NUL-terminated; `data` is a valid out-pointer.
    let h = unsafe { FindFirstFileW(PCWSTR(w.as_ptr()), &mut data) }.map_err(io::Error::from)?;
    // SAFETY: `h` came from FindFirstFileW and is closed once.
    let _ = unsafe { FindClose(h) };
    Ok(data.dwReserved0)
}

fn mtime_ms(meta: &fs::Metadata) -> i64 {
    match meta.modified() {
        Ok(t) => match t.duration_since(UNIX_EPOCH) {
            Ok(d) => d.as_millis() as i64,
            Err(e) => -(e.duration().as_millis() as i64),
        },
        Err(_) => 0,
    }
}

/// The error inside the `io::Error` [`walk`] returns when there are more
/// than `max_entries` entries; its text is the one the viewer shows.
#[derive(Debug)]
pub(crate) struct TooManyEntries(u32);

impl std::fmt::Display for TooManyEntries {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // "100,000": thousands separated by commas.
        let digits = self.0.to_string();
        let mut grouped = String::new();
        for (i, c) in digits.chars().enumerate() {
            if i > 0 && (digits.len() - i).is_multiple_of(3) {
                grouped.push(',');
            }
            grouped.push(c);
        }
        write!(f, "파일이 너무 많습니다 (최대 {grouped}개)")
    }
}

impl std::error::Error for TooManyEntries {}

fn too_many(max: u32) -> io::Error {
    io::Error::other(TooManyEntries(max))
}

/// Whether `e` is [`walk`]'s "too many entries" error.
pub(crate) fn is_too_many(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|e| e.is::<TooManyEntries>())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn paths(v: &[LocalEntry]) -> Vec<&str> {
        v.iter().map(|e| e.header.path.as_str()).collect()
    }

    #[test]
    fn walk_preorder_skips_links() {
        let t = tempfile::tempdir().unwrap();
        let f = t.path().join("f");
        fs::create_dir_all(f.join("sub")).unwrap();
        fs::write(f.join("b.txt"), "bb").unwrap();
        fs::write(f.join("a.txt"), "a").unwrap();
        fs::write(f.join("sub").join("c.txt"), "ccc").unwrap();
        fs::create_dir(t.path().join("elsewhere")).unwrap();
        fs::write(t.path().join("elsewhere").join("secret"), "s").unwrap();
        if let Err(e) = std::os::windows::fs::symlink_dir(t.path().join("elsewhere"), f.join("link")) {
            eprintln!("symlink not permitted here ({e}); link part skipped");
        }

        let got = walk(std::slice::from_ref(&f), &Limits::default()).unwrap();
        assert_eq!(paths(&got), ["f", "f/a.txt", "f/b.txt", "f/sub", "f/sub/c.txt"]);
        let dirs: Vec<bool> = got.iter().map(|e| e.header.dir).collect();
        assert_eq!(dirs, [true, false, false, true, false]);
        let sizes: Vec<u64> = got.iter().map(|e| e.header.size).collect();
        assert_eq!(sizes, [0, 1, 2, 0, 3]);
        assert_eq!(got[4].abs, f.join("sub").join("c.txt"));
        assert!(got[1].header.mtime_ms > 1_600_000_000_000);
    }

    #[test]
    fn walk_skips_junctions() {
        let t = tempfile::tempdir().unwrap();
        let f = t.path().join("f");
        fs::create_dir(&f).unwrap();
        fs::write(f.join("a.txt"), "a").unwrap();
        fs::create_dir(t.path().join("target")).unwrap();
        fs::write(t.path().join("target").join("secret"), "s").unwrap();
        // mklink /J needs no privilege.
        let ok = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(f.join("junc"))
            .arg(t.path().join("target"))
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !ok {
            eprintln!("junction could not be made; test skipped");
            return;
        }
        let tag = super::reparse_tag(&f.join("junc")).unwrap();
        assert_eq!(tag, 0xA000_0003, "IO_REPARSE_TAG_MOUNT_POINT");
        let got = walk(std::slice::from_ref(&f), &Limits::default()).unwrap();
        assert_eq!(paths(&got), ["f", "f/a.txt"]);
        // A junction given as a root is skipped too, also with a trailing separator.
        assert!(walk(&[f.join("junc")], &Limits::default()).unwrap().is_empty());
        let trailing = PathBuf::from(format!("{}\\", f.join("junc").display()));
        assert!(walk(&[trailing], &Limits::default()).unwrap().is_empty());
        let trailing = PathBuf::from(format!("{}/", f.join("junc").display()));
        assert!(walk(&[trailing], &Limits::default()).unwrap().is_empty());
    }

    #[test]
    fn only_name_surrogate_tags_are_links() {
        use super::is_name_surrogate;
        assert!(is_name_surrogate(0xA000_000C)); // SYMLINK
        assert!(is_name_surrogate(0xA000_0003)); // MOUNT_POINT (junction)
        assert!(is_name_surrogate(0xA000_001D)); // LX_SYMLINK
        assert!(!is_name_surrogate(0x9000_001A)); // CLOUD (OneDrive)
        assert!(!is_name_surrogate(0x9000_601A)); // CLOUD_6
        assert!(!is_name_surrogate(0x8000_0013)); // DEDUP
        assert!(!is_name_surrogate(0x8000_001B)); // APPEXECLINK
        assert!(!is_name_surrogate(0x8000_0017)); // WOF
    }

    #[test]
    fn plain_file_tag_lookup_works() {
        let t = tempfile::tempdir().unwrap();
        fs::write(t.path().join("p"), "p").unwrap();
        // Not a reparse point: dwReserved0 is undefined but the call succeeds.
        assert!(super::reparse_tag(&t.path().join("p")).is_ok());
        assert!(super::reparse_tag(&t.path().join("missing")).is_err());
    }

    #[test]
    fn unreadable_subfolder_is_skipped() {
        let t = tempfile::tempdir().unwrap();
        let f = t.path().join("f");
        fs::create_dir_all(f.join("locked")).unwrap();
        fs::write(f.join("locked").join("x"), "x").unwrap();
        fs::write(f.join("ok.txt"), "o").unwrap();
        let locked = f.join("locked");
        let icacls = |args: &[&str]| {
            std::process::Command::new("icacls")
                .arg(&locked)
                .args(args)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        };
        /// Removes the deny entry even when an assertion fails, so the
        /// tempdir can be deleted.
        struct Undeny<F: Fn(&[&str]) -> bool>(F);
        impl<F: Fn(&[&str]) -> bool> Drop for Undeny<F> {
            fn drop(&mut self) {
                if !(self.0)(&["/remove:d", "*S-1-1-0"]) {
                    eprintln!("icacls undo failed");
                }
            }
        }
        // Deny listing the folder to Everyone (owner may do this unelevated).
        if !icacls(&["/deny", "*S-1-1-0:(RD)"]) {
            eprintln!("icacls deny failed; test skipped");
            return;
        }
        let _undeny = Undeny(&icacls);
        // The locked folder is left out entirely (not sent as an empty folder).
        let got = walk(std::slice::from_ref(&f), &Limits::default()).unwrap();
        assert_eq!(paths(&got), ["f", "f/ok.txt"]);
        // As a root it is an error.
        assert!(walk(std::slice::from_ref(&locked), &Limits::default()).is_err());
    }

    #[test]
    fn unreadable_root_is_error() {
        let t = tempfile::tempdir().unwrap();
        assert!(walk(&[t.path().join("missing")], &Limits::default()).is_err());
    }

    #[test]
    fn walk_single_file_root() {
        let t = tempfile::tempdir().unwrap();
        fs::write(t.path().join("one.bin"), "12345").unwrap();
        let got = walk(&[t.path().join("one.bin")], &Limits::default()).unwrap();
        assert_eq!(paths(&got), ["one.bin"]);
        assert_eq!(got[0].header.size, 5);
        assert!(!got[0].header.dir);
    }

    #[test]
    fn walk_renames_duplicate_roots() {
        let t = tempfile::tempdir().unwrap();
        for d in ["x", "y", "z"] {
            fs::create_dir(t.path().join(d)).unwrap();
        }
        fs::write(t.path().join("x").join("a.txt"), "x").unwrap();
        fs::write(t.path().join("y").join("a.txt"), "y").unwrap();
        fs::write(t.path().join("z").join("A.TXT"), "z").unwrap();
        let roots = [
            t.path().join("x").join("a.txt"),
            t.path().join("y").join("a.txt"),
            t.path().join("z").join("A.TXT"),
        ];
        let got = walk(&roots, &Limits::default()).unwrap();
        assert_eq!(paths(&got), ["a.txt", "a (1).txt", "A (2).TXT"]);
        assert_eq!(got[1].abs, roots[1]);
    }

    #[test]
    fn walk_too_many_entries() {
        let t = tempfile::tempdir().unwrap();
        let f = t.path().join("f");
        fs::create_dir(&f).unwrap();
        for i in 0..5 {
            fs::write(f.join(format!("{i}")), "").unwrap();
        }
        let l = Limits { max_entries: 5, ..Limits::default() };
        let e = walk(std::slice::from_ref(&f), &l).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Other);
        let l = Limits { max_entries: 6, ..Limits::default() };
        assert_eq!(walk(&[f], &l).unwrap().len(), 6);

        let e = walk(&[t.path().join("f")], &Limits { max_entries: 1, ..Limits::default() }).unwrap_err();
        assert_eq!(e.to_string(), "파일이 너무 많습니다 (최대 1개)");
    }

    #[test]
    fn too_many_message_matches_plan() {
        assert_eq!(super::too_many(100_000).to_string(), "파일이 너무 많습니다 (최대 100,000개)");
        assert!(super::is_too_many(&super::too_many(1)));
        assert!(!super::is_too_many(&io::Error::other("x")));
    }
}
