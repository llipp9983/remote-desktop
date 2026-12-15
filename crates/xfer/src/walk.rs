//! Walking the local files and folders a push will send.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::os::windows::fs::MetadataExt;
use std::path::PathBuf;
use std::time::UNIX_EPOCH;

use proto::EntryHeader;
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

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
/// links and junctions are skipped, never followed.
pub fn walk(roots: &[PathBuf], limits: &Limits) -> io::Result<Vec<LocalEntry>> {
    let mut out = Vec::new();
    let mut tops: HashSet<String> = HashSet::new();
    for root in roots {
        let meta = fs::symlink_metadata(root)?;
        if is_reparse(&meta) {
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
        let mut stack = vec![(top, root.clone(), meta)];
        while let Some((path, abs, meta)) = stack.pop() {
            if out.len() >= limits.max_entries as usize {
                return Err(too_many(limits.max_entries));
            }
            let dir = meta.is_dir();
            if dir {
                let mut kids = Vec::new();
                for ent in fs::read_dir(&abs)? {
                    let ent = ent?;
                    let kid_abs = ent.path();
                    let kid_meta = fs::symlink_metadata(&kid_abs)?;
                    if is_reparse(&kid_meta) {
                        eprintln!("xfer: skipped link {}", kid_abs.display());
                        continue;
                    }
                    if !kid_meta.is_dir() && !kid_meta.is_file() {
                        continue;
                    }
                    kids.push((ent.file_name().to_string_lossy().into_owned(), kid_abs, kid_meta));
                }
                kids.sort_by(|a, b| a.0.cmp(&b.0));
                for (kid_name, kid_abs, kid_meta) in kids.into_iter().rev() {
                    stack.push((format!("{path}/{kid_name}"), kid_abs, kid_meta));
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

fn is_reparse(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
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

fn too_many(max: u32) -> io::Error {
    // "100,000": thousands separated by commas.
    let digits = max.to_string();
    let mut grouped = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(c);
    }
    io::Error::other(format!("파일이 너무 많습니다 (최대 {grouped}개)"))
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
    }
}
