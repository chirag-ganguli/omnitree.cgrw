use crate::arena::{DriveArena, NodeId, FLAG_DIR, FLAG_HARDLINK_DUP};
use crate::scanner::ScanProgress;
use rayon::prelude::*;
use rustc_hash::FxHashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

struct RawDirResult {
    files: Vec<(String, u64, u64, u64)>, // name, logical, allocated, inode
    subdirs: Vec<(String, PathBuf)>,
}

pub fn scan_parallel(root: &Path, progress: Arc<ScanProgress>) -> Result<DriveArena, String> {
    let mut arena = DriveArena::with_capacity(root.to_path_buf(), 250_000);
    arena.scanner_backend = "Parallel Work-Stealing Engine (Rayon)".to_string();

    let mut seen_inodes: FxHashSet<u64> = FxHashSet::default();
    // Stay on the root's file system: never descend into other mounted volumes.
    let foreign_mounts: FxHashSet<PathBuf> =
        crate::scanner::mounts::foreign_mounts_under(root).into_iter().collect();
    let mut frontier: Vec<(NodeId, PathBuf)> = vec![(0, root.to_path_buf())];

    while !frontier.is_empty() && !progress.is_cancelled() {
        let batch_results: Vec<(NodeId, RawDirResult)> = frontier
            .par_iter()
            .map(|(parent_id, dir_path)| {
                let mut files = Vec::new();
                let mut subdirs = Vec::new();

                if foreign_mounts.contains(dir_path) {
                    return (*parent_id, RawDirResult { files, subdirs });
                }
                match fs::read_dir(dir_path) {
                    Ok(read_dir) => {
                        for entry in read_dir {
                            let Ok(entry) = entry else {
                                progress.skipped_errors.fetch_add(1, Ordering::Relaxed);
                                continue;
                            };
                            let Ok(ft) = entry.file_type() else {
                                progress.skipped_errors.fetch_add(1, Ordering::Relaxed);
                                continue;
                            };
                            if ft.is_symlink() {
                                continue; // Never follow symlinks/junction loops
                            }
                            let name = entry.file_name().to_string_lossy().into_owned();
                            if ft.is_dir() {
                                subdirs.push((name, entry.path()));
                            } else if let Ok(meta) = entry.metadata() {
                                let logical = meta.len();
                                let (alloc, inode) = platform_alloc_and_inode(&entry.path(), &meta);
                                files.push((name, logical, alloc, inode));
                            } else {
                                progress.skipped_errors.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                    Err(_) => {
                        progress.skipped_errors.fetch_add(1, Ordering::Relaxed);
                    }
                }                progress
                    .scanned_items
                    .fetch_add((files.len() + subdirs.len()) as u64, Ordering::Relaxed);
                (*parent_id, RawDirResult { files, subdirs })
            })
            .collect();

        let mut next_frontier = Vec::new();
        for (parent_id, res) in batch_results {
            for (name, logical, alloc, inode) in res.files {
                let mut flags = 0u8;
                if inode != 0 && !seen_inodes.insert(inode) {
                    flags |= FLAG_HARDLINK_DUP;
                }
                arena.push_node(parent_id, &name, logical, alloc, flags);
            }
            for (name, path) in res.subdirs {
                let dir_id = arena.push_node(parent_id, &name, 0, 0, FLAG_DIR);
                next_frontier.push((dir_id, path));
            }
        }
        frontier = next_frontier;
    }

    arena.finalize_hierarchy();
    Ok(arena)
}

#[cfg(unix)]
fn platform_alloc_and_inode(_path: &Path, meta: &fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    let alloc = meta.blocks().saturating_mul(512);
    let ino = if meta.nlink() > 1 { meta.ino() } else { 0 };
    (alloc, ino)
}

#[cfg(windows)]
fn platform_alloc_and_inode(path: &Path, meta: &fs::Metadata) -> (u64, u64) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetCompressedFileSizeW;

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut high: u32 = 0;
    let low = unsafe { GetCompressedFileSizeW(wide.as_ptr(), &mut high) };
    let alloc = if low == u32::MAX && unsafe { windows_sys::Win32::Foundation::GetLastError() } != 0 {
        meta.len()
    } else {
        ((high as u64) << 32) | (low as u64)
    };
    (alloc, 0)
}