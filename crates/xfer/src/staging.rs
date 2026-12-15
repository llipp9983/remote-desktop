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
    /// rest is deleted with the staging folder.
    pub fn finish(mut self, top_level: &[String]) -> io::Result<Vec<String>> {
        let limits = Limits::default();
        let mut saved = Vec::with_capacity(top_level.len());
        for name in top_level {
            let single = safe_rel_path(name, &limits).map(|p| p.components().count() == 1).unwrap_or(false);
            if !single {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("bad top-level name {name:?}")));
            }
            saved.push(move_no_replace(&self.path.join(name), &self.dest, name)?);
        }
        // Everything named is saved. If something unnamed was left behind,
        // remove_dir fails and Drop removes the folder with it.
        self.done = fs::remove_dir(&self.path).is_ok();
        Ok(saved)
    }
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
        assert!(s.finish(&["../a.txt".into()]).is_err());
        assert!(names(t.path()).is_empty());
    }

    #[test]
    fn staging_finish_failure_removes_rest() {
        let t = tempfile::tempdir().unwrap();
        let s = Staging::create(t.path()).unwrap();
        fs::write(s.path().join("a.txt"), "x").unwrap();
        fs::write(s.path().join("left.txt"), "y").unwrap();
        // "missing" is not in the staging folder: finish fails after moving a.txt.
        assert!(s.finish(&["a.txt".into(), "missing".into()]).is_err());
        assert_eq!(names(t.path()), ["a.txt"]);
    }
}
