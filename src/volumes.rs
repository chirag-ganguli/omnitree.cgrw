//! Enumerates scannable volumes (internal disks, USB/Thunderbolt drives, SD cards,
//! network shares) and watches for drives being plugged in or removed.

use crossbeam_channel::{unbounded, Receiver};
use std::path::PathBuf;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum VolumeKind {
    Internal,
    External,
    Removable,
    Network,
    Optical,
    Home,
    Other,
}

impl VolumeKind {
    pub fn label(self) -> &'static str {
        match self {
            VolumeKind::Internal => "Internal",
            VolumeKind::External => "External",
            VolumeKind::Removable => "Removable",
            VolumeKind::Network => "Network",
            VolumeKind::Optical => "Optical",
            VolumeKind::Home => "Home folder",
            VolumeKind::Other => "Other",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            VolumeKind::Internal => "🖴",
            VolumeKind::External | VolumeKind::Removable => "🔌",
            VolumeKind::Network => "🌐",
            VolumeKind::Optical => "💿",
            VolumeKind::Home => "🏠",
            VolumeKind::Other => "📁",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct VolumeInfo {
    pub path: PathBuf,
    /// Volume name as shown by the OS (may be empty).
    pub name: String,
    /// File system type, e.g. "NTFS", "exFAT", "apfs".
    pub fs_type: String,
    pub kind: VolumeKind,
    pub total_bytes: Option<u64>,
}

impl VolumeInfo {
    /// One-line description for the drive picker, e.g. `🔌 E:\  Samsung T7 · External · exFAT · 931.51 GB`.
    pub fn display(&self) -> String {
        let mut parts = vec![self.kind.label().to_string()];
        if !self.fs_type.is_empty() {
            parts.push(self.fs_type.clone());
        }
        if let Some(t) = self.total_bytes {
            parts.push(crate::app::format_bytes(t));
        }
        let name = if self.name.is_empty() {
            String::new()
        } else {
            format!("  {}", self.name)
        };
        format!(
            "{} {}{}  ·  {}",
            self.kind.icon(),
            self.path.display(),
            name,
            parts.join(" · ")
        )
    }
}

/// Lists volumes currently available for scanning.
pub fn list_volumes() -> Vec<VolumeInfo> {
    let mut v = platform::list();
    if let Some(home) = home_dir() {
        if !v.iter().any(|x| x.path == home) {
            v.push(VolumeInfo {
                path: home,
                name: String::new(),
                fs_type: String::new(),
                kind: VolumeKind::Home,
                total_bytes: None,
            });
        }
    }
    v
}

fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    let var = "USERPROFILE";
    #[cfg(not(windows))]
    let var = "HOME";
    std::env::var_os(var).map(PathBuf::from).filter(|p| p.is_dir())
}

/// Spawns a low-cost background watcher. It sends a fresh volume list whenever a drive
/// is mounted or unmounted, then calls `on_change` (used to wake the UI).
pub fn watch_volumes(on_change: impl Fn() + Send + 'static) -> Receiver<Vec<VolumeInfo>> {
    let (tx, rx) = unbounded();
    std::thread::Builder::new()
        .name("volume-watcher".into())
        .spawn(move || {
            let mut last = platform::signature();
            loop {
                std::thread::sleep(Duration::from_secs(2));
                let sig = platform::signature();
                if sig != last {
                    last = sig;
                    // Give the OS a moment to finish mounting before querying labels.
                    std::thread::sleep(Duration::from_millis(500));
                    if tx.send(list_volumes()).is_err() {
                        return; // UI is gone
                    }
                    on_change();
                }
            }
        })
        .expect("failed to spawn volume watcher");
    rx
}

#[cfg(windows)]
mod platform {
    use super::{VolumeInfo, VolumeKind};
    use std::path::PathBuf;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Ioctl::{
        PropertyStandardQuery, StorageDeviceProperty, IOCTL_STORAGE_QUERY_PROPERTY,
        STORAGE_DEVICE_DESCRIPTOR, STORAGE_PROPERTY_QUERY,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;

    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    const DRIVE_REMOTE: u32 = 4;
    const DRIVE_CDROM: u32 = 5;
    // STORAGE_BUS_TYPE values
    const BUS_USB: i32 = 7;
    const BUS_1394: i32 = 4;
    const BUS_SD: i32 = 12;
    const BUS_MMC: i32 = 13;

    /// Bitmask of drive letters; cheap enough to poll.
    pub fn signature() -> u64 {
        unsafe { GetLogicalDrives() as u64 }
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    pub fn list() -> Vec<VolumeInfo> {
        let mask = unsafe { GetLogicalDrives() };
        let mut out = Vec::new();
        for i in 0..26u32 {
            if mask & (1 << i) == 0 {
                continue;
            }
            let letter = (b'A' + i as u8) as char;
            let root = format!("{}:\\", letter);
            let root_w = wide(&root);
            let drive_type = unsafe { GetDriveTypeW(root_w.as_ptr()) };

            let mut kind = match drive_type {
                DRIVE_REMOVABLE => VolumeKind::Removable,
                DRIVE_FIXED => VolumeKind::Internal,
                DRIVE_REMOTE => VolumeKind::Network,
                DRIVE_CDROM => VolumeKind::Optical,
                _ => VolumeKind::Other,
            };
            // USB hard drives / SSDs report DRIVE_FIXED; ask the storage stack which bus they use.
            if kind == VolumeKind::Internal && is_external_bus(letter) {
                kind = VolumeKind::External;
            }

            // Querying a disconnected network share or an empty optical drive can block for
            // seconds, so only read labels from local disks.
            let (name, fs_type) = if matches!(
                kind,
                VolumeKind::Internal | VolumeKind::External | VolumeKind::Removable
            ) {
                volume_label(&root_w)
            } else {
                (String::new(), String::new())
            };
            // Card readers with no card inserted show up as removable with no file system.
            if kind == VolumeKind::Removable && fs_type.is_empty() {
                continue;
            }
            let path = PathBuf::from(&root);
            let total_bytes = if matches!(kind, VolumeKind::Network | VolumeKind::Optical) {
                None
            } else {
                crate::scanner::volume_space(&path).map(|(t, _)| t)
            };
            out.push(VolumeInfo {
                path,
                name,
                fs_type,
                kind,
                total_bytes,
            });
        }
        out
    }

    fn volume_label(root_w: &[u16]) -> (String, String) {
        let mut name = [0u16; 261];
        let mut fs = [0u16; 261];
        let ok = unsafe {
            GetVolumeInformationW(
                root_w.as_ptr(),
                name.as_mut_ptr(),
                name.len() as u32,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                fs.as_mut_ptr(),
                fs.len() as u32,
            )
        };
        if ok == 0 {
            return (String::new(), String::new());
        }
        let s = |b: &[u16]| {
            let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
            String::from_utf16_lossy(&b[..end])
        };
        (s(&name), s(&fs))
    }

    fn is_external_bus(letter: char) -> bool {
        let dev = wide(&format!("\\\\.\\{}:", letter));
        // Zero access rights: allowed without admin, enough for IOCTL_STORAGE_QUERY_PROPERTY.
        let h = unsafe {
            CreateFileW(
                dev.as_ptr(),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            return false;
        }
        let query = STORAGE_PROPERTY_QUERY {
            PropertyId: StorageDeviceProperty,
            QueryType: PropertyStandardQuery,
            AdditionalParameters: [0],
        };
        let mut buf = [0u8; 1024];
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                h,
                IOCTL_STORAGE_QUERY_PROPERTY,
                &query as *const _ as *const _,
                std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
                buf.as_mut_ptr() as *mut _,
                buf.len() as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        unsafe { CloseHandle(h) };
        if ok == 0 || (returned as usize) < std::mem::size_of::<STORAGE_DEVICE_DESCRIPTOR>() {
            return false;
        }
        let desc: STORAGE_DEVICE_DESCRIPTOR =
            unsafe { std::ptr::read_unaligned(buf.as_ptr() as *const _) };
        matches!(desc.BusType, BUS_USB | BUS_1394 | BUS_SD | BUS_MMC) || desc.RemovableMedia != 0
    }
}

#[cfg(unix)]
mod platform {
    use super::{VolumeInfo, VolumeKind};
    use crate::scanner::mounts::{list_mounts, MountEntry};
    use std::path::{Path, PathBuf};

    pub fn signature() -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for m in list_mounts() {
            m.mount_point.hash(&mut h);
        }
        h.finish()
    }

    pub fn list() -> Vec<VolumeInfo> {
        let mounts = list_mounts();
        let mut out = vec![VolumeInfo {
            path: PathBuf::from("/"),
            name: if cfg!(target_os = "macos") {
                "Macintosh HD".into()
            } else {
                String::new()
            },
            fs_type: mounts
                .iter()
                .find(|m| m.mount_point == Path::new("/"))
                .map(|m| m.fs_type.clone())
                .unwrap_or_default(),
            kind: VolumeKind::Internal,
            total_bytes: crate::scanner::volume_space(Path::new("/")).map(|(t, _)| t),
        }];
        for m in mounts.iter().filter(|m| is_user_volume(m)) {
            out.push(VolumeInfo {
                path: m.mount_point.clone(),
                name: m
                    .mount_point
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                fs_type: m.fs_type.clone(),
                kind: if !m.is_local {
                    VolumeKind::Network
                } else if m.is_removable {
                    VolumeKind::Removable
                } else {
                    VolumeKind::External
                },
                total_bytes: crate::scanner::volume_space(&m.mount_point).map(|(t, _)| t),
            });
        }
        out
    }

    /// Mounts a user would think of as "a drive": external disks, SD cards, network shares.
    fn is_user_volume(m: &MountEntry) -> bool {
        let p = &m.mount_point;
        if p == Path::new("/") {
            return false;
        }
        #[cfg(target_os = "macos")]
        {
            p.starts_with("/Volumes")
                && p.parent() == Some(Path::new("/Volumes"))
                && !m.is_dont_browse
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = m.is_dont_browse;
            ["/media", "/mnt", "/run/media"]
                .iter()
                .any(|base| p.starts_with(base) && p != Path::new(base))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_the_system_volume_as_internal() {
        let vols = list_volumes();
        #[cfg(windows)]
        let sys = PathBuf::from(format!(
            "{}\\",
            std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into())
        ));
        #[cfg(not(windows))]
        let sys = PathBuf::from("/");
        let v = vols.iter().find(|v| v.path == sys).expect("system volume listed");
        assert!(matches!(v.kind, VolumeKind::Internal | VolumeKind::External), "{v:?}");
        assert!(v.total_bytes.unwrap_or(0) > 0);
        assert!(v.display().contains(&sys.display().to_string()));
        for v in &vols {
            eprintln!("{}", v.display());
        }
    }

    #[test]
    fn display_includes_name_kind_and_fs() {
        let v = VolumeInfo {
            path: PathBuf::from("E:\\"),
            name: "Samsung T7".into(),
            fs_type: "exFAT".into(),
            kind: VolumeKind::External,
            total_bytes: Some(1024 * 1024 * 1024),
        };
        let d = v.display();
        assert!(d.contains("Samsung T7") && d.contains("External") && d.contains("exFAT") && d.contains("1.00 GB"), "{d}");
    }
}