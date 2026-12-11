//! Post-scan analysis: cleanup suggestions and the drive-wide largest-files list.
//!
//! Runs once on the scanner thread right after a scan, so the UI never blocks on it.
//! Results only store node ids; sizes are always read live from the arena, so items the
//! user moves to the Trash drop out and totals update without re-running the analysis.

use crate::arena::{DriveArena, NodeId, FLAG_DIR, FLAG_HARDLINK_DUP, FLAG_UNDELETED};

/// How many entries the "Largest files" view keeps.
pub const LARGEST_FILES: usize = 1_000;

/// Log files smaller than this aren't worth suggesting.
const LARGE_LOG_BYTES: u64 = 10 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Category {
    DevCaches,
    TempFiles,
    AppCaches,
    CrashDumps,
    LargeLogs,
    Installers,
    RecycleBin,
    /// Files removed for good (not in the Recycle Bin) whose data is still on the drive.
    Deleted,
    OldWindows,
    SystemFiles,
}

impl Category {
    pub const ALL: [Category; 10] = [
        Category::DevCaches,
        Category::TempFiles,
        Category::AppCaches,
        Category::CrashDumps,
        Category::LargeLogs,
        Category::Installers,
        Category::RecycleBin,
        Category::Deleted,
        Category::OldWindows,
        Category::SystemFiles,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Category::DevCaches => "Build & package caches",
            Category::TempFiles => "Temporary files",
            Category::AppCaches => "Application caches",
            Category::CrashDumps => "Crash dumps",
            Category::LargeLogs => "Large log files",
            Category::Installers => "Installers in Downloads",
            Category::RecycleBin => "Recycle Bin / Trash",
            Category::Deleted => "Permanently deleted (recoverable)",
            Category::OldWindows => "Previous Windows installations",
            Category::SystemFiles => "Page, swap & hibernation files",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Category::DevCaches => "Dependency and build output folders (node_modules, Rust target, Python and Gradle caches...). Your tools recreate them on the next install or build.",
            Category::TempFiles => "Temp folders and .tmp files. Usually safe to remove; files still in use will refuse to move.",
            Category::AppCaches => "Browser, Electron and per-app caches. Apps rebuild them, but may be slower the first time. Close the app first; browser caches can include offline data for web apps.",
            Category::CrashDumps => "Memory dumps written when programs crash. Only needed when reporting a bug.",
            Category::LargeLogs => "Log files over 10 MB. Check nothing is still writing to them.",
            Category::Installers => "Setup files and disk images in Downloads that are often no longer needed after installing.",
            Category::RecycleBin => "Already deleted, but still using space. Empty it from Explorer or Finder.",
            Category::Deleted => "Deleted for good, not in the Recycle Bin, but the data is still on the drive until something overwrites it. Select a file and choose Recover to copy it out. Save to a different drive when you can: writing to this one can destroy the very files you're trying to get back. Files marked ⚠ have had some of their space reused and may be damaged. To destroy them for good instead, use Wipe free space in the Shred tab.",
            Category::OldWindows => "Left behind by Windows upgrades. Remove them with Disk Cleanup or Storage Sense, not by hand.",
            Category::SystemFiles => "Managed by the operating system. Shown so you know where the space goes; don't delete them.",
        }
    }

    /// False for items the user should clean up through the OS instead of the Trash.
    pub fn deletable(self) -> bool {
        !matches!(
            self,
            Category::RecycleBin | Category::Deleted | Category::OldWindows | Category::SystemFiles
        )
    }
}

#[derive(Clone, Debug)]
pub struct Group {
    pub category: Category,
    /// Sorted largest first (by allocated size at analysis time).
    pub items: Vec<NodeId>,
}

#[derive(Clone, Debug, Default)]
pub struct Insights {
    /// Only non-empty groups, in `Category::ALL` order.
    pub groups: Vec<Group>,
    /// Largest files on the scanned tree, largest first.
    pub largest_files: Vec<NodeId>,
    /// Totals of the `Deleted` group, computed once: the list is large and never changes live.
    pub deleted_allocated: u64,
    pub deleted_logical: u64,
    pub deleted_count: usize,
    /// OS-managed space with one-click cleanups.
    pub system: crate::system_space::SystemSpace,
}

impl Insights {
    /// `(bytes, item count)` of a category. The permanently-deleted list is cached because
    /// it can be huge and this is called every frame.
    pub fn group_total(&self, arena: &DriveArena, c: Category, allocated: bool) -> (u64, usize) {
        if c == Category::Deleted {
            let bytes = if allocated { self.deleted_allocated } else { self.deleted_logical };
            return (bytes, self.deleted_count);
        }
        self.group(c)
            .map(|g| live_total(arena, &g.items, allocated))
            .unwrap_or((0, 0))
    }

    pub fn group(&self, c: Category) -> Option<&Group> {
        self.groups.iter().find(|g| g.category == c)
    }
}

/// Live total of a set of nodes, ignoring anything already moved to the Trash.
pub fn live_total(arena: &DriveArena, items: &[NodeId], allocated: bool) -> (u64, usize) {
    let mut bytes = 0u64;
    let mut count = 0usize;
    for &id in items {
        let n = &arena.nodes[id as usize];
        if n.is_deleted() {
            continue;
        }
        bytes += if allocated { n.allocated_size } else { n.logical_size };
        count += 1;
    }
    (bytes, count)
}

pub fn analyze(arena: &DriveArena) -> Insights {
    let mut groups = find_cleanup_candidates(arena);
    let deleted = find_deleted_files(arena);
    let (mut deleted_allocated, mut deleted_logical) = (0u64, 0u64);
    for &id in &deleted {
        let n = &arena.nodes[id as usize];
        deleted_allocated += n.allocated_size;
        deleted_logical += n.logical_size;
    }
    let deleted_count = deleted.len();
    if !deleted.is_empty() {
        let at = groups
            .iter()
            .position(|g| g.category > Category::Deleted)
            .unwrap_or(groups.len());
        groups.insert(at, Group { category: Category::Deleted, items: deleted });
    }
    let mut insights = Insights {
        groups,
        largest_files: largest_files(arena, LARGEST_FILES),
        deleted_allocated,
        deleted_logical,
        deleted_count,
        system: Default::default(),
    };
    insights.system = crate::system_space::detect(arena, &insights);
    insights
}

/// Permanently deleted files found in the raw MFT, largest first.
fn find_deleted_files(arena: &DriveArena) -> Vec<NodeId> {
    let mut ids: Vec<NodeId> = arena
        .mft_records
        .keys()
        .copied()
        .filter(|&id| {
            let n = &arena.nodes[id as usize];
            n.flags & FLAG_UNDELETED != 0 && n.flags & FLAG_DIR == 0
        })
        .collect();
    ids.sort_unstable_by(|&a, &b| {
        let (na, nb) = (&arena.nodes[a as usize], &arena.nodes[b as usize]);
        nb.allocated_size
            .cmp(&na.allocated_size)
            .then(nb.logical_size.cmp(&na.logical_size))
            .then(a.cmp(&b))
    });
    ids
}

fn largest_files(arena: &DriveArena, k: usize) -> Vec<NodeId> {
    let mut files: Vec<NodeId> = (1..arena.nodes.len() as NodeId)
        .filter(|&id| {
            let n = &arena.nodes[id as usize];
            !n.is_dir()
                && !n.is_deleted()
                && n.flags & (FLAG_HARDLINK_DUP | FLAG_UNDELETED) == 0
                && arena.is_attached(id)
        })
        .collect();
    let by_size = |a: &NodeId, b: &NodeId| {
        let (na, nb) = (&arena.nodes[*a as usize], &arena.nodes[*b as usize]);
        nb.allocated_size
            .cmp(&na.allocated_size)
            .then(nb.logical_size.cmp(&na.logical_size))
    };
    if files.len() > k {
        files.select_nth_unstable_by(k, by_size);
        files.truncate(k);
    }
    files.sort_unstable_by(by_size);
    files
}

fn eq(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn ext_of(name: &str) -> &str {
    match name.rfind('.') {
        Some(i) if i > 0 => &name[i + 1..],
        _ => "",
    }
}

/// Folder name of a node, using the last path component for the scan root (whose
/// stored name is its full path, e.g. `C:\Users\me\AppData\Local`).
fn dir_name(arena: &DriveArena, id: NodeId) -> &str {
    if id == 0 {
        arena
            .root_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
    } else {
        arena.node_name(id)
    }
}

fn parent_name(arena: &DriveArena, id: NodeId) -> &str {
    let p = arena.nodes[id as usize].parent;
    if p == crate::arena::INVALID_NODE {
        ""
    } else {
        dir_name(arena, p)
    }
}

/// True when `id` sits directly under a drive / volume root (`C:\`, `/`), as opposed to
/// directly under some scanned folder.
fn at_volume_root(arena: &DriveArena, id: NodeId) -> bool {
    arena.nodes[id as usize].parent == 0 && arena.root_path.parent().is_none()
}

fn has_child_named(arena: &DriveArena, dir: NodeId, name: &str) -> bool {
    arena
        .children(dir)
        .iter()
        .any(|&c| eq(arena.node_name(c), name))
}

/// Directory rules. A matched directory is reported once and not descended into, so a
/// `node_modules` nested inside another `node_modules` isn't counted twice.
fn classify_dir(arena: &DriveArena, id: NodeId, name: &str) -> Option<Category> {
    const DEV: &[&str] = &[
        "node_modules", "__pycache__", ".pytest_cache", ".mypy_cache", ".ruff_cache",
        ".gradle", ".next", ".nuxt", ".parcel-cache", ".turbo", ".tox", "DerivedData",
        ".angular", ".svelte-kit",
        // Package-manager download caches
        "npm-cache", "_cacache", ".pnpm-store", "go-build", "v3-cache",
    ];
    if DEV.iter().any(|d| eq(name, d)) {
        return Some(Category::DevCaches);
    }
    let parent = arena.nodes[id as usize].parent;
    let at_root = at_volume_root(arena, id);
    let pname = parent_name(arena, id);
    // Yarn\Cache, pip\cache, ~/.cargo/registry/cache
    if eq(name, "Cache") && (eq(pname, "Yarn") || eq(pname, "pip") || eq(pname, "registry")) {
        return Some(Category::DevCaches);
    }
    // Browser and GPU shader caches (Chrome, Edge, Electron apps, Firefox, DirectX).
    const APP: &[&str] = &[
        "Cache_Data", "Code Cache", "GPUCache", "CacheStorage", "ShaderCache", "GrShaderCache",
        "DawnCache", "DawnGraphiteCache", "DawnWebGPUCache", "INetCache", "D3DSCache", "cache2",
    ];
    if APP.iter().any(|d| eq(name, d)) {
        return Some(Category::AppCaches);
    }
    // Chromium profile cache: <User Data>\Default\Cache or <User Data>\Profile 1\Cache
    if eq(name, "Cache")
        && (eq(pname, "Default") || pname.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("Profile ")))
    {
        return Some(Category::AppCaches);
    }
    // Rust build output: only when it sits next to a Cargo.toml.
    if eq(name, "target") && parent != crate::arena::INVALID_NODE && has_child_named(arena, parent, "Cargo.toml") {
        return Some(Category::DevCaches);
    }
    // %LOCALAPPDATA%\Temp, C:\Windows\Temp, and a top-level /tmp
    if (eq(name, "Temp") && (eq(pname, "Local") || eq(pname, "Windows"))) || (at_root && eq(name, "tmp")) {
        return Some(Category::TempFiles);
    }
    if eq(name, "Caches") && eq(pname, "Library") {
        return Some(Category::AppCaches); // macOS ~/Library/Caches
    }
    if eq(name, ".cache") {
        return Some(Category::AppCaches); // XDG / tool caches in home folders
    }
    if eq(name, "CrashDumps") || eq(name, "DiagnosticReports") || eq(name, "Minidump") {
        return Some(Category::CrashDumps);
    }
    if eq(name, "$Recycle.Bin") || eq(name, ".Trash") || eq(name, ".Trashes") {
        return Some(Category::RecycleBin);
    }
    if at_root && (eq(name, "Windows.old") || eq(name, "$Windows.~BT") || eq(name, "$Windows.~WS")) {
        return Some(Category::OldWindows);
    }
    None
}

fn classify_file(arena: &DriveArena, id: NodeId, name: &str, in_downloads: bool) -> Option<Category> {
    let n = &arena.nodes[id as usize];
    let ext = ext_of(name);
    if at_volume_root(arena, id)
        && (eq(name, "pagefile.sys") || eq(name, "hiberfil.sys") || eq(name, "swapfile.sys"))
    {
        return Some(Category::SystemFiles);
    }
    let swap_prefix = name.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("swapfile"));
    if swap_prefix && eq(parent_name(arena, id), "vm") {
        return Some(Category::SystemFiles); // macOS /private/var/vm/swapfile*
    }
    if eq(ext, "dmp") || eq(ext, "mdmp") || eq(ext, "hdmp") {
        return Some(Category::CrashDumps);
    }
    if eq(ext, "tmp") || eq(ext, "temp") {
        return Some(Category::TempFiles);
    }
    if eq(ext, "log") && n.allocated_size.max(n.logical_size) >= LARGE_LOG_BYTES {
        return Some(Category::LargeLogs);
    }
    if in_downloads {
        const INSTALLERS: &[&str] = &["exe", "msi", "msix", "dmg", "pkg", "iso", "img", "appimage", "deb", "rpm"];
        if INSTALLERS.iter().any(|e| eq(ext, e)) {
            return Some(Category::Installers);
        }
    }
    None
}

fn find_cleanup_candidates(arena: &DriveArena) -> Vec<Group> {
    let mut buckets: Vec<Vec<NodeId>> = vec![Vec::new(); Category::ALL.len()];
    let mut push = |c: Category, id: NodeId| {
        let i = Category::ALL.iter().position(|&x| x == c).unwrap();
        buckets[i].push(id);
    };

    // (node, inside a Downloads folder) - including when the scan root *is* Downloads.
    let root_is_downloads = eq(dir_name(arena, 0), "Downloads");
    let mut stack: Vec<(NodeId, bool)> =
        arena.children(0).iter().map(|&c| (c, root_is_downloads)).collect();
    while let Some((id, in_downloads)) = stack.pop() {
        let n = &arena.nodes[id as usize];
        if n.is_deleted() {
            continue;
        }
        let name = arena.node_name(id);
        if n.is_dir() {
            if let Some(c) = classify_dir(arena, id, name) {
                if n.allocated_size > 0 || n.logical_size > 0 {
                    push(c, id);
                }
                continue;
            }
            let child_in_downloads = in_downloads || eq(name, "Downloads");
            stack.extend(arena.children(id).iter().map(|&c| (c, child_in_downloads)));
        } else if n.flags & FLAG_HARDLINK_DUP == 0 {
            if let Some(c) = classify_file(arena, id, name, in_downloads) {
                push(c, id);
            }
        }
    }

    Category::ALL
        .iter()
        .zip(buckets)
        .filter(|(_, items)| !items.is_empty())
        .map(|(&category, mut items)| {
            items.sort_unstable_by(|a, b| {
                arena.nodes[*b as usize]
                    .allocated_size
                    .cmp(&arena.nodes[*a as usize].allocated_size)
            });
            Group { category, items }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arena::FLAG_DIR;
    use std::path::PathBuf;

    /// A real drive / volume root on the platform running the tests (`C:\` or `/`).
    /// Windows-style literals like `C:\Users` are a single file name on macOS and Linux.
    fn volume_root() -> PathBuf {
        PathBuf::from(if cfg!(windows) { "C:\\" } else { "/" })
    }

    fn under_root(parts: &[&str]) -> PathBuf {
        let mut p = volume_root();
        p.extend(parts);
        p
    }

    fn file(a: &mut DriveArena, parent: NodeId, name: &str, size: u64) -> NodeId {
        a.push_node(parent, name, size, size, 0)
    }
    fn dir(a: &mut DriveArena, parent: NodeId, name: &str) -> NodeId {
        a.push_node(parent, name, 0, 0, FLAG_DIR)
    }

    fn sample() -> DriveArena {
        let mut a = DriveArena::with_capacity(volume_root(), 64);
        file(&mut a, 0, "pagefile.sys", 8_000);
        let users = dir(&mut a, 0, "Users");
        let me = dir(&mut a, users, "me");
        let proj = dir(&mut a, me, "proj");
        let nm = dir(&mut a, proj, "node_modules");
        let nested = dir(&mut a, nm, "pkg");
        let nm2 = dir(&mut a, nested, "node_modules"); // must not be listed separately
        file(&mut a, nm2, "index.js", 300);
        file(&mut a, nm, "big.js", 700);
        let rust = dir(&mut a, me, "rusty");
        file(&mut a, rust, "Cargo.toml", 1);
        let tgt = dir(&mut a, rust, "target");
        file(&mut a, tgt, "app.exe", 5_000);
        let not_rust = dir(&mut a, me, "site");
        let tgt2 = dir(&mut a, not_rust, "target"); // no Cargo.toml next to it
        file(&mut a, tgt2, "x.bin", 50);
        let dl = dir(&mut a, me, "Downloads");
        file(&mut a, dl, "setup.EXE", 900);
        file(&mut a, dl, "photo.jpg", 900);
        let app = dir(&mut a, me, "AppData");
        let local = dir(&mut a, app, "Local");
        let temp = dir(&mut a, local, "Temp");
        file(&mut a, temp, "a.bin", 40);
        file(&mut a, me, "crash.dmp", 60);
        file(&mut a, me, "small.log", 10);
        file(&mut a, me, "huge.log", LARGE_LOG_BYTES);
        let bin = dir(&mut a, 0, "$Recycle.Bin");
        file(&mut a, bin, "$R123.mp4", 2_000);
        a.finalize_hierarchy();
        a
    }

    fn names(a: &DriveArena, ins: &Insights, c: Category) -> Vec<String> {
        ins.group(c)
            .map(|g| g.items.iter().map(|&i| a.node_name(i).to_string()).collect())
            .unwrap_or_default()
    }

    #[test]
    fn finds_each_category_once_at_the_topmost_match() {
        let a = sample();
        let ins = analyze(&a);
        assert_eq!(names(&a, &ins, Category::DevCaches), vec!["target", "node_modules"]);
        assert_eq!(names(&a, &ins, Category::Installers), vec!["setup.EXE"]);
        assert_eq!(names(&a, &ins, Category::TempFiles), vec!["Temp"]);
        assert_eq!(names(&a, &ins, Category::CrashDumps), vec!["crash.dmp"]);
        assert_eq!(names(&a, &ins, Category::LargeLogs), vec!["huge.log"]);
        assert_eq!(names(&a, &ins, Category::RecycleBin), vec!["$Recycle.Bin"]);
        assert_eq!(names(&a, &ins, Category::SystemFiles), vec!["pagefile.sys"]);
        let nm = ins.group(Category::DevCaches).unwrap().items[1];
        assert_eq!(live_total(&a, &[nm], true), (1_000, 1), "nested node_modules is part of the outer one");
    }

    #[test]
    fn totals_follow_deletes() {
        let mut a = sample();
        let ins = analyze(&a);
        let g = ins.group(Category::DevCaches).unwrap().items.clone();
        assert_eq!(live_total(&a, &g, true), (6_000, 2));
        a.mark_deleted_and_subtract(g[0]);
        assert_eq!(live_total(&a, &g, true), (1_000, 1));
    }

    #[test]
    fn largest_files_are_sorted_and_capped() {
        let a = sample();
        let top = largest_files(&a, 3);
        let sizes: Vec<u64> = top.iter().map(|&i| a.nodes[i as usize].allocated_size).collect();
        assert_eq!(sizes, vec![LARGE_LOG_BYTES, 8_000, 5_000]);
        assert_eq!(largest_files(&a, 1000).len(), 13);
    }

    #[test]
    fn rules_use_the_scan_roots_own_folder_name() {
        // Scanning %LOCALAPPDATA% directly: Temp's parent is the scan root itself.
        let mut a = DriveArena::with_capacity(under_root(&["Users", "me", "AppData", "Local"]), 16);
        let temp = dir(&mut a, 0, "Temp");
        file(&mut a, temp, "x.bin", 100);
        let npm = dir(&mut a, 0, "npm-cache");
        file(&mut a, npm, "y.tgz", 200);
        let chrome = dir(&mut a, 0, "Chrome");
        let profile = dir(&mut a, chrome, "Profile 1");
        let cache = dir(&mut a, profile, "Cache");
        file(&mut a, cache, "data_1", 300);
        let gpu = dir(&mut a, profile, "GPUCache");
        file(&mut a, gpu, "z", 50);
        let not_cache = dir(&mut a, 0, "Cache"); // generic name, unknown owner: leave alone
        file(&mut a, not_cache, "keep.db", 999);
        let tmp = dir(&mut a, 0, "tmp"); // not a volume root, so not "/tmp"
        file(&mut a, tmp, "keep2", 10);
        file(&mut a, 0, "pagefile.sys", 5); // only meaningful at a drive root
        a.finalize_hierarchy();
        let ins = analyze(&a);
        assert_eq!(names(&a, &ins, Category::TempFiles), vec!["Temp"]);
        assert_eq!(names(&a, &ins, Category::DevCaches), vec!["npm-cache"]);
        assert_eq!(names(&a, &ins, Category::AppCaches), vec!["Cache", "GPUCache"]);
        let app = ins.group(Category::AppCaches).unwrap();
        assert_eq!(app.items[0], cache, "only the profile cache, not the generic Cache folder");
        assert!(ins.group(Category::SystemFiles).is_none());
    }

    #[test]
    fn scanning_downloads_itself_finds_installers() {
        let mut a = DriveArena::with_capacity(under_root(&["Users", "me", "Downloads"]), 4);
        file(&mut a, 0, "tool-setup.msi", 100);
        file(&mut a, 0, "notes.txt", 100);
        a.finalize_hierarchy();
        assert_eq!(names(&a, &analyze(&a), Category::Installers), vec!["tool-setup.msi"]);
    }

    #[test]
    fn permanently_deleted_files_are_listed_but_never_counted_elsewhere() {
        let mut a = sample();
        let me = a.children(0).iter().copied().find(|&c| a.node_name(c) == "Users").unwrap();
        let big = a.push_undeleted(me, "gone.bin", 90_000, 90_112, 0, 77);
        let part = a.push_undeleted(me, "half.doc", 10, 4_096, crate::arena::FLAG_PARTIAL, 78);
        a.push_undeleted(me, "folder", 0, 0, FLAG_DIR, 79);
        let before = (a.nodes[0].allocated_size, a.nodes[0].file_count);
        let ins = analyze(&a);
        let g = ins.group(Category::Deleted).expect("group");
        assert_eq!(g.items, vec![big, part], "files only, largest first");
        assert_eq!((ins.deleted_allocated, ins.deleted_count), (94_208, 2));
        assert_eq!(ins.group_total(&a, Category::Deleted, true), (94_208, 2));
        assert!(!ins.largest_files.contains(&big));
        assert!(a.search("gone", 10).is_empty());
        assert_eq!((a.nodes[0].allocated_size, a.nodes[0].file_count), before);
        assert!(!Category::Deleted.deletable());
        // Groups stay in Category::ALL order.
        let order: Vec<_> = ins.groups.iter().map(|g| g.category).collect();
        let mut sorted = order.clone();
        sorted.sort();
        assert_eq!(order, sorted);
        a.mark_deleted_and_subtract(big);
        assert!(!a.nodes[big as usize].is_deleted(), "undeleted nodes are not trashable");
    }

    #[test]
    fn deletable_flags() {
        assert!(Category::DevCaches.deletable());
        assert!(!Category::RecycleBin.deletable());
        assert!(!Category::SystemFiles.deletable());
    }
}
