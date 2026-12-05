//! Self-update from GitHub Releases.
//!
//! * Tagged builds (`OMNITREE_CHANNEL=stable`, set by CI for `v*` tags) compare their
//!   version against the newest non-prerelease release.
//! * Rolling builds from `main` (`OMNITREE_CHANNEL=nightly`) compare their commit
//!   against the commit of the `nightly` release.
//! * Local builds (`dev`) behave like stable but never nag on startup.
//!
//! Every download is checked against the `<asset>.sha256` file published next to it.
//! Nothing is installed without the user clicking "Update now".

use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

pub const REPO: &str = match option_env!("OMNITREE_UPDATE_REPO") {
    Some(r) => r,
    None => "chirag-ganguli/omnitree.cgrw",
};

pub const CHANNEL: &str = match option_env!("OMNITREE_CHANNEL") {
    Some(c) => c,
    None => "dev",
};

const COMMIT: Option<&str> = option_env!("OMNITREE_COMMIT");

/// Largest download we accept (guards against a misbehaving server).
const MAX_DOWNLOAD: u64 = 512 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize)]
struct GhRelease {
    tag_name: String,
    name: Option<String>,
    body: Option<String>,
    html_url: String,
    #[serde(default)]
    target_commitish: String,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Debug, Clone, Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

#[derive(Debug, Clone)]
pub struct UpdateInfo {
    /// Human readable, e.g. "v0.2.0" or "Latest build (a1b2c3d)".
    pub version_label: String,
    pub notes: String,
    pub page_url: String,
    package: Option<GhAsset>,
    checksum: Option<GhAsset>,
}

impl UpdateInfo {
    /// False when there is no package for this platform; the UI then offers the release page.
    pub fn can_self_install(&self) -> bool {
        self.package.is_some() && self.checksum.is_some()
    }

    pub fn download_size(&self) -> Option<u64> {
        self.package.as_ref().map(|a| a.size).filter(|&s| s > 0)
    }
}

#[derive(Debug, Clone)]
pub enum CheckOutcome {
    UpToDate,
    Available(UpdateInfo),
}

#[derive(Default)]
pub struct DownloadProgress {
    pub downloaded: AtomicU64,
    pub total: AtomicU64,
    pub cancel: AtomicBool,
}

/// Should the app check automatically at startup?
pub fn auto_check_enabled() -> bool {
    CHANNEL != "dev" && std::env::var_os("OMNITREE_NO_UPDATE_CHECK").is_none()
}

pub fn releases_page() -> String {
    format!("https://github.com/{}/releases", REPO)
}

fn agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .user_agent(format!("OmniTree/{} ({})", CURRENT_VERSION, std::env::consts::OS))
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_recv_response(Some(Duration::from_secs(20)))
        .http_status_as_error(true)
        .build();
    ureq::Agent::new_with_config(config)
}

fn fetch_release(path: &str) -> Result<Option<GhRelease>, String> {
    let url = format!("https://api.github.com/repos/{}/{}", REPO, path);
    match agent()
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .call()
    {
        Ok(mut resp) => resp
            .body_mut()
            .read_json::<GhRelease>()
            .map(Some)
            .map_err(|e| format!("Unexpected response from GitHub: {}", e)),
        Err(ureq::Error::StatusCode(404)) => Ok(None),
        Err(ureq::Error::StatusCode(403)) => {
            Err("GitHub rate limit reached, try again later".to_string())
        }
        Err(e) => Err(format!("Could not reach GitHub: {}", e)),
    }
}

/// GitHub answers 404 both for "no release yet" and for "repository missing or private".
/// Tell the two apart so a misconfigured build doesn't claim to be up to date.
fn no_release_found() -> Result<CheckOutcome, String> {
    let url = format!("https://api.github.com/repos/{}", REPO);
    match agent().get(&url).header("Accept", "application/vnd.github+json").call() {
        Ok(_) => Ok(CheckOutcome::UpToDate),
        Err(ureq::Error::StatusCode(404)) => Err(format!(
            "Update source github.com/{} was not found (the repository may be private)",
            REPO
        )),
        Err(e) => Err(format!("Could not reach GitHub: {}", e)),
    }
}

/// Blocking; call from a background thread.
pub fn check() -> Result<CheckOutcome, String> {
    if CHANNEL == "nightly" {
        let Some(rel) = fetch_release("releases/tags/nightly")? else {
            return no_release_found();
        };
        if let Some(commit) = COMMIT {
            if rel.target_commitish.eq_ignore_ascii_case(commit) {
                return Ok(CheckOutcome::UpToDate);
            }
        }
        let short: String = rel.target_commitish.chars().take(7).collect();
        let label = if short.is_empty() {
            "Latest build".to_string()
        } else {
            format!("Latest build ({})", short)
        };
        return Ok(CheckOutcome::Available(to_info(rel, label)));
    }

    let Some(rel) = fetch_release("releases/latest")? else {
        return no_release_found(); // nothing published yet, or repo inaccessible
    };
    match (parse_version(&rel.tag_name), parse_version(CURRENT_VERSION)) {
        (Some(remote), Some(local)) if remote > local => {
            let label = rel.tag_name.clone();
            Ok(CheckOutcome::Available(to_info(rel, label)))
        }
        (Some(_), Some(_)) => Ok(CheckOutcome::UpToDate),
        _ => Err(format!("Unrecognised release tag '{}'", rel.tag_name)),
    }
}

fn to_info(rel: GhRelease, version_label: String) -> UpdateInfo {
    let wanted = package_asset_name();
    let package = wanted.and_then(|w| rel.assets.iter().find(|a| a.name == w).cloned());
    let checksum = package.as_ref().and_then(|p| {
        let n = format!("{}.sha256", p.name);
        rel.assets.iter().find(|a| a.name == n).cloned()
    });
    let mut notes = rel.body.clone().unwrap_or_default();
    if notes.chars().count() > 4000 {
        notes = notes.chars().take(4000).collect::<String>() + "\n...";
    }
    if notes.trim().is_empty() {
        notes = rel.name.clone().unwrap_or_default();
    }
    UpdateInfo {
        version_label,
        notes,
        page_url: rel.html_url,
        package,
        checksum,
    }
}

/// Which release file this copy of OmniTree updates itself from.
fn package_asset_name() -> Option<&'static str> {
    #[cfg(windows)]
    {
        Some(if is_installed() {
            "OmniTree-windows-x64-setup.exe"
        } else {
            "OmniTree-windows-x64.exe"
        })
    }
    #[cfg(target_os = "macos")]
    {
        Some("OmniTree-macos-universal.app.tar.gz")
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        None
    }
}

/// True when running from an Inno Setup installation (the uninstaller sits next to the exe).
#[cfg(windows)]
pub fn is_installed() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("unins000.exe").is_file()))
        .unwrap_or(false)
}

#[cfg(not(windows))]
pub fn is_installed() -> bool {
    // macOS: installed means running from an .app bundle.
    std::env::current_exe()
        .ok()
        .map(|p| find_app_bundle(&p).is_some())
        .unwrap_or(false)
}

/// Parses `v1.2.3`, `1.2`, `1.2.3-rc.1`. Pre-releases sort before the release.
pub fn parse_version(s: &str) -> Option<(u64, u64, u64, bool)> {
    let s = s.trim().trim_start_matches(['v', 'V']);
    let (core, pre) = match s.split_once(['-', '+']) {
        Some((c, rest)) => (c, s[c.len()..].starts_with('-') && !rest.is_empty()),
        None => (s, false),
    };
    let mut it = core.split('.');
    let major = it.next()?.parse().ok()?;
    let minor = it.next().map(|x| x.parse()).transpose().ok()?.unwrap_or(0);
    let patch = it.next().map(|x| x.parse()).transpose().ok()?.unwrap_or(0);
    if it.next().is_some() {
        return None;
    }
    // `!pre` so that a full release (true) compares greater than a pre-release (false).
    Some((major, minor, patch, !pre))
}

fn update_dir() -> PathBuf {
    std::env::temp_dir().join("omnitree-update")
}

/// Removes leftovers from a previous update. Call once at startup.
pub fn cleanup_previous() {
    let _ = fs::remove_dir_all(update_dir());
}

fn validate_url(url: &str) -> Result<(), String> {
    let prefix = format!("https://github.com/{}/releases/download/", REPO);
    if url.starts_with(&prefix) {
        Ok(())
    } else {
        Err(format!("Refusing to download from unexpected URL: {}", url))
    }
}

fn parse_checksum(text: &str) -> Option<String> {
    let token = text.trim_start_matches('\u{feff}').split_whitespace().next()?;
    let token = token.to_ascii_lowercase();
    (token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit())).then_some(token)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

fn download(url: &str, dest: &Path, progress: &DownloadProgress) -> Result<String, String> {
    validate_url(url)?;
    let mut resp = agent()
        .get(url)
        .call()
        .map_err(|e| format!("Download failed: {}", e))?;
    if let Some(len) = resp.body().content_length() {
        if len > MAX_DOWNLOAD {
            return Err("Download is unexpectedly large".into());
        }
        progress.total.store(len, Ordering::Relaxed);
    }
    let mut reader = resp.body_mut().with_config().limit(MAX_DOWNLOAD).reader();
    let mut file = File::create(dest).map_err(|e| format!("Cannot write {}: {}", dest.display(), e))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if progress.cancel.load(Ordering::Relaxed) {
            return Err("Update cancelled".into());
        }
        let n = reader.read(&mut buf).map_err(|e| format!("Download failed: {}", e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        file.write_all(&buf[..n])
            .map_err(|e| format!("Cannot write update: {}", e))?;
        progress.downloaded.fetch_add(n as u64, Ordering::Relaxed);
    }
    file.sync_all().map_err(|e| format!("Cannot write update: {}", e))?;
    Ok(hex(&hasher.finalize()))
}

fn fetch_text(url: &str) -> Result<String, String> {
    validate_url(url)?;
    let mut resp = agent()
        .get(url)
        .call()
        .map_err(|e| format!("Download failed: {}", e))?;
    resp.body_mut()
        .with_config()
        .limit(64 * 1024)
        .read_to_string()
        .map_err(|e| format!("Download failed: {}", e))
}

/// Downloads, verifies and installs the update. On success the new version has been
/// started (or its installer launched) and the caller should close this instance.
/// Blocking; call from a background thread.
pub fn download_and_install(info: &UpdateInfo, progress: &DownloadProgress) -> Result<(), String> {
    let (Some(pkg), Some(sum)) = (&info.package, &info.checksum) else {
        return Err("No installable package for this platform".into());
    };
    let expected = parse_checksum(&fetch_text(&sum.browser_download_url)?)
        .ok_or("Release checksum file is malformed")?;

    let dir = update_dir();
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| format!("Cannot create {}: {}", dir.display(), e))?;
    let file = dir.join(&pkg.name);

    let actual = download(&pkg.browser_download_url, &file, progress)?;
    if actual != expected {
        let _ = fs::remove_file(&file);
        return Err("Downloaded file failed its SHA-256 check; nothing was changed".into());
    }
    install(&file)
}

#[cfg(windows)]
fn install(file: &Path) -> Result<(), String> {
    let is_setup = file
        .file_name()
        .map(|n| n.to_string_lossy().ends_with("-setup.exe"))
        .unwrap_or(false);
    if is_setup {
        // The installer closes this instance, upgrades in place and relaunches OmniTree.
        if !shell_execute(file, Some("/SILENT /SUPPRESSMSGBOXES /NORESTART /CLOSEAPPLICATIONS /RELAUNCH")) {
            return Err("Could not start the installer".into());
        }
        return Ok(());
    }
    // Portable copy: swap the running exe (Windows allows renaming a running binary).
    self_replace::self_replace(file).map_err(|e| format!("Could not replace OmniTree: {}", e))?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    if !shell_execute(&exe, None) {
        return Err("Updated, but could not restart OmniTree. Please start it again.".into());
    }
    Ok(())
}

/// ShellExecute (not CreateProcess) so that elevation prompts work for admin-manifested exes.
#[cfg(windows)]
fn shell_execute(file: &Path, params: Option<&str>) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    let w = |s: &std::ffi::OsStr| s.encode_wide().chain(Some(0)).collect::<Vec<u16>>();
    let file_w = w(file.as_os_str());
    let verb = w(std::ffi::OsStr::new("open"));
    let params_w = params.map(|p| w(std::ffi::OsStr::new(p)));
    let r = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file_w.as_ptr(),
            params_w.as_ref().map_or(std::ptr::null(), |p| p.as_ptr()),
            std::ptr::null(),
            1, // SW_SHOWNORMAL
        )
    };
    r as isize > 32
}

#[cfg(target_os = "macos")]
fn install(archive: &Path) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let exe = exe.canonicalize().unwrap_or(exe);

    let staging = archive.with_extension("extract");
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging).map_err(|e| e.to_string())?;
    let tar_gz = File::open(archive).map_err(|e| e.to_string())?;
    tar::Archive::new(flate2::read::GzDecoder::new(tar_gz))
        .unpack(&staging)
        .map_err(|e| format!("Could not unpack update: {}", e))?;
    let new_app = staging.join("OmniTree.app");
    let new_bin = new_app.join("Contents/MacOS/omnitree");
    if !new_bin.is_file() {
        return Err("Update archive does not contain OmniTree.app".into());
    }

    let Some(bundle) = find_app_bundle(&exe) else {
        // Bare binary (e.g. run from a terminal): replace just the executable.
        self_replace::self_replace(&new_bin).map_err(|e| e.to_string())?;
        std::process::Command::new(&exe)
            .spawn()
            .map_err(|e| format!("Updated, but could not restart: {}", e))?;
        return Ok(());
    };

    // Swap bundles inside the same directory so the renames are atomic and same-volume.
    let parent = bundle.parent().ok_or("Invalid bundle location")?;
    let pid = std::process::id();
    let incoming = parent.join(format!(".OmniTree-incoming-{}.app", pid));
    let backup = parent.join(format!(".OmniTree-old-{}.app", pid));
    let copy = std::process::Command::new("/usr/bin/ditto")
        .arg(&new_app)
        .arg(&incoming)
        .status()
        .map_err(|e| e.to_string())?;
    if !copy.success() {
        let _ = fs::remove_dir_all(&incoming);
        return Err(format!(
            "No permission to update {}. Move OmniTree to a folder you can write to, or download it manually.",
            bundle.display()
        ));
    }
    fs::rename(&bundle, &backup).map_err(|e| {
        let _ = fs::remove_dir_all(&incoming);
        format!("Could not replace {}: {}", bundle.display(), e)
    })?;
    if let Err(e) = fs::rename(&incoming, &bundle) {
        let _ = fs::rename(&backup, &bundle); // roll back
        let _ = fs::remove_dir_all(&incoming);
        return Err(format!("Could not install update: {}", e));
    }
    let _ = fs::remove_dir_all(&backup);
    let _ = fs::remove_dir_all(&staging);
    std::process::Command::new("/usr/bin/open")
        .arg("-n")
        .arg(&bundle)
        .spawn()
        .map_err(|e| format!("Updated, but could not restart: {}", e))?;
    Ok(())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn install(_file: &Path) -> Result<(), String> {
    Err("Self-update is not supported on this platform".into())
}

/// `/Applications/OmniTree.app/Contents/MacOS/omnitree` -> `/Applications/OmniTree.app`
#[cfg_attr(windows, allow(dead_code))]
fn find_app_bundle(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    let bundle = contents.parent()?;
    let ok = macos.file_name()? == "MacOS"
        && contents.file_name()? == "Contents"
        && bundle.extension()? == "app";
    ok.then(|| bundle.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_parsing_and_ordering() {
        assert_eq!(parse_version("v1.2.3"), Some((1, 2, 3, true)));
        assert_eq!(parse_version("0.2"), Some((0, 2, 0, true)));
        assert!(parse_version("v1.0.0").unwrap() > parse_version("v1.0.0-rc.1").unwrap());
        assert!(parse_version("v0.10.0").unwrap() > parse_version("0.9.9").unwrap());
        assert!(parse_version("nightly").is_none());
        assert!(parse_version("1.2.3.4").is_none());
        assert_eq!(parse_version("1.2.3+build5"), Some((1, 2, 3, true)));
    }

    #[test]
    fn checksum_file_parsing() {
        let h = "a".repeat(64);
        assert_eq!(parse_checksum(&format!("\u{feff}{}  OmniTree.exe\r\n", h.to_uppercase())), Some(h.clone()));
        assert_eq!(parse_checksum(&format!("{} *file", h)), Some(h));
        assert_eq!(parse_checksum("nope"), None);
        assert_eq!(parse_checksum(""), None);
    }

    #[test]
    fn only_release_downloads_from_own_repo_are_allowed() {
        assert!(validate_url(&format!("https://github.com/{}/releases/download/v1/x.exe", REPO)).is_ok());
        assert!(validate_url("https://evil.example/x.exe").is_err());
        assert!(validate_url(&format!("http://github.com/{}/releases/download/v1/x.exe", REPO)).is_err());
    }

    #[test]
    fn finds_app_bundle() {
        assert_eq!(
            find_app_bundle(Path::new("/Applications/OmniTree.app/Contents/MacOS/omnitree")),
            Some(PathBuf::from("/Applications/OmniTree.app"))
        );
        assert_eq!(find_app_bundle(Path::new("/usr/local/bin/omnitree")), None);
    }

    /// Hits the real GitHub API. Run with `cargo test -- --ignored live_`.
    #[test]
    #[ignore]
    fn live_update_check_reports_a_clear_result() {
        match check() {
            Ok(o) => eprintln!("check ok: {:?}", o),
            Err(e) => {
                eprintln!("check error: {}", e);
                assert!(!e.is_empty());
            }
        }
    }
    #[test]
    fn sha256_hex_matches_known_vector() {
        assert_eq!(
            hex(&Sha256::digest(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
