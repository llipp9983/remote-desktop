//! The hidden `~remote-<16hex>.partial` folder received files are written
//! into before they get their final names.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use windows::core::PCWSTR;
use windows::Win32::Storage::FileSystem::{SetFileAttributesW, FILE_ATTRIBUTE_HIDDEN};

use crate::unique::{verbatim, wide};
use crate::{move_no_replace, safe_rel_path, Limits};

/// Most random names tried when creating the folder.
const CREATE_TRIES: u32 = 16;

/// The error inside the `io::Error` that [`Staging::finish`] returns: the
/// top-level names already saved (final, left in place) before `source`.
/// Get it with `err.get_ref().and_then(|e| e.downcast_ref::<FinishError>())`.
#[derive(Debug)]
pub struct FinishError {
    pub saved: Vec<String>,
    pub source: io::Error,
}

impl std::fmt::Display for FinishError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (already saved: {:?})", self.source, self.saved)
    }
}

impl std::error::Error for FinishError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// A hidden staging folder in `dest`. Dropped without a successful
/// [`Staging::finish`], it is deleted with everything in it.
#[derive(Debug)]
pub struct Staging {
    dest: PathBuf,
    path: PathBuf,
    /// Set once the folder is gone (finished and removed).
    done: bool,
}

impl Staging {
    /// Creates a new `dest\~remote-<16hex>.partial` (hidden).
    pub fn create(dest: &Path) -> io::Result<Staging> {
        for _ in 0..CREATE_TRIES {
            let path = dest.join(format!("~remote-{:016x}.partial", rand::random::<u64>()));
            match fs::create_dir(&path) {
                Ok(()) => {
                    let staging = Staging { dest: dest.to_owned(), path, done: false };
                    staging.hide();
                    return Ok(staging);
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::new(io::ErrorKind::AlreadyExists, "no free staging folder name"))
    }

    /// Hiding is cosmetic: a failure is logged, not fatal.
    fn hide(&self) {
        let w = match verbatim(&self.path) {
            Ok(p) => wide(&p),
            Err(e) => return eprintln!("xfer: staging folder not hidden: {e}"),
        };
        // SAFETY: `w` is NUL-terminated and outlives the call.
        if let Err(e) = unsafe { SetFileAttributesW(PCWSTR(w.as_ptr()), FILE_ATTRIBUTE_HIDDEN) } {
            eprintln!("xfer: staging folder not hidden: {e}");
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Moves each top-level entry (in order) from the staging folder into
    /// `dest` under a free name, then removes the empty staging folder.
    /// Returns the names used. On error, entries already moved stay and the
    /// rest is deleted with the staging folder; the error (same kind as the
    /// cause) carries a [`FinishError`] listing what was already saved.
    pub fn finish(mut self, top_level: &[String]) -> io::Result<Vec<String>> {
        let limits = Limits::default();
        let mut saved = Vec::with_capacity(top_level.len());
        for name in top_level {
            let single = safe_rel_path(name, &limits).map(|p| p.components().count() == 1).unwrap_or(false);
            let moved = if single {
                move_no_replace(&self.path.join(name), &self.dest, name)
            } else {
                Err(io::Error::new(io::ErrorKind::InvalidInput, format!("bad top-level name {name:?}")))
            };
            match moved {
                Ok(n) => saved.push(n),
                Err(source) => return Err(io::Error::new(source.kind(), FinishError { saved, source })),
            }
        }
        // Everything named is saved. If something unnamed was left behind,
        // remove_dir fails and Drop removes the folder with it.
        self.done = fs::remove_dir(&self.path).is_ok();
        Ok(saved)
    }
}

/// Whether `name` is exactly a staging folder name: `~remote-<16 hex>.partial`.
pub fn is_staging_name(name: &str) -> bool {
    name.strip_prefix("~remote-")
        .and_then(|r| r.strip_suffix(".partial"))
        .is_some_and(|hex| hex.len() == 16 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Staging folders unchanged for at least this long count as abandoned.
pub const STALE_AGE: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// Deletes staging folders left in `dest` by a receiver that could not clean
/// up (killed, signed out, crashed). Only real directories (not junctions or
/// other reparse points) named exactly like [`Staging::create`]'s, and last
/// modified at least [`STALE_AGE`] ago (a folder of a receive that is running,
/// in this or another process, is left alone). Returns the folders removed.
pub fn sweep_stale(dest: &Path) -> Vec<PathBuf> {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    let Ok(entries) = fs::read_dir(dest) else {
        return Vec::new();
    };
    let mut removed = Vec::new();
    for e in entries.flatten() {
        if !e.file_name().to_str().is_some_and(is_staging_name) {
            continue;
        }
        let path = e.path();
        let Ok(meta) = fs::symlink_metadata(&path) else { continue };
        if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            continue;
        }
        let age = meta.modified().ok().and_then(|m| m.elapsed().ok());
        if !age.is_some_and(|a| a >= STALE_AGE) {
            continue;
        }
        // remove_dir_all does not follow junctions or symbolic links inside.
        match fs::remove_dir_all(&path) {
            Ok(()) => removed.push(path),
            Err(err) => eprintln!("xfer: stale staging folder {} not removed: {err}", path.display()),
        }
    }
    removed
}

impl Drop for Staging {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        // remove_dir_all does not follow junctions or symbolic links.
        if let Err(e) = fs::remove_dir_all(&self.path) {
            eprintln!("xfer: staging folder {} not removed: {e}", self.path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> =
            fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        v.sort();
        v
    }

    #[test]
    fn staging_names_are_exact() {
        assert!(is_staging_name("~remote-0123456789abcdef.partial"));
        assert!(is_staging_name("~remote-0123456789ABCDEF.partial"));
        for n in [
            "~remote-0123456789abcde.partial",
            "~remote-0123456789abcdef0.partial",
            "~remote-0123456789abcdeg.partial",
            "~remote-0123456789abcdef.partial.txt",
            "x~remote-0123456789abcdef.partial",
            "~remote-.partial",
        ] {
            assert!(!is_staging_name(n), "{n}");
        }
        let t = tempfile::tempdir().unwrap();
        let s = Staging::create(t.path()).unwrap();
        assert!(is_staging_name(&s.path().file_name().unwrap().to_string_lossy()));
    }

    /// Sets a folder's (or junction's own) last-write time to `age` ago.
    fn set_dir_age(dir: &Path, age: std::time::Duration) {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        let f = fs::OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(dir)
            .unwrap();
        f.set_modified(std::time::SystemTime::now() - age).unwrap();
    }

    #[test]
    fn sweep_removes_only_stale_staging_folders() {
        let t = tempfile::tempdir().unwrap();
        let stale = t.path().join("~remote-00000000000000aa.partial");
        fs::create_dir_all(stale.join("d")).unwrap();
        fs::write(stale.join("d").join("half.bin"), "x").unwrap();
        fs::write(t.path().join("~remote-00000000000000bb.partial"), "a file").unwrap();
        fs::create_dir(t.path().join("~remote-zz.partial")).unwrap();
        fs::create_dir(t.path().join("사진")).unwrap();
        // A junction with a staging name pointing at a folder that must survive.
        let target = tempfile::tempdir().unwrap();
        fs::write(target.path().join("keep.txt"), "keep").unwrap();
        let junction = t.path().join("~remote-00000000000000cc.partial");
        let ok = std::process::Command::new("cmd")
            .arg("/c")
            .arg("mklink")
            .arg("/J")
            .arg(&junction)
            .arg(target.path())
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap()
            .success();
        assert!(ok, "mklink /J failed");

        // Recently written (a receive may be running): kept.
        let fresh = t.path().join("~remote-00000000000000dd.partial");
        fs::create_dir(&fresh).unwrap();
        set_dir_age(&stale, STALE_AGE + std::time::Duration::from_secs(60));
        set_dir_age(&junction, STALE_AGE + std::time::Duration::from_secs(60));

        let removed = sweep_stale(t.path());
        assert_eq!(removed, vec![stale.clone()]);
        assert!(!stale.exists());
        assert_eq!(
            names(t.path()),
            [
                "~remote-00000000000000bb.partial",
                "~remote-00000000000000cc.partial",
                "~remote-00000000000000dd.partial",
                "~remote-zz.partial",
                "사진"
            ]
        );
        assert_eq!(fs::read_to_string(target.path().join("keep.txt")).unwrap(), "keep");
        fs::remove_dir(&junction).unwrap();
    }

    #[test]
    fn staging_is_hidden_partial_folder() {
        let t = tempfile::tempdir().unwrap();
        let s = Staging::create(t.path()).unwrap();
        let name = s.path().file_name().unwrap().to_str().unwrap().to_owned();
        assert!(name.starts_with("~remote-") && name.ends_with(".partial"), "{name}");
        let hex = &name["~remote-".len()..name.len() - ".partial".len()];
        assert_eq!(hex.len(), 16);
        assert!(hex.chars().all(|c| c.is_ascii_hexdigit()));
        use std::os::windows::fs::MetadataExt;
        let attrs = fs::metadata(s.path()).unwrap().file_attributes();
        assert_ne!(attrs & 0x2, 0, "hidden");
        let s2 = Staging::create(t.path()).unwrap();
        assert_ne!(s.path(), s2.path());
    }

    #[test]
    fn staging_dropped_is_removed() {
        let t = tempfile::tempdir().unwrap();
        let s = Staging::create(t.path()).unwrap();
        fs::create_dir(s.path().join("d")).unwrap();
        fs::write(s.path().join("d").join("half.bin"), "partial").unwrap();
        drop(s);
        assert!(names(t.path()).is_empty());
    }

    #[test]
    fn staging_drop_does_not_follow_links() {
        let t = tempfile::tempdir().unwrap();
        let outside = t.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep.txt"), "k").unwrap();
        let dest = t.path().join("dest");
        fs::create_dir(&dest).unwrap();
        let s = Staging::create(&dest).unwrap();
        if let Err(e) = std::os::windows::fs::symlink_dir(&outside, s.path().join("link")) {
            eprintln!("symlink not permitted here ({e}); test skipped");
            return;
        }
        drop(s);
        assert!(names(&dest).is_empty());
        assert!(outside.join("keep.txt").is_file());
    }

    #[test]
    fn staging_finish_moves_with_unique_names() {
        let t = tempfile::tempdir().unwrap();
        fs::write(t.path().join("a.txt"), "old").unwrap();
        let s = Staging::create(t.path()).unwrap();
        fs::write(s.path().join("a.txt"), "new").unwrap();
        fs::create_dir(s.path().join("사진")).unwrap();
        fs::write(s.path().join("사진").join("b.txt"), "b").unwrap();
        let saved = s.finish(&["a.txt".into(), "사진".into()]).unwrap();
        assert_eq!(saved, ["a (1).txt", "사진"]);
        assert_eq!(names(t.path()), ["a (1).txt", "a.txt", "사진"]);
        assert_eq!(fs::read_to_string(t.path().join("a.txt")).unwrap(), "old");
        assert_eq!(fs::read_to_string(t.path().join("사진").join("b.txt")).unwrap(), "b");
    }

    #[test]
    fn staging_finish_refuses_unsafe_names_and_cleans_up() {
        let t = tempfile::tempdir().unwrap();
        let s = Staging::create(t.path()).unwrap();
        fs::write(s.path().join("a.txt"), "x").unwrap();
        let e = s.finish(&["../a.txt".into()]).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        let fe = e.get_ref().and_then(|e| e.downcast_ref::<FinishError>()).expect("FinishError");
        assert!(fe.saved.is_empty());
        assert!(names(t.path()).is_empty());
    }

    #[test]
    fn staging_finish_failure_removes_rest() {
        let t = tempfile::tempdir().unwrap();
        let s = Staging::create(t.path()).unwrap();
        fs::write(s.path().join("a.txt"), "x").unwrap();
        fs::write(s.path().join("left.txt"), "y").unwrap();
        // "missing" is not in the staging folder: finish fails after moving a.txt.
        let e = s.finish(&["a.txt".into(), "missing".into()]).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        let fe = e.get_ref().and_then(|e| e.downcast_ref::<FinishError>()).expect("FinishError");
        assert_eq!(fe.saved, ["a.txt"]);
        assert_eq!(names(t.path()), ["a.txt"]);
    }
}
