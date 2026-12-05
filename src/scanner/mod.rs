pub mod parallel;
#[cfg(windows)]
pub mod windows;
#[cfg(target_os = "macos")]
pub mod macos;

use crate::arena::DriveArena;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

pub struct ScanProgress {
    pub scanned_items: AtomicU64,
    pub cancel_flag: AtomicBool,
}

impl ScanProgress {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            scanned_items: AtomicU64::new(0),
            cancel_flag: AtomicBool::new(false),
        })
    }

    #[inline]
    pub fn is_cancelled(&self) -> bool {
        self.cancel_flag.load(Ordering::Relaxed)
    }
}

pub fn list_available_roots() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        let mut drives = Vec::new();
        let mask = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
        for i in 0..26 {
            if (mask & (1 << i)) != 0 {
                let letter = (b'A' + i) as char;
                drives.push(PathBuf::from(format!("{}:\\", letter)));
            }
        }
        drives
    }
    #[cfg(not(windows))]
    {
        let mut roots = vec![PathBuf::from("/")];
        if let Ok(entries) = std::fs::read_dir("/Volumes") {
            for e in entries.flatten() {
                roots.push(e.path());
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            roots.push(PathBuf::from(home));
        }
        roots
    }
}

pub fn scan_path(target: &Path, progress: Arc<ScanProgress>) -> Result<DriveArena, String> {
    let start = Instant::now();

    #[cfg(windows)]
    {
        // If scanning a root volume like "C:\", try Direct Raw NTFS $MFT first!
        if let Some(drive_letter) = extract_windows_root_drive(target) {
            if let Ok(mut arena) = windows::scan_ntfs_mft(drive_letter, target, progress.clone()) {
                arena.scan_duration_ms = start.elapsed().as_millis();
                return Ok(arena);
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
        Ok(arena)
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