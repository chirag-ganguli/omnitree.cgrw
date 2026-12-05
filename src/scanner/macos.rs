#![cfg(target_os = "macos")]

use crate::arena::{DriveArena, NodeId, FLAG_DIR, FLAG_HARDLINK_DUP};
use crate::scanner::ScanProgress;
use rayon::prelude::*;
use rustc_hash::FxHashSet;
use std::ffi::{CStr, CString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

// <sys/attr.h> constants
const ATTR_BIT_MAP_COUNT: u16 = 5;
const ATTR_CMN_NAME: u32 = 0x0000_0001;
const ATTR_CMN_OBJTYPE: u32 = 0x0000_0008;
const ATTR_CMN_FILEID: u32 = 0x0200_0000;
const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
const ATTR_CMN_ERROR: u32 = 0x2000_0000;

const ATTR_FILE_TOTALSIZE: u32 = 0x0000_0002;
const ATTR_FILE_ALLOCSIZE: u32 = 0x0000_0004;

const VREG: u32 = 1;
const VDIR: u32 = 2;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct AttributeSet {
    commonattr: u32,
    volattr: u32,
    dirattr: u32,
    fileattr: u32,
    forkattr: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AttrReference {
    data_offset: i32,
    data_length: u32,
}

struct BulkDirResult {
    files: Vec<(String, u64, u64, u64)>, // name, logical, allocated, inode
    subdirs: Vec<(String, PathBuf)>,
    /// The directory itself could not be opened (permissions, vanished, ...).
    unreadable: bool,
}

pub fn scan_apfs_bulk(root: &Path, progress: Arc<ScanProgress>) -> Result<DriveArena, String> {
    let mut arena = DriveArena::with_capacity(root.to_path_buf(), 300_000);
    arena.scanner_backend = "macOS APFS Kernel Bulk Engine (getattrlistbulk)".to_string();

    // Stay on the root's file system. This also skips /System/Volumes/Data (whose
    // contents are already reachable through firmlinks), /dev and every drive in /Volumes.
    let foreign_mounts: FxHashSet<PathBuf> =
        crate::scanner::mounts::foreign_mounts_under(root).into_iter().collect();
    let mut seen_inodes: FxHashSet<u64> = FxHashSet::default();
    let mut frontier: Vec<(NodeId, PathBuf)> = vec![(0, root.to_path_buf())];

    while !frontier.is_empty() && !progress.is_cancelled() {
        let batch_results: Vec<(NodeId, BulkDirResult)> = frontier
            .par_iter()
            .map(|(parent_id, dir_path)| {
                let res = if foreign_mounts.contains(dir_path) {
                    BulkDirResult { files: Vec::new(), subdirs: Vec::new(), unreadable: false }
                } else {
                    read_dir_bulk(dir_path)
                };
                if res.unreadable {
                    progress.skipped_errors.fetch_add(1, Ordering::Relaxed);
                }
                progress.scanned_items.fetch_add(
                    (res.files.len() + res.subdirs.len()) as u64,
                    Ordering::Relaxed,
                );
                (*parent_id, res)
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

fn read_dir_bulk(dir_path: &Path) -> BulkDirResult {
    let mut files = Vec::new();
    let mut subdirs = Vec::new();

    let Ok(c_path) = CString::new(dir_path.as_os_str().as_bytes()) else {
        return BulkDirResult { files, subdirs, unreadable: true };
    };

    let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
    if fd < 0 {
        return BulkDirResult { files, subdirs, unreadable: true };
    }

    let mut attr_list = libc::attrlist {
        bitmapcount: ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: ATTR_CMN_RETURNED_ATTRS
            | ATTR_CMN_NAME
            | ATTR_CMN_ERROR
            | ATTR_CMN_OBJTYPE
            | ATTR_CMN_FILEID,
        volattr: 0,
        dirattr: 0,
        fileattr: ATTR_FILE_TOTALSIZE | ATTR_FILE_ALLOCSIZE,
        forkattr: 0,
    };

    let mut buf = vec![0u8; 128 * 1024]; // 128 KB kernel batch buffer

    loop {
        let count = unsafe {
            libc::getattrlistbulk(
                fd,
                &mut attr_list as *mut _ as *mut libc::c_void,
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
                0,
            )
        };
        if count <= 0 {
            break;
        }

        let mut offset = 0usize;
        for _ in 0..count {
            if offset + 4 > buf.len() {
                break;
            }
            let rec_len = unsafe {
                std::ptr::read_unaligned(buf.as_ptr().add(offset) as *const u32) as usize
            };
            if rec_len == 0 || offset + rec_len > buf.len() {
                break;
            }

            let mut field_ptr = unsafe { buf.as_ptr().add(offset + 4) };
            let returned: AttributeSet =
                unsafe { std::ptr::read_unaligned(field_ptr as *const AttributeSet) };
            field_ptr = unsafe { field_ptr.add(std::mem::size_of::<AttributeSet>()) };

            let mut entry_err = 0u32;
            if (returned.commonattr & ATTR_CMN_ERROR) != 0 {
                entry_err = unsafe { std::ptr::read_unaligned(field_ptr as *const u32) };
                field_ptr = unsafe { field_ptr.add(4) };
            }

            let mut entry_name: Option<String> = None;
            if (returned.commonattr & ATTR_CMN_NAME) != 0 {
                let name_ref: AttrReference =
                    unsafe { std::ptr::read_unaligned(field_ptr as *const AttrReference) };
                let str_ptr =
                    unsafe { field_ptr.offset(name_ref.data_offset as isize) as *const libc::c_char };
                if let Ok(s) = unsafe { CStr::from_ptr(str_ptr) }.to_str() {
                    entry_name = Some(s.to_owned());
                }
                field_ptr = unsafe { field_ptr.add(std::mem::size_of::<AttrReference>()) };
            }

            let mut obj_type = 0u32;
            if (returned.commonattr & ATTR_CMN_OBJTYPE) != 0 {
                obj_type = unsafe { std::ptr::read_unaligned(field_ptr as *const u32) };
                field_ptr = unsafe { field_ptr.add(4) };
            }

            let mut file_id = 0u64;
            if (returned.commonattr & ATTR_CMN_FILEID) != 0 {
                file_id = unsafe { std::ptr::read_unaligned(field_ptr as *const u64) };
                field_ptr = unsafe { field_ptr.add(8) };
            }

            if entry_err == 0 {
                if let Some(name) = entry_name {
                    if obj_type == VDIR {
                        subdirs.push((name.clone(), dir_path.join(name)));
                    } else if obj_type == VREG {
                        let mut logical = 0u64;
                        let mut alloc = 0u64;
                        if (returned.fileattr & ATTR_FILE_TOTALSIZE) != 0 {
                            logical = unsafe { std::ptr::read_unaligned(field_ptr as *const i64) }
                                .max(0) as u64;
                            field_ptr = unsafe { field_ptr.add(8) };
                        }
                        if (returned.fileattr & ATTR_FILE_ALLOCSIZE) != 0 {
                            alloc = unsafe { std::ptr::read_unaligned(field_ptr as *const i64) }
                                .max(0) as u64;
                        }
                        files.push((name, logical, alloc, file_id));
                    }
                }
            }

            offset += rec_len;
        }
    }

    unsafe {
        libc::close(fd);
    }
    BulkDirResult { files, subdirs, unreadable: false }
}