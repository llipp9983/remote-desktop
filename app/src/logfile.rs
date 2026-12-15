//! `<data dir>\<file>` (`remote.log` for the UI, `agent.log` for the agent): every
//! `log!` line is appended there (and written to stderr). When the file passes
//! [`MAX_LOG_BYTES`] it becomes `<file>.1` (replacing the previous one) and a new
//! file is started.
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const MAX_LOG_BYTES: u64 = 1024 * 1024;

pub struct LogFile {
    path: PathBuf,
    file: File,
    size: u64,
    max: u64,
}

impl LogFile {
    pub fn open(dir: &Path, file_name: &str, max: u64) -> std::io::Result<LogFile> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join(file_name);
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let size = file.metadata()?.len();
        let mut f = LogFile {
            path,
            file,
            size,
            max,
        };
        if f.size > f.max {
            f.rotate()?;
        }
        Ok(f)
    }

    fn rotate(&mut self) -> std::io::Result<()> {
        let mut old = self.path.as_os_str().to_owned();
        old.push(".1");
        let old = PathBuf::from(old);
        let _ = std::fs::remove_file(&old);
        std::fs::rename(&self.path, &old)?;
        self.file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        self.size = 0;
        Ok(())
    }

    pub fn write_line(&mut self, line: &str) {
        if self.file.write_all(line.as_bytes()).is_ok() && self.file.write_all(b"\r\n").is_ok() {
            self.size += line.len() as u64 + 2;
        }
        if self.size > self.max {
            let _ = self.rotate();
        }
    }
}

static LOG: Mutex<Option<LogFile>> = Mutex::new(None);

/// Starts file logging to `dir\file_name` (best effort: on failure only stderr is used).
pub fn init(dir: &Path, file_name: &str) {
    if let Ok(f) = LogFile::open(dir, file_name, MAX_LOG_BYTES) {
        *LOG.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
    }
}

/// One finished log line (no newline).
pub fn write(line: &str) {
    eprintln!("{line}");
    if let Some(f) = LOG.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        f.write_line(line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_once_past_the_cap() {
        let dir = std::env::temp_dir().join(format!("remote-log-{}", uuid::Uuid::new_v4()));
        let mut f = LogFile::open(&dir, "remote.log", 100).unwrap();
        for i in 0..10 {
            f.write_line(&format!("line {i:02} ........"));
        }
        let cur = std::fs::metadata(dir.join("remote.log")).unwrap().len();
        let old = std::fs::metadata(dir.join("remote.log.1")).unwrap().len();
        assert!(cur <= 100, "current file {cur} bytes");
        assert!(old > 100 && old < 200, "rotated file {old} bytes");
        assert!(!dir.join("remote.log.2").exists());
        let text = std::fs::read_to_string(dir.join("remote.log")).unwrap();
        assert!(text.ends_with("line 09 ........\r\n"), "{text:?}");
        let _ = std::fs::remove_dir_all(dir);
    }
}
