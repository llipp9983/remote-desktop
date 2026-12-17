//! Updates from GitHub: the latest release of the public repository, its
//! `RemoteSetup.exe` (checked against the SHA-256 GitHub records for it), run
//! with `--from-app` (it asks for administrator rights, shows its progress and
//! starts ONVIA again). Prereleases are never offered.
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

const LATEST: &str = "https://api.github.com/repos/llipp9983/remote-desktop/releases/latest";
const ASSET: &str = "RemoteSetup.exe";
/// The installer is about 22 MB; anything far bigger is not ours.
const MAX_DOWNLOAD: usize = 200 << 20;
const MAX_JSON: usize = 2 << 20;

pub const CURRENT: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// "0.2.1" (the tag without its `v`).
    pub version: String,
    /// The release text: what changed.
    pub notes: String,
    pub url: String,
    /// Lower-case hex.
    pub sha256: String,
}

/// "v1.2.3" / "1.2.3" → (1, 2, 3).
pub fn parse_version(s: &str) -> Option<(u32, u32, u32)> {
    let s = s.trim().trim_start_matches(['v', 'V']);
    let mut it = s.split('.').map(|p| p.parse::<u32>().ok());
    let v = (it.next()??, it.next()??, it.next()??);
    it.next().is_none().then_some(v)
}

/// Whether `latest` is newer than `current` (unparseable: never).
pub fn is_newer(latest: &str, current: &str) -> bool {
    matches!((parse_version(latest), parse_version(current)), (Some(l), Some(c)) if l > c)
}

/// The GitHub "latest release" answer → our release (needs the installer asset
/// and its SHA-256 digest).
pub fn parse_latest(json: &str) -> Result<Release, String> {
    let v: serde_json::Value = serde_json::from_str(json).map_err(|e| format!("업데이트 정보를 읽을 수 없습니다: {e}"))?;
    let tag = v["tag_name"].as_str().ok_or("업데이트 정보에 버전이 없습니다")?;
    if parse_version(tag).is_none() {
        return Err(format!("알 수 없는 버전 형식입니다: {tag}"));
    }
    let asset = v["assets"]
        .as_array()
        .and_then(|a| a.iter().find(|x| x["name"].as_str() == Some(ASSET)))
        .ok_or("새 버전에 설치 파일이 없습니다")?;
    let url = asset["browser_download_url"].as_str().ok_or("설치 파일 주소가 없습니다")?;
    if !url.starts_with("https://github.com/") {
        return Err("설치 파일 주소가 GitHub이 아닙니다".into());
    }
    let sha256 = asset["digest"]
        .as_str()
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("설치 파일의 확인값(SHA-256)이 없습니다")?
        .to_ascii_lowercase();
    Ok(Release {
        version: tag.trim_start_matches(['v', 'V']).to_string(),
        notes: v["body"].as_str().unwrap_or("").replace("\r\n", "\n").trim().to_string(),
        url: url.to_string(),
        sha256,
    })
}

/// The latest release, if it is newer than this program.
pub fn check() -> Result<Option<Release>, String> {
    let body = http::get(LATEST, MAX_JSON, &|_, _| {})?;
    let json = String::from_utf8_lossy(&body);
    let r = parse_latest(&json)?;
    Ok(is_newer(&r.version, CURRENT).then_some(r))
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// Downloads the installer (`percent` follows it) into `%TEMP%\ONVIA-update`
/// and checks it; returns its path.
pub fn download(r: &Release, percent: &AtomicU32) -> Result<PathBuf, String> {
    let bytes = http::get(&r.url, MAX_DOWNLOAD, &|got, total| {
        if let Some(t) = total.filter(|t| *t > 0) {
            percent.store((got * 100 / t).min(100) as u32, Ordering::Relaxed);
        }
    })?;
    if sha256_hex(&bytes) != r.sha256 {
        return Err("받은 설치 파일이 GitHub에 올라간 것과 다릅니다. 설치하지 않았습니다. 잠시 뒤 다시 시도하세요.".into());
    }
    let dir = std::env::temp_dir().join("ONVIA-update");
    std::fs::create_dir_all(&dir).map_err(|e| format!("임시 폴더를 만들 수 없습니다: {e}"))?;
    let path = dir.join(format!("RemoteSetup-{}.exe", r.version));
    std::fs::write(&path, &bytes).map_err(|e| format!("설치 파일을 저장할 수 없습니다: {e}"))?;
    Ok(path)
}

/// Runs the installer as administrator (Windows asks). `Ok(false)`: the person
/// said no to the administrator prompt.
pub fn launch(installer: &Path) -> Result<bool, String> {
    use windows::core::HSTRING;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let r = unsafe {
        ShellExecuteW(
            None,
            &HSTRING::from("runas"),
            &HSTRING::from(installer.as_os_str()),
            &HSTRING::from("--from-app"),
            None,
            SW_SHOWNORMAL,
        )
    };
    match r.0 as isize {
        n if n > 32 => Ok(true),
        5 => Ok(false), // SE_ERR_ACCESSDENIED: the prompt was declined
        n => Err(format!("설치 파일을 실행할 수 없습니다 (코드 {n})")),
    }
}

/// Where the portable copy sends the person for a new zip.
pub const RELEASES_PAGE: &str = "https://github.com/llipp9983/remote-desktop/releases/latest";

/// Opens the release page in the default browser.
pub fn open_releases_page() -> Result<(), String> {
    use windows::core::HSTRING;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let r = unsafe {
        ShellExecuteW(None, &HSTRING::from("open"), &HSTRING::from(RELEASES_PAGE), None, None, SW_SHOWNORMAL)
    };
    if r.0 as isize > 32 {
        Ok(())
    } else {
        Err(format!("브라우저를 열 수 없습니다 (코드 {})", r.0 as isize))
    }
}

/// The version the person chose to skip, kept in the data folder.
pub fn skipped(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join("update-skip.txt")).ok().map(|s| s.trim().to_string())
}

pub fn skip(dir: &Path, version: &str) {
    let _ = std::fs::write(dir.join("update-skip.txt"), version);
}

/// WinHTTP GET (redirects followed, TLS by Windows).
mod http {
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::Networking::WinHttp::*;

    struct H(*mut core::ffi::c_void);
    impl Drop for H {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = WinHttpCloseHandle(self.0);
                }
            }
        }
    }

    fn err(what: &str) -> String {
        format!("인터넷에서 업데이트를 받을 수 없습니다 ({what}: {})", windows::core::Error::from_thread())
    }

    /// `progress(received, total)`; the body is capped at `max` bytes.
    pub fn get(url: &str, max: usize, progress: &dyn Fn(usize, Option<usize>)) -> Result<Vec<u8>, String> {
        let rest = url.strip_prefix("https://").ok_or("https 주소만 받을 수 있습니다")?;
        let (host, path) = rest.split_once('/').map(|(h, p)| (h, format!("/{p}"))).unwrap_or((rest, "/".into()));
        unsafe {
            let session = H(WinHttpOpen(
                &HSTRING::from(format!("ONVIA/{}", super::CURRENT)),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            ));
            if session.0.is_null() {
                return Err(err("open"));
            }
            let _ = WinHttpSetTimeouts(session.0, 10_000, 10_000, 15_000, 30_000);
            let conn = H(WinHttpConnect(session.0, &HSTRING::from(host), INTERNET_DEFAULT_HTTPS_PORT, 0));
            if conn.0.is_null() {
                return Err(err("connect"));
            }
            let req = H(WinHttpOpenRequest(
                conn.0,
                &HSTRING::from("GET"),
                &HSTRING::from(path),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                WINHTTP_FLAG_SECURE,
            ));
            if req.0.is_null() {
                return Err(err("request"));
            }
            let headers: Vec<u16> = "Accept: application/vnd.github+json, application/octet-stream\r\n".encode_utf16().collect();
            if WinHttpSendRequest(req.0, Some(&headers), None, 0, 0, 0).is_err() {
                return Err(err("send"));
            }
            if WinHttpReceiveResponse(req.0, std::ptr::null_mut()).is_err() {
                return Err(err("response"));
            }
            let number = |flag: u32| -> Option<usize> {
                let mut v = 0u32;
                let mut len = 4u32;
                WinHttpQueryHeaders(
                    req.0,
                    flag | WINHTTP_QUERY_FLAG_NUMBER,
                    PCWSTR::null(),
                    Some((&mut v as *mut u32).cast()),
                    &mut len,
                    std::ptr::null_mut(),
                )
                .ok()
                .map(|_| v as usize)
            };
            let status = number(WINHTTP_QUERY_STATUS_CODE).unwrap_or(0);
            if status != 200 {
                return Err(format!("업데이트 서버가 응답하지 않습니다 (HTTP {status})"));
            }
            let total = number(WINHTTP_QUERY_CONTENT_LENGTH);
            if total.is_some_and(|t| t > max) {
                return Err("받을 파일이 너무 큽니다".into());
            }
            let mut body = Vec::with_capacity(total.unwrap_or(64 << 10));
            let mut buf = vec![0u8; 64 << 10];
            loop {
                let mut n = 0u32;
                if WinHttpReadData(req.0, buf.as_mut_ptr().cast(), buf.len() as u32, &mut n).is_err() {
                    return Err(err("read"));
                }
                if n == 0 {
                    break;
                }
                body.extend_from_slice(&buf[..n as usize]);
                if body.len() > max {
                    return Err("받을 파일이 너무 큽니다".into());
                }
                progress(body.len(), total);
            }
            Ok(body)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_by_number_not_text() {
        assert_eq!(parse_version("v0.10.2"), Some((0, 10, 2)));
        assert!(is_newer("v0.10.0", "0.9.9"));
        assert!(!is_newer("v0.2.0", "0.2.0"));
        assert!(!is_newer("test-2026-12-16", "0.1.0"));
        assert_eq!(parse_version("1.2"), None);
        assert_eq!(parse_version("1.2.3.4"), None);
    }

    fn release_json(digest: &str, url: &str) -> String {
        format!(
            r#"{{"tag_name":"v0.3.0","body":"- 고침\r\n- 추가","assets":[
                {{"name":"other.zip","browser_download_url":"https://github.com/x/y/z.zip"}},
                {{"name":"RemoteSetup.exe","browser_download_url":"{url}","digest":"{digest}"}}]}}"#
        )
    }

    #[test]
    fn the_latest_release_gives_version_notes_url_and_hash() {
        let h = "A".repeat(64);
        let url = "https://github.com/llipp9983/remote-desktop/releases/download/v0.3.0/RemoteSetup.exe";
        let r = parse_latest(&release_json(&format!("sha256:{h}"), url)).unwrap();
        assert_eq!(r.version, "0.3.0");
        assert_eq!(r.notes, "- 고침\n- 추가");
        assert_eq!(r.url, url);
        assert_eq!(r.sha256, "a".repeat(64));
    }

    #[test]
    fn a_release_without_a_hash_or_from_elsewhere_is_refused() {
        let url = "https://github.com/a/b/RemoteSetup.exe";
        assert!(parse_latest(&release_json("", url)).is_err());
        assert!(parse_latest(&release_json("sha256:abc", url)).is_err());
        let h = format!("sha256:{}", "0".repeat(64));
        assert!(parse_latest(&release_json(&h, "https://evil.example/RemoteSetup.exe")).is_err());
    }

    #[test]
    fn sha256_matches_a_known_value() {
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn a_skipped_version_is_remembered() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(skipped(d.path()), None);
        skip(d.path(), "0.3.0");
        assert_eq!(skipped(d.path()).as_deref(), Some("0.3.0"));
    }

    /// Real request to GitHub. Ignored (network).
    #[test]
    #[ignore]
    fn github_answers() {
        let body = http::get(LATEST, MAX_JSON, &|_, _| {});
        println!("{:?}", body.as_ref().map(|b| b.len()));
    }
}
