pub mod mounts;
pub mod parallel;
#[cfg(windows)]
pub mod windows;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(test)]
mod tests;

use crate::arena::DriveArena;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

pub struct ScanProgress {
    pub scanned_items: AtomicU64,
    /// Directories or entries that could not be read (permissions, races, etc.).
    pub skipped_errors: AtomicU64,
    pub cancel_flag: AtomicBool,
}

impl ScanProgress {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            scanned_items: AtomicU64::new(0),
            skipped_errors: AtomicU64::new(0),
            cancel_flag: AtomicBool::new(false),
        })
    }

    #[inline]
    pub fn is_cancelled(&self) -> bool {
        self.cancel_flag.load(Ordering::Relaxed)
    }
}

pub const CANCELLED: &str = "Scan cancelled";

/// Scans `target` on the calling thread. Never panics: internal panics are
/// reported as `Err`, and a cancelled scan returns `Err(CANCELLED)` instead of a partial tree.
pub fn scan_path(target: &Path, progress: Arc<ScanProgress>) -> Result<DriveArena, String> {
    let target = target.to_path_buf();
    let p = progress.clone();
    let result = std::panic::catch_unwind(move || scan_path_inner(&target, p));
    let result = match result {
        Ok(r) => r,
        Err(_) => Err("Internal error while scanning (the scanner panicked)".to_string()),
    };
    if progress.is_cancelled() {
        return Err(CANCELLED.to_string());
    }
    result
}

fn scan_path_inner(target: &Path, progress: Arc<ScanProgress>) -> Result<DriveArena, String> {
    let start = Instant::now();

    match std::fs::metadata(target) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Err(format!("{} is not a directory", target.display())),
        Err(e) => return Err(format!("Cannot access {}: {}", target.display(), e)),
    }

    #[allow(unused_mut, unused_variables)]
    let mut fallback_reason: Option<String> = None;

    #[cfg(windows)]
    {
        // If scanning a root volume like "C:\", try Direct Raw NTFS $MFT first!
        if let Some(drive_letter) = extract_windows_root_drive(target) {
            match windows::scan_ntfs_mft(drive_letter, target, progress.clone()) {
                Ok(mut arena) => {
                    arena.scan_duration_ms = start.elapsed().as_millis();
                    return Ok(arena);
                }
                Err(_) if progress.is_cancelled() => return Err(CANCELLED.to_string()),
                // Not admin / not NTFS: use the portable scanner below, but tell the user why.
                Err(e) => {
                    progress.scanned_items.store(0, Ordering::Relaxed);
                    fallback_reason = Some(e);
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        let mut arena = macos::scan_apfs_bulk(target, progress)?;
        arena.scan_duration_ms = start.elapsed().as_millis();
        return Ok(arena);
    }

    // Universal multi-threaded Rayon work-stealing fallback (Non-admin Windows, subfolders, exFAT, Linux)
    #[allow(unreachable_code)]
    {
        let mut arena = parallel::scan_parallel(target, progress)?;
        arena.scan_duration_ms = start.elapsed().as_millis();
        if let Some(reason) = fallback_reason {
            arena.scanner_backend = format!("{}; raw $MFT unavailable: {}", arena.scanner_backend, reason);
        }
        Ok(arena)
    }
}
/// Returns `(total_bytes, free_bytes)` of the volume that contains `path`.
pub fn volume_space(path: &Path) -> Option<(u64, u64)> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
        let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut free) };
        if ok == 0 || total == 0 {
            return None;
        }
        Some((total, free))
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
            return None;
        }
        let frag = st.f_frsize as u64;
        let total = (st.f_blocks as u64).saturating_mul(frag);
        if total == 0 {
            return None;
        }
        Some((total, (st.f_bavail as u64).saturating_mul(frag)))
    }
}

#[cfg(windows)]
fn extract_windows_root_drive(path: &Path) -> Option<char> {
    let s = path.to_str()?;
    let bytes = s.as_bytes();
    if (bytes.len() == 2 && bytes[1] == b':')
        || (bytes.len() == 3 && bytes[1] == b':' && (bytes[2] == b'\\' || bytes[2] == b'/'))
    {
        let c = (bytes[0] as char).to_ascii_uppercase();
        if c.is_ascii_alphabetic() {
            return Some(c);
        }
    }
    None
}