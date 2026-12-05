//! Mount table access for macOS and Linux.
//!
//! Used for two things: listing attached drives, and keeping a scan on a single
//! file system (like `du -x`) so that scanning `/` doesn't also walk every external,
//! network or pseudo file system mounted underneath it.

use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
#[cfg_attr(windows, allow(dead_code))]
pub struct MountEntry {
    pub mount_point: PathBuf,
    pub fs_type: String,
    pub is_local: bool,
    pub is_removable: bool,
    /// macOS: hidden from Finder (system volumes such as VM, Preboot).
    pub is_dont_browse: bool,
}

/// Mount points strictly inside `root` that belong to a different file system.
/// Paths are re-based onto `root` exactly as given, so they compare equal to the
/// paths the scanners build by joining directory entry names.
pub fn foreign_mounts_under(root: &Path) -> Vec<PathBuf> {
    let canonical = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut out: Vec<PathBuf> = list_mounts()
        .into_iter()
        .filter_map(|m| {
            let rel = m.mount_point.strip_prefix(&canonical).ok()?;
            if rel.as_os_str().is_empty() {
                None // the scan root's own mount
            } else {
                Some(root.join(rel))
            }
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

#[cfg(target_os = "macos")]
pub fn list_mounts() -> Vec<MountEntry> {
    use std::ffi::CStr;
    const MNT_REMOVABLE: u32 = 0x0000_0200;
    const MNT_LOCAL: u32 = 0x0000_1000;
    const MNT_DONTBROWSE: u32 = 0x0010_0000;

    // getfsstat fills a caller-owned buffer, so it is safe to call from several threads
    // (getmntinfo returns a shared static buffer). MNT_NOWAIT: use cached data and never
    // block on unresponsive network mounts.
    let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    if count <= 0 {
        return Vec::new();
    }
    let cap = count as usize + 8; // room for mounts appearing between the two calls
    let mut buf: Vec<libc::statfs> = Vec::with_capacity(cap);
    let bytes = (cap * std::mem::size_of::<libc::statfs>()) as libc::c_int;
    let n = unsafe { libc::getfsstat(buf.as_mut_ptr(), bytes, libc::MNT_NOWAIT) };
    if n <= 0 {
        return Vec::new();
    }
    unsafe { buf.set_len((n as usize).min(cap)) };
    buf.iter()
        .map(|s| {
            let on = unsafe { CStr::from_ptr(s.f_mntonname.as_ptr()) };
            let ty = unsafe { CStr::from_ptr(s.f_fstypename.as_ptr()) };
            MountEntry {
                mount_point: PathBuf::from(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(
                    on.to_bytes(),
                )),
                fs_type: ty.to_string_lossy().into_owned(),
                is_local: s.f_flags & MNT_LOCAL != 0,
                is_removable: s.f_flags & MNT_REMOVABLE != 0,
                is_dont_browse: s.f_flags & MNT_DONTBROWSE != 0,
            }
        })
        .collect()
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn list_mounts() -> Vec<MountEntry> {
    let Ok(text) = std::fs::read_to_string("/proc/self/mounts") else {
        return Vec::new();
    };
    parse_proc_mounts(&text)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn parse_proc_mounts(text: &str) -> Vec<MountEntry> {
    const NETWORK: &[&str] = &["nfs", "nfs4", "cifs", "smb3", "smbfs", "fuse.sshfs", "9p", "afs"];
    text.lines()
        .filter_map(|line| {
            let mut f = line.split_whitespace();
            let _dev = f.next()?;
            let mp = f.next()?;
            let ty = f.next()?;
            Some(MountEntry {
                mount_point: PathBuf::from(unescape_mount_path(mp)),
                fs_type: ty.to_string(),
                is_local: !NETWORK.contains(&ty),
                is_removable: false,
                is_dont_browse: false,
            })
        })
        .collect()
}

/// `/proc/self/mounts` escapes space, tab, newline and backslash as `\ooo` octal.
#[cfg(any(test, all(unix, not(target_os = "macos"))))]
fn unescape_mount_path(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() {
            let oct = &b[i + 1..i + 4];
            if oct.iter().all(|c| (b'0'..=b'7').contains(c)) {
                let v = (oct[0] - b'0') as u32 * 64 + (oct[1] - b'0') as u32 * 8 + (oct[2] - b'0') as u32;
                if let Ok(v) = u8::try_from(v) {
                    out.push(v);
                    i += 4;
                    continue;
                }
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(windows)]
pub fn list_mounts() -> Vec<MountEntry> {
    // Windows volumes mounted into folders are reparse points, which the scanners
    // already refuse to follow.
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unescapes_octal_sequences() {
        assert_eq!(unescape_mount_path(r"/media/My\040Drive"), "/media/My Drive");
        assert_eq!(unescape_mount_path(r"/a\134b"), r"/a\b");
        assert_eq!(unescape_mount_path(r"/trailing\04"), r"/trailing\04");
        assert_eq!(unescape_mount_path("/plain"), "/plain");
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn parses_proc_mounts() {
        let m = parse_proc_mounts(
            "/dev/sda1 / ext4 rw 0 0\nserver:/x /mnt/nas nfs4 rw 0 0\n/dev/sdb1 /media/u/USB\\040Disk exfat rw 0 0\n",
        );
        assert_eq!(m.len(), 3);
        assert!(!m[1].is_local);
        assert_eq!(m[2].mount_point, PathBuf::from("/media/u/USB Disk"));
    }
}
