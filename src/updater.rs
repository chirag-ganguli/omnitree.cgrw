//! Self-update from GitHub Releases.
//!
//! The updater never calls the GitHub REST API. Unauthenticated API calls are limited to
//! 60 per hour per public IP, and ISPs that put many customers behind one shared IP
//! (carrier-grade NAT, common on mobile and fibre networks) exhaust that quickly.
//! Instead, CI publishes a small `update.json` manifest as a release asset, and the app
//! downloads it like any other release file:
//!
//! * Tagged builds (`OMNITREE_CHANNEL=stable`, set by CI for `v*` tags) and local `dev`
//!   builds read `releases/latest/download/update.json` (newest non-prerelease) and
//!   compare versions.
//! * Rolling builds from `main` (`OMNITREE_CHANNEL=nightly`) read
//!   `releases/download/nightly/update.json` and compare commits.
//! * Local builds (`dev`) never check automatically on startup.
//!
//! The manifest lists the SHA-256 of every asset; each download must match it.
//! Nothing is installed without the user clicking "Update now".

use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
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

/// Name of the release asset written by CI (see `.github/workflows/release.yaml`).
const MANIFEST_NAME: &str = "update.json";

/// Largest download we accept (guards against a misbehaving server).
const MAX_DOWNLOAD: u64 = 512 * 1024 * 1024;
const MAX_MANIFEST: u64 = 256 * 1024;

/// `update.json`, schema 1.
#[derive(Debug, Clone, Deserialize)]
struct Manifest {
    schema: u32,
    version: String,
    tag: String,
    #[serde(default)]
    commit: String,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    page_url: String,
    #[serde(default)]
    assets: BTreeMap<String, ManifestAsset>,
}

#[derive(Debug, Clone, Deserialize)]
struct ManifestAsset {
    sha256: String,
    #[serde(default)]
    size: u64,
}

#[derive(Debug, Clone)]
struct Package {
    url: String,
    file_name: String,
    sha256: String,
    size: u64,
}

#[derive(Debug, Clone)]
pub struct UpdateInfo {
    /// Human readable, e.g. "v0.2.0" or "Latest build (a1b2c3d)".
    pub version_label: String,
    pub notes: String,
    pub page_url: String,
    package: Option<Package>,
}

impl UpdateInfo {
    /// False when there is no package for this platform; the UI then offers the release page.
    pub fn can_self_install(&self) -> bool {
        self.package.is_some()
    }

    pub fn download_size(&self) -> Option<u64> {
        self.package.as_ref().map(|p| p.size).filter(|&s| s > 0)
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

fn manifest_url() -> String {
    if CHANNEL == "nightly" {
        format!("https://github.com/{}/releases/download/nightly/{}", REPO, MANIFEST_NAME)
    } else {
        format!("https://github.com/{}/releases/latest/download/{}", REPO, MANIFEST_NAME)
    }
}

fn describe_http_error(e: ureq::Error) -> String {
    match e {
        ureq::Error::StatusCode(404) => format!(
            "No update information found at github.com/{}. Either nothing has been released yet, \
             or the repository is private.",
            REPO
        ),
        ureq::Error::StatusCode(403) | ureq::Error::StatusCode(429) => {
            "GitHub is temporarily refusing requests from your network. Try again in a few minutes.".into()
        }
        ureq::Error::StatusCode(code) => format!("GitHub returned HTTP {}", code),
        ureq::Error::Timeout(_) => "Timed out contacting GitHub. Check your connection.".into(),
        other => format!("Could not reach GitHub: {}", other),
    }
}

fn fetch_manifest() -> Result<Manifest, String> {
    let mut resp = agent()
        .get(&manifest_url())
        .call()
        .map_err(describe_http_error)?;
    let text = resp
        .body_mut()
        .with_config()
        .limit(MAX_MANIFEST)
        .read_to_string()
        .map_err(|e| format!("Could not read update information: {}", e))?;
    parse_manifest(&text)
}

fn parse_manifest(text: &str) -> Result<Manifest, String> {
    let m: Manifest = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("Update information is malformed: {}", e))?;
    if m.schema != 1 {
        return Err(format!(
            "This version of OmniTree can't read the new update format (schema {}). \
             Please download the latest release manually.",
            m.schema
        ));
    }
    if !is_safe_tag(&m.tag) {
        return Err("Update information contains an invalid release tag".into());
    }
    Ok(m)
}

/// Tags are spliced into download URLs, so only allow plain tag characters.
fn is_safe_tag(tag: &str) -> bool {
    !tag.is_empty()
        && tag.len() <= 64
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+'))
}

/// Blocking; call from a background thread. Makes exactly one HTTP request.
pub fn check() -> Result<CheckOutcome, String> {
    let m = fetch_manifest()?;

    if CHANNEL == "nightly" {
        if let Some(commit) = COMMIT {
            if !m.commit.is_empty() && m.commit.eq_ignore_ascii_case(commit) {
                return Ok(CheckOutcome::UpToDate);
            }
        }
        let short: String = m.commit.chars().take(7).collect();
        let label = if short.is_empty() {
            "Latest build".to_string()
        } else {
            format!("Latest build ({})", short)
        };
        return Ok(CheckOutcome::Available(to_info(m, label)));
    }

    match (parse_version(&m.version), parse_version(CURRENT_VERSION)) {
        (Some(remote), Some(local)) if remote > local => {
            let label = format!("v{}", m.version.trim_start_matches(['v', 'V']));
            Ok(CheckOutcome::Available(to_info(m, label)))
        }
        (Some(_), Some(_)) => Ok(CheckOutcome::UpToDate),
        _ => Err(format!("Unrecognised release version '{}'", m.version)),
    }
}

fn to_info(m: Manifest, version_label: String) -> UpdateInfo {
    let package = package_asset_name().and_then(|name| {
        let a = m.assets.get(name)?;
        let sha256 = a.sha256.trim().to_ascii_lowercase();
        if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None; // treat a bad checksum as "can't self-install"
        }
        Some(Package {
            url: format!("https://github.com/{}/releases/download/{}/{}", REPO, m.tag, name),
            file_name: name.to_string(),
            sha256,
            size: a.size,
        })
    });
    let mut notes = m.notes;
    if notes.chars().count() > 4000 {
        notes = notes.chars().take(4000).collect::<String>() + "\n...";
    }
    let page_url = if m.page_url.starts_with(&format!("https://github.com/{}/", REPO)) {
        m.page_url
    } else {
        format!("https://github.com/{}/releases/tag/{}", REPO, m.tag)
    };
    UpdateInfo {
        version_label,
        notes,
        page_url,
        package,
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

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

fn download(url: &str, dest: &Path, progress: &DownloadProgress) -> Result<String, String> {
    validate_url(url)?;
    let mut resp = agent().get(url).call().map_err(describe_http_error)?;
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

/// Downloads, verifies and installs the update. On success the new version has been
/// started (or its installer launched) and the caller should close this instance.
/// Blocking; call from a background thread.
pub fn download_and_install(info: &UpdateInfo, progress: &DownloadProgress) -> Result<(), String> {
    let Some(pkg) = &info.package else {
        return Err("No installable package for this platform".into());
    };

    let dir = update_dir();
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| format!("Cannot create {}: {}", dir.display(), e))?;
    let file = dir.join(&pkg.file_name);

    let actual = download(&pkg.url, &file, progress)?;
    if actual != pkg.sha256 {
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

    fn sample_manifest(tag: &str, sha: &str) -> String {
        format!(
            r#"{{"schema":1,"version":"0.2.0","tag":"{tag}","commit":"abcdef1234567","channel":"stable",
               "notes":"- Fix things","page_url":"https://github.com/{REPO}/releases/tag/{tag}",
               "assets":{{
                 "OmniTree-windows-x64.exe":{{"sha256":"{sha}","size":10}},
                 "OmniTree-windows-x64-setup.exe":{{"sha256":"{sha}","size":20}},
                 "OmniTree-macos-universal.app.tar.gz":{{"sha256":"{sha}","size":30}}
               }}}}"#
        )
    }

    #[test]
    fn manifest_parses_and_builds_release_urls() {
        let sha = "A".repeat(64);
        let m = parse_manifest(&format!("\u{feff}{}", sample_manifest("v0.2.0", &sha))).unwrap();
        assert_eq!(m.version, "0.2.0");
        let info = to_info(m, "v0.2.0".into());
        #[cfg(any(windows, target_os = "macos"))]
        {
            let pkg = info.package.as_ref().expect("package for this platform");
            assert!(pkg
                .url
                .starts_with(&format!("https://github.com/{}/releases/download/v0.2.0/", REPO)));
            assert!(validate_url(&pkg.url).is_ok());
            assert_eq!(pkg.sha256, "a".repeat(64), "checksum is normalised to lowercase");
            assert!(info.download_size().is_some());
        }
        assert!(info.page_url.ends_with("/releases/tag/v0.2.0"));
    }

    #[test]
    fn manifest_rejects_unsafe_tags_bad_schema_and_bad_checksums() {
        let sha = "a".repeat(64);
        assert!(parse_manifest(&sample_manifest("../../evil", &sha)).is_err());
        assert!(parse_manifest(&sample_manifest("v1?x=1", &sha)).is_err());
        assert!(parse_manifest(r#"{"schema":2,"version":"9.0.0","tag":"v9.0.0"}"#).is_err());
        assert!(parse_manifest("not json").is_err());
        let m = parse_manifest(&sample_manifest("v0.2.0", "nothex")).unwrap();
        assert!(!to_info(m, "v0.2.0".into()).can_self_install());
    }

    #[test]
    fn foreign_page_urls_are_replaced() {
        let sha = "a".repeat(64);
        let text = sample_manifest("v0.2.0", &sha).replace(
            &format!("https://github.com/{}/releases/tag/v0.2.0", REPO),
            "https://evil.example/",
        );
        let info = to_info(parse_manifest(&text).unwrap(), "v0.2.0".into());
        assert_eq!(info.page_url, format!("https://github.com/{}/releases/tag/v0.2.0", REPO));
    }

    #[test]
    fn manifest_urls_avoid_the_rate_limited_api() {
        let u = manifest_url();
        assert!(u.starts_with(&format!("https://github.com/{}/releases/", REPO)), "{u}");
        assert!(!u.contains("api.github.com"));
        assert!(u.ends_with("/update.json"));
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

    /// Downloads the real update manifest from GitHub. Run with `cargo test -- --ignored live_`.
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
