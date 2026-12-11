//! Secure deletion: overwrite files before removing them, and overwrite free space.
//!
//! This is separate from the Trash. Nothing here can be undone. Overwriting in place is
//! reliable on most hard drives. It cannot reach copies the drive or system keeps elsewhere
//! (SSD wear levelling, snapshots, backups, cloud copies), which `DISCLAIMER` says plainly.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;

/// Shown with every shred and wipe, the same for every drive.
pub const DISCLAIMER: &str = "Overwriting works on most hard drives. SSDs, encrypted or snapshot-based drives (such as APFS), backups and cloud copies can keep older copies that no program can reach. For a result you can rely on, erase the whole drive with its maker's secure-erase tool, or use full-disk encryption.";

const BUF_LEN: usize = 4 * 1024 * 1024;
/// One filler file during a free-space wipe (also keeps FAT32's 4 GB file limit out of the way).
const FILE_CHUNK: u64 = 256 * 1024 * 1024;
/// Upper bound on tiny files written to refill free records in the NTFS file table.
const TINY_FILES: usize = 300_000;
const TINY_LEN: usize = 400;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pass {
    Fixed(u8),
    Random,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Quick,
    Standard,
    Thorough,
}

impl Method {
    pub const ALL: [Method; 3] = [Method::Quick, Method::Standard, Method::Thorough];

    pub fn label(self) -> &'static str {
        match self {
            Method::Quick => "Quick",
            Method::Standard => "Standard",
            Method::Thorough => "Thorough",
        }
    }

    pub fn detail(self) -> &'static str {
        match self {
            Method::Quick => "1 pass of random data. Fastest, and enough for most drives.",
            Method::Standard => "3 passes: zeros, ones, then random data.",
            Method::Thorough => "7 passes of mixed patterns. Slowest.",
        }
    }

    pub fn passes(self) -> &'static [Pass] {
        match self {
            Method::Quick => &[Pass::Random],
            Method::Standard => &[Pass::Fixed(0x00), Pass::Fixed(0xFF), Pass::Random],
            Method::Thorough => &[
                Pass::Random,
                Pass::Fixed(0x00),
                Pass::Fixed(0xFF),
                Pass::Random,
                Pass::Fixed(0xAA),
                Pass::Fixed(0x55),
                Pass::Random,
            ],
        }
    }

    pub fn pass_count_text(self) -> String {
        let n = self.passes().len();
        format!("{} pass{}", n, if n == 1 { "" } else { "es" })
    }
}

// ----------------------------------------------------------------------------------
// Progress
// ----------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Stage {
    Scanning = 0,
    Overwriting = 1,
    Removing = 2,
    FillingSpace = 3,
    SmallFiles = 4,
    Cleaning = 5,
}

impl Stage {
    fn from_u8(v: u8) -> Stage {
        match v {
            1 => Stage::Overwriting,
            2 => Stage::Removing,
            3 => Stage::FillingSpace,
            4 => Stage::SmallFiles,
            5 => Stage::Cleaning,
            _ => Stage::Scanning,
        }
    }
}

/// Shared between the worker thread and the UI.
pub struct Progress {
    total: AtomicU64,
    done: AtomicU64,
    items: AtomicU64,
    stage: AtomicU8,
    pass: AtomicU64,
    passes: AtomicU64,
    cancel: AtomicBool,
}

impl Progress {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            total: AtomicU64::new(0),
            done: AtomicU64::new(0),
            items: AtomicU64::new(0),
            stage: AtomicU8::new(Stage::Scanning as u8),
            pass: AtomicU64::new(1),
            passes: AtomicU64::new(1),
            cancel: AtomicBool::new(false),
        })
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn set_stage(&self, s: Stage) {
        self.stage.store(s as u8, Ordering::Relaxed);
    }

    fn add(&self, n: u64) {
        self.done.fetch_add(n, Ordering::Relaxed);
    }

    /// 0.0 to 1.0, or `None` while the amount of work isn't known yet.
    pub fn fraction(&self) -> Option<f32> {
        let total = self.total.load(Ordering::Relaxed);
        (total > 0).then(|| (self.done.load(Ordering::Relaxed) as f64 / total as f64).min(1.0) as f32)
    }

    /// Plain-language description of what is happening now.
    pub fn text(&self) -> String {
        let passes = self.passes.load(Ordering::Relaxed);
        match Stage::from_u8(self.stage.load(Ordering::Relaxed)) {
            Stage::Scanning => "Looking through the selected items...".into(),
            Stage::Overwriting => format!(
                "Overwriting files ({} pass{} each)",
                passes,
                if passes == 1 { "" } else { "es" }
            ),
            Stage::Removing => "Removing file names and folders...".into(),
            Stage::FillingSpace => format!(
                "Overwriting free space, pass {} of {}",
                self.pass.load(Ordering::Relaxed),
                passes
            ),
            Stage::SmallFiles => format!(
                "Clearing the drive's file table ({} small files)",
                self.items.load(Ordering::Relaxed)
            ),
            Stage::Cleaning => "Cleaning up temporary files...".into(),
        }
    }
}

// ----------------------------------------------------------------------------------
// Random data
// ----------------------------------------------------------------------------------

/// xoshiro256** seeded from the operating system. Overwrite data only has to be
/// unpredictable and incompressible, which this is, and it is fast enough for NVMe speeds.
struct Rng {
    s: [u64; 4],
}

impl Rng {
    #[allow(clippy::chunks_exact_to_as_chunks)]
    fn new() -> Self {
        let mut seed = [0u8; 32];
        if !os_random(&mut seed) {
            weak_seed(&mut seed);
        }
        let mut s = [0u64; 4];
        for (i, c) in seed.chunks_exact(8).enumerate() {
            s[i] = u64::from_le_bytes(c.try_into().unwrap());
        }
        if s.iter().all(|&x| x == 0) {
            s[0] = 0x9E37_79B9_7F4A_7C15;
        }
        Rng { s }
    }

    fn next(&mut self) -> u64 {
        let result = self.s[1].wrapping_mul(5).rotate_left(7).wrapping_mul(9);
        let t = self.s[1] << 17;
        self.s[2] ^= self.s[0];
        self.s[3] ^= self.s[1];
        self.s[1] ^= self.s[2];
        self.s[0] ^= self.s[3];
        self.s[2] ^= t;
        self.s[3] = self.s[3].rotate_left(45);
        result
    }

    #[allow(clippy::chunks_exact_to_as_chunks)]
    fn fill(&mut self, buf: &mut [u8]) {
        let mut chunks = buf.chunks_exact_mut(8);
        for c in &mut chunks {
            c.copy_from_slice(&self.next().to_le_bytes());
        }
        let rem = chunks.into_remainder();
        if !rem.is_empty() {
            let b = self.next().to_le_bytes();
            rem.copy_from_slice(&b[..rem.len()]);
        }
    }
}

#[cfg(windows)]
fn os_random(buf: &mut [u8]) -> bool {
    use windows_sys::Win32::Security::Cryptography::{BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG};
    unsafe {
        BCryptGenRandom(std::ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG) == 0
    }
}

#[cfg(unix)]
fn os_random(buf: &mut [u8]) -> bool {
    // getentropy accepts at most 256 bytes per call.
    buf.chunks_mut(256)
        .all(|c| unsafe { libc::getentropy(c.as_mut_ptr().cast(), c.len()) == 0 })
}

/// Only used if the OS generator fails: mixes the clock and process id (SplitMix64).
fn weak_seed(buf: &mut [u8]) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1);
    let mut x = now ^ ((std::process::id() as u64) << 32);
    for c in buf.chunks_mut(8) {
        x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = x;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        c.copy_from_slice(&z.to_le_bytes()[..c.len()]);
    }
}

// ----------------------------------------------------------------------------------
// What may never be shredded
// ----------------------------------------------------------------------------------

/// Folders that are never touched, nor anything inside or above them.
fn system_dirs() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = Vec::new();
    #[cfg(windows)]
    for var in ["SystemRoot", "ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"] {
        if let Some(p) = std::env::var_os(var) {
            v.push(PathBuf::from(p));
        }
    }
    #[cfg(target_os = "macos")]
    v.extend(["/System", "/usr", "/bin", "/sbin", "/private", "/Library"].map(PathBuf::from));
    #[cfg(all(unix, not(target_os = "macos")))]
    v.extend(
        ["/usr", "/bin", "/sbin", "/etc", "/boot", "/lib", "/lib64", "/proc", "/sys", "/dev"].map(PathBuf::from),
    );
    v
}

/// Folders that may be cleared out but never removed as a whole (so neither they nor any
/// folder above them can be shredded).
fn keep_dirs() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = Vec::new();
    #[cfg(windows)]
    if let Some(p) = std::env::var_os("USERPROFILE") {
        v.push(PathBuf::from(p));
    }
    #[cfg(unix)]
    if let Some(p) = std::env::var_os("HOME") {
        v.push(PathBuf::from(p));
    }
    #[cfg(target_os = "macos")]
    v.push(PathBuf::from("/Applications"));
    v
}

fn norm(p: &Path) -> PathBuf {
    PathBuf::from(p.to_string_lossy().to_lowercase())
}

/// True for a drive root, a system folder, anything inside or above one, or the home folder
/// and everything above it.
pub fn is_blocked(path: &Path, system: &[PathBuf], keep: &[PathBuf]) -> bool {
    if path.parent().is_none() {
        return true;
    }
    let p = norm(path);
    system.iter().map(|s| norm(s)).any(|s| p.starts_with(&s) || s.starts_with(&p))
        || keep.iter().map(|k| norm(k)).any(|k| k.starts_with(&p))
}

/// Same check using this machine's folders.
pub fn is_blocked_here(path: &Path) -> bool {
    is_blocked(path, &system_dirs(), &keep_dirs())
}

// ----------------------------------------------------------------------------------
// Shredding files and folders
// ----------------------------------------------------------------------------------

#[derive(Default, Debug, Clone)]
pub struct FilesReport {
    pub files: u64,
    pub bytes: u64,
    /// In use, no permission, or unreadable.
    pub failed: u64,
    /// Left alone on purpose: system folders, cloud placeholders and special files.
    pub skipped: u64,
    pub cancelled: bool,
}

enum Kind {
    File(u64),
    Dir,
    /// A symlink or junction. Only the link is removed, never what it points to.
    Link,
    Skip,
}

#[cfg(windows)]
fn is_reparse(md: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    md.file_attributes() & 0x400 != 0
}

#[cfg(not(windows))]
fn is_reparse(_md: &fs::Metadata) -> bool {
    false
}

fn classify(md: &fs::Metadata) -> Kind {
    let ft = md.file_type();
    if ft.is_symlink() {
        Kind::Link
    } else if is_reparse(md) {
        // Other reparse points (cloud placeholders, deduplicated files) are not overwritten:
        // writing to them would download or rewrite data somewhere else.
        if md.is_dir() {
            Kind::Link
        } else {
            Kind::Skip
        }
    } else if ft.is_dir() {
        Kind::Dir
    } else if ft.is_file() {
        Kind::File(md.len())
    } else {
        Kind::Skip
    }
}

#[derive(Default)]
struct Plan {
    files: Vec<(PathBuf, u64)>,
    /// Parents before children.
    dirs: Vec<PathBuf>,
    links: Vec<PathBuf>,
    total_bytes: u64,
    skipped: u64,
    failed: u64,
}

fn collect(root: &Path, plan: &mut Plan, progress: &Progress) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        if progress.is_cancelled() {
            return;
        }
        let md = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => {
                plan.failed += 1;
                continue;
            }
        };
        match classify(&md) {
            Kind::File(len) => {
                plan.total_bytes += len;
                plan.files.push((path, len));
            }
            Kind::Link => plan.links.push(path),
            Kind::Skip => plan.skipped += 1,
            Kind::Dir => {
                match fs::read_dir(&path) {
                    Ok(rd) => stack.extend(rd.flatten().map(|e| e.path())),
                    Err(_) => plan.failed += 1,
                }
                plan.dirs.push(path);
            }
        }
    }
}

fn make_writable(path: &Path) {
    let Ok(md) = fs::symlink_metadata(path) else { return };
    let mut perm = md.permissions();
    if !perm.readonly() {
        return;
    }
    #[cfg(windows)]
    #[allow(clippy::permissions_set_readonly_false)]
    perm.set_readonly(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        perm.set_mode(perm.mode() | 0o200);
    }
    let _ = fs::set_permissions(path, perm);
}

fn is_full(e: &io::Error) -> bool {
    if e.kind() == io::ErrorKind::StorageFull {
        return true;
    }
    #[cfg(windows)]
    return matches!(e.raw_os_error(), Some(112) | Some(39));
    #[cfg(not(windows))]
    return matches!(e.raw_os_error(), Some(28));
}

/// Writes `len` bytes of `pass` from the start of `f`. Checks `room` every 256 MB and
/// reports `StorageFull` when it says no.
fn write_pass(
    f: &mut File,
    len: u64,
    pass: Pass,
    rng: &mut Rng,
    buf: &mut [u8],
    progress: &Progress,
    room: &dyn Fn() -> bool,
) -> io::Result<()> {
    f.seek(SeekFrom::Start(0))?;
    if let Pass::Fixed(b) = pass {
        buf.fill(b);
    }
    let mut left = len;
    let mut since_check = 0u64;
    while left > 0 {
        if progress.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let n = left.min(buf.len() as u64) as usize;
        if pass == Pass::Random {
            rng.fill(&mut buf[..n]);
        }
        f.write_all(&buf[..n])?;
        left -= n as u64;
        progress.add(n as u64);
        since_check += n as u64;
        if since_check >= 256 * 1024 * 1024 {
            since_check = 0;
            if !room() {
                return Err(io::ErrorKind::StorageFull.into());
            }
        }
    }
    Ok(())
}

fn always_room() -> bool {
    true
}

/// Overwrites the file's contents in place with every pass, then empties it.
fn overwrite_file(
    path: &Path,
    len: u64,
    passes: &[Pass],
    rng: &mut Rng,
    buf: &mut [u8],
    progress: &Progress,
) -> io::Result<()> {
    make_writable(path);
    let mut f = OpenOptions::new().write(true).open(path)?;
    for &pass in passes {
        write_pass(&mut f, len, pass, rng, buf, progress, &always_room)?;
        f.sync_all()?;
    }
    f.set_len(0)?;
    f.sync_all()
}

const NAME_CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";

/// Renames to random text of the same length so the old name isn't left in the directory.
/// Returns the new path, or the old one if the rename wasn't possible.
fn scramble(path: &Path, rng: &mut Rng) -> PathBuf {
    let Some(parent) = path.parent() else { return path.to_path_buf() };
    let len = path
        .file_name()
        .map(|n| n.to_string_lossy().chars().count())
        .unwrap_or(8)
        .clamp(1, 100);
    for _ in 0..4 {
        let name: String = (0..len)
            .map(|_| NAME_CHARS[(rng.next() % NAME_CHARS.len() as u64) as usize] as char)
            .collect();
        let new = parent.join(name);
        // rename replaces an existing file, so never pick a name that is taken.
        if fs::symlink_metadata(&new).is_ok() {
            continue;
        }
        return if fs::rename(path, &new).is_ok() { new } else { path.to_path_buf() };
    }
    path.to_path_buf()
}

fn shred_file(path: &Path, len: u64, passes: &[Pass], rng: &mut Rng, buf: &mut [u8], progress: &Progress) -> io::Result<()> {
    overwrite_file(path, len, passes, rng, buf, progress)?;
    let new = scramble(path, rng);
    fs::remove_file(new)
}

fn remove_link(path: &Path) -> io::Result<()> {
    fs::remove_file(path).or_else(|_| fs::remove_dir(path))
}

/// Overwrites and deletes every file under `paths` (files or folders), then removes the
/// emptied folders. Symbolic links and junctions are removed without following them.
pub fn shred_paths(paths: &[PathBuf], method: Method, progress: &Progress) -> FilesReport {
    let passes = method.passes();
    let mut report = FilesReport::default();
    progress.set_stage(Stage::Scanning);
    progress.passes.store(passes.len() as u64, Ordering::Relaxed);

    let (system, keep) = (system_dirs(), keep_dirs());
    let mut plan = Plan::default();
    for p in paths {
        if is_blocked(p, &system, &keep) {
            report.skipped += 1;
            continue;
        }
        collect(p, &mut plan, progress);
    }
    report.skipped += plan.skipped;
    report.failed += plan.failed;
    if progress.is_cancelled() {
        report.cancelled = true;
        return report;
    }

    progress
        .total
        .store(plan.total_bytes.saturating_mul(passes.len() as u64), Ordering::Relaxed);
    progress.set_stage(Stage::Overwriting);
    let mut rng = Rng::new();
    let mut buf = vec![0u8; BUF_LEN];
    for (path, len) in &plan.files {
        if progress.is_cancelled() {
            report.cancelled = true;
            break;
        }
        match shred_file(path, *len, passes, &mut rng, &mut buf, progress) {
            Ok(()) => {
                report.files += 1;
                report.bytes += len;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                report.cancelled = true;
                break;
            }
            Err(_) => report.failed += 1,
        }
    }
    if report.cancelled {
        return report;
    }

    progress.set_stage(Stage::Removing);
    for link in &plan.links {
        if remove_link(link).is_err() {
            report.failed += 1;
        }
    }
    for dir in plan.dirs.iter().rev() {
        let new = scramble(dir, &mut rng);
        // A folder that still has files we couldn't shred is already counted as failed.
        if fs::remove_dir(new).is_err() && report.failed == 0 && report.skipped == 0 {
            report.failed += 1;
        }
    }
    report
}

// ----------------------------------------------------------------------------------
// Wiping free space
// ----------------------------------------------------------------------------------

#[derive(Default, Debug, Clone)]
pub struct WipeReport {
    /// Bytes of free space overwritten in each pass.
    pub bytes: u64,
    pub cancelled: bool,
    pub error: Option<String>,
}

struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(windows)]
fn drive_byte(p: &Path) -> Option<u8> {
    let b = p.to_str()?.as_bytes();
    (b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic()).then(|| b[0].to_ascii_uppercase())
}

#[cfg(windows)]
fn same_volume(a: &Path, b: &Path) -> bool {
    drive_byte(a).is_some() && drive_byte(a) == drive_byte(b)
}

#[cfg(not(windows))]
fn same_volume(_a: &Path, _b: &Path) -> bool {
    true
}

#[cfg(windows)]
fn volume_root(p: &Path) -> Option<PathBuf> {
    drive_byte(p).map(|c| PathBuf::from(format!("{}:\\", c as char)))
}

#[cfg(not(windows))]
fn volume_root(_p: &Path) -> Option<PathBuf> {
    None
}

/// A fresh hidden folder on the same drive as `root`, removed automatically when dropped.
fn make_work_dir(root: &Path, rng: &mut Rng) -> Option<(PathBuf, RemoveOnDrop)> {
    let mut bases: Vec<PathBuf> = volume_root(root).into_iter().collect();
    bases.push(root.to_path_buf());
    bases.push(std::env::temp_dir());
    for base in bases {
        if !same_volume(&base, root) {
            continue;
        }
        let dir = base.join(format!(".omnitree-wipe-{:016x}", rng.next()));
        if fs::create_dir(&dir).is_ok() {
            return Some((dir.clone(), RemoveOnDrop(dir)));
        }
    }
    None
}

/// Fills `dir` with up to `budget` bytes in filler files, repeating every pass over the same
/// files, then (if `tiny > 0`) with many tiny files that refill free file-table records.
/// Returns the bytes written in the first pass.
fn fill_dir(
    dir: &Path,
    passes: &[Pass],
    budget: u64,
    has_room: &dyn Fn() -> bool,
    tiny: usize,
    progress: &Progress,
    rng: &mut Rng,
) -> io::Result<u64> {
    let mut buf = vec![0u8; BUF_LEN];
    let mut files: Vec<(PathBuf, u64)> = Vec::new();
    let mut first_pass = 0u64;

    for (pi, &pass) in passes.iter().enumerate() {
        progress.pass.store(pi as u64 + 1, Ordering::Relaxed);
        progress.set_stage(Stage::FillingSpace);
        if pi == 0 {
            let mut written = 0u64;
            while written < budget {
                if progress.is_cancelled() {
                    return Ok(written);
                }
                if !has_room() {
                    break;
                }
                let path = dir.join(format!("w{:06}.bin", files.len()));
                let Ok(mut f) = File::create_new(&path) else { break };
                let want = FILE_CHUNK.min(budget - written);
                let result = write_pass(&mut f, want, pass, rng, &mut buf, progress, has_room);
                let synced = f.sync_all();
                let len = f.metadata().map(|m| m.len()).unwrap_or(0);
                files.push((path, len));
                written += len;
                match result {
                    Ok(()) => synced?,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => return Ok(written),
                    Err(e) if is_full(&e) => break,
                    Err(e) => return Err(e),
                }
                if len == 0 {
                    break;
                }
            }
            first_pass = written;
        } else {
            for (path, len) in &files {
                let mut f = OpenOptions::new().write(true).open(path)?;
                match write_pass(&mut f, *len, pass, rng, &mut buf, progress, has_room) {
                    Ok(()) => f.sync_all()?,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => return Ok(first_pass),
                    Err(e) if is_full(&e) => break,
                    Err(e) => return Err(e),
                }
            }
        }
    }

    if tiny > 0 && !progress.is_cancelled() {
        progress.set_stage(Stage::SmallFiles);
        let tiny_dir = dir.join("small");
        if fs::create_dir(&tiny_dir).is_ok() {
            let mut data = [0u8; TINY_LEN];
            for i in 0..tiny {
                if progress.is_cancelled() || (i % 256 == 0 && !has_room()) {
                    break;
                }
                rng.fill(&mut data);
                let name = format!("{:016x}", rng.next());
                let Ok(mut f) = File::create_new(tiny_dir.join(name)) else { break };
                if f.write_all(&data).is_err() {
                    break;
                }
                progress.items.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    Ok(first_pass)
}

/// Overwrites the free space of the drive that holds `root`, so files deleted earlier can't be
/// recovered from it. A small safety margin stays free so the system keeps working.
pub fn wipe_free_space(root: &Path, method: Method, progress: &Progress) -> WipeReport {
    let mut report = WipeReport::default();
    let passes = method.passes();
    let mut rng = Rng::new();

    let Some((work, guard)) = make_work_dir(root, &mut rng) else {
        report.error = Some("A temporary folder couldn't be created on this drive.".into());
        return report;
    };
    let Some((_, free0)) = crate::scanner::volume_space(&work) else {
        report.error = Some("The drive's free space couldn't be read.".into());
        return report;
    };
    let reserve = (free0 / 50).clamp(64 << 20, 512 << 20);
    if free0 <= reserve {
        return report; // nothing worth wiping
    }
    let budget = free0 - reserve;
    progress.total.store(budget.saturating_mul(passes.len() as u64), Ordering::Relaxed);
    progress.passes.store(passes.len() as u64, Ordering::Relaxed);

    let probe = work.clone();
    let has_room = move || crate::scanner::volume_space(&probe).is_some_and(|(_, free)| free > reserve / 2);
    let tiny = if cfg!(windows) { TINY_FILES } else { 0 };
    match fill_dir(&work, passes, budget, &has_room, tiny, progress, &mut rng) {
        Ok(n) => report.bytes = n,
        Err(_) => report.error = Some("Writing to the drive failed.".into()),
    }
    progress.set_stage(Stage::Cleaning);
    drop(guard);
    report.cancelled = progress.is_cancelled();
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("omnitree-shred-{}-{}", std::process::id(), name));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn methods_have_the_documented_pass_counts() {
        assert_eq!(Method::Quick.passes(), &[Pass::Random]);
        assert_eq!(Method::Standard.passes().len(), 3);
        assert_eq!(Method::Thorough.passes().len(), 7);
        for m in Method::ALL {
            assert_eq!(*m.passes().last().unwrap(), Pass::Random, "every method ends on random data");
        }
    }

    #[test]
    fn random_fill_covers_odd_lengths_and_is_not_constant() {
        let mut rng = Rng::new();
        let mut buf = vec![0u8; 1003];
        rng.fill(&mut buf);
        assert!(buf.iter().any(|&b| b != 0));
        assert!(buf[1000..].iter().any(|&b| b != 0) || buf[..1000].iter().any(|&b| b != buf[0]));
        let mut other = vec![0u8; 1003];
        rng.fill(&mut other);
        assert_ne!(buf, other);
    }

    #[test]
    fn overwriting_replaces_the_contents_in_place() {
        let d = temp("overwrite");
        let p = d.join("secret.txt");
        let original = vec![b'A'; 10_000];
        fs::write(&p, &original).unwrap();
        // Capture what is on disk after the passes, before the file is emptied.
        let mut rng = Rng::new();
        let mut buf = vec![0u8; BUF_LEN];
        let progress = Progress::new();
        let mut f = OpenOptions::new().write(true).open(&p).unwrap();
        for &pass in Method::Thorough.passes() {
            write_pass(&mut f, 10_000, pass, &mut rng, &mut buf, &progress, &always_room).unwrap();
        }
        drop(f);
        let after = fs::read(&p).unwrap();
        assert_eq!(after.len(), 10_000, "same size");
        assert_ne!(after, original);
        assert!(after.iter().any(|&b| b != 0) && after.iter().filter(|&&b| b == b'A').count() < 200);
        assert_eq!(progress.done.load(Ordering::Relaxed), 70_000, "7 passes of 10,000 bytes");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn shredding_a_folder_removes_everything_in_it() {
        let d = temp("tree");
        let root = d.join("secret");
        fs::create_dir_all(root.join("a").join("b")).unwrap();
        fs::write(root.join("one.bin"), vec![1u8; 5000]).unwrap();
        fs::write(root.join("a").join("two.bin"), vec![2u8; 70_000]).unwrap();
        fs::write(root.join("a").join("b").join("empty"), b"").unwrap();
        let ro = root.join("a").join("readonly.txt");
        fs::write(&ro, b"data").unwrap();
        let mut perm = fs::metadata(&ro).unwrap().permissions();
        perm.set_readonly(true);
        fs::set_permissions(&ro, perm).unwrap();
        fs::write(d.join("keep.txt"), b"neighbour").unwrap();

        let progress = Progress::new();
        let report = shred_paths(std::slice::from_ref(&root), Method::Standard, &progress);
        assert_eq!((report.files, report.bytes, report.failed, report.skipped), (4, 75_004, 0, 0), "{report:?}");
        assert!(!report.cancelled);
        assert!(!root.exists(), "folder and contents are gone");
        assert_eq!(fs::read(d.join("keep.txt")).unwrap(), b"neighbour", "neighbours are untouched");
        assert_eq!(progress.done.load(Ordering::Relaxed), 75_004 * 3);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_single_file_is_shredded_and_cancel_stops_before_touching_it() {
        let d = temp("single");
        let p = d.join("x.bin");
        fs::write(&p, vec![9u8; 1234]).unwrap();
        let progress = Progress::new();
        progress.cancel();
        let report = shred_paths(std::slice::from_ref(&p), Method::Quick, &progress);
        assert!(report.cancelled && p.exists() && fs::read(&p).unwrap() == vec![9u8; 1234]);
        let report = shred_paths(std::slice::from_ref(&p), Method::Quick, &Progress::new());
        assert_eq!(report.files, 1);
        assert!(!p.exists());
        fs::remove_dir_all(&d).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_removed_without_touching_their_target() {
        let d = temp("link");
        let outside = d.join("outside.txt");
        fs::write(&outside, b"must survive").unwrap();
        let inside = d.join("inside");
        fs::create_dir_all(&inside).unwrap();
        std::os::unix::fs::symlink(&outside, inside.join("link")).unwrap();
        let report = shred_paths(&[inside.clone()], Method::Quick, &Progress::new());
        assert_eq!(report.failed, 0);
        assert!(!inside.exists());
        assert_eq!(fs::read(&outside).unwrap(), b"must survive");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn system_folders_roots_and_the_home_folder_are_blocked() {
        let (sys, home): (Vec<PathBuf>, Vec<PathBuf>) = if cfg!(windows) {
            (vec!["C:\\Windows".into()], vec!["C:\\Users\\me".into()])
        } else {
            (vec!["/usr".into()], vec!["/home/me".into()])
        };
        let p = |s: &str| {
            if cfg!(windows) {
                PathBuf::from(format!("C:{}", s.replace('/', "\\")))
            } else {
                PathBuf::from(s)
            }
        };
        if cfg!(windows) {
            assert!(is_blocked(Path::new("C:\\"), &sys, &home), "drive root");
        } else {
            assert!(is_blocked(Path::new("/"), &sys, &home), "root");
        }
        let (win, inside_win, home_p, parent_of_home, docs, other) = if cfg!(windows) {
            ("\\Windows", "\\windows\\system32\\x.dll", "\\Users\\me", "\\Users", "\\Users\\me\\Documents\\a.txt", "\\Data\\old")
        } else {
            ("/usr", "/usr/lib/x.so", "/home/me", "/home", "/home/me/Documents/a.txt", "/data/old")
        };
        assert!(is_blocked(&p(win), &sys, &home));
        assert!(is_blocked(&p(inside_win), &sys, &home), "inside a system folder, any case");
        assert!(is_blocked(&p(home_p), &sys, &home), "home folder itself");
        assert!(is_blocked(&p(parent_of_home), &sys, &home), "above the home folder");
        assert!(!is_blocked(&p(docs), &sys, &home), "inside the home folder is fine");
        assert!(!is_blocked(&p(other), &sys, &home));
    }

    #[test]
    fn scrambled_names_never_replace_an_existing_file() {
        let d = temp("scramble");
        let p = d.join("a");
        fs::write(&p, b"1").unwrap();
        // Every possible one-character name except one is taken.
        for c in NAME_CHARS.iter().skip(1) {
            fs::write(d.join((*c as char).to_string()), b"other").unwrap();
        }
        let mut rng = Rng::new();
        let new = scramble(&p, &mut rng);
        assert!(new.exists());
        for c in NAME_CHARS.iter().skip(1) {
            assert_eq!(fs::read(d.join((*c as char).to_string())).unwrap(), b"other");
        }
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn free_space_filling_writes_every_pass_and_small_files() {
        let d = temp("fill");
        let progress = Progress::new();
        let mut rng = Rng::new();
        let budget = 3 * 1024 * 1024;
        let first = fill_dir(&d, Method::Standard.passes(), budget, &|| true, 10, &progress, &mut rng).unwrap();
        assert_eq!(first, budget);
        let filler: u64 = fs::read_dir(&d)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "bin"))
            .map(|e| e.metadata().unwrap().len())
            .sum();
        assert_eq!(filler, budget);
        assert_eq!(progress.done.load(Ordering::Relaxed), budget * 3, "three passes over the same files");
        assert_eq!(fs::read_dir(d.join("small")).unwrap().count(), 10);
        // The last pass is random, so the file is no longer all zeros or ones.
        let data = fs::read(d.join("w000000.bin")).unwrap();
        assert!(data.iter().any(|&b| b != 0 && b != 0xFF));
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn free_space_filling_stops_when_there_is_no_room() {
        let d = temp("noroom");
        let progress = Progress::new();
        let mut rng = Rng::new();
        let first = fill_dir(&d, Method::Quick.passes(), 10 << 20, &|| false, 0, &progress, &mut rng).unwrap();
        assert_eq!(first, 0);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn wipe_cleans_up_its_temporary_folder() {
        let d = temp("wipe");
        let progress = Progress::new();
        progress.cancel(); // returns right after creating and removing the work folder
        let report = wipe_free_space(&d, Method::Quick, &progress);
        assert!(report.cancelled);
        assert_eq!(fs::read_dir(&d).unwrap().count(), 0, "no .omnitree-wipe folder is left behind");
        fs::remove_dir_all(&d).unwrap();
    }
}
