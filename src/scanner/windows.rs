#![cfg(windows)]

use crate::arena::{DriveArena, NodeId, FLAG_DIR, FLAG_PARTIAL, INVALID_NODE};
use crate::scanner::ScanProgress;
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_READ, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, SetFilePointerEx, FILE_BEGIN, FILE_FLAG_SEQUENTIAL_SCAN,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};

/// Upper bound on permanently deleted files kept per scan (the largest are kept).
const MAX_DELETED_FILES: usize = 1_000_000;
/// The cluster bitmap of a volume is read whole; refuse absurd sizes (a 16 TB volume at 4 KB clusters is 512 MB).
const MAX_BITMAP_BYTES: u64 = 1 << 30;

#[derive(Clone, Debug)]
struct ParsedMftRecord {
    record_idx: u64,
    /// Sequence number of this record (changes each time the record is freed and reused).
    seq: u16,
    parent_idx: u64,
    /// Sequence number of the parent as seen when this entry was created.
    parent_seq: u16,
    name: String,
    logical_size: u64,
    allocated_size: u64,
    is_dir: bool,
}

enum Parsed {
    Live(ParsedMftRecord),
    /// A freed folder record, kept only so deleted files can show their original path.
    DeletedDir(ParsedMftRecord),
    /// A freed file record whose content is still (at least partly) on disk. `partial` is
    /// true when some of its clusters have since been given to other files.
    DeletedFile { rec: ParsedMftRecord, partial: bool },
}

/// One bit per cluster, set when the cluster is in use (`$Bitmap`).
struct ClusterBitmap {
    bits: Vec<u8>,
}

impl ClusterBitmap {
    fn clusters(&self) -> u64 {
        self.bits.len() as u64 * 8
    }

    /// Out-of-range clusters count as allocated, so they are never trusted.
    fn is_allocated(&self, lcn: u64) -> bool {
        match self.bits.get((lcn / 8) as usize) {
            Some(b) => (b >> (lcn % 8)) & 1 == 1,
            None => true,
        }
    }

    /// Number of unallocated clusters in `[start, start + len)`.
    fn count_free(&self, start: u64, len: u64) -> u64 {
        let end = start.saturating_add(len);
        let mut lcn = start;
        let mut free = 0u64;
        while lcn < end && !lcn.is_multiple_of(8) {
            free += !self.is_allocated(lcn) as u64;
            lcn += 1;
        }
        while lcn + 8 <= end {
            if let Some(b) = self.bits.get((lcn / 8) as usize) {
                free += b.count_zeros() as u64;
            }
            lcn += 8;
        }
        while lcn < end {
            free += !self.is_allocated(lcn) as u64;
            lcn += 1;
        }
        free
    }
}

struct Geometry {
    cluster_size: u64,
    record_size: usize,
    mft_offset: u64,
}

fn open_volume(drive_letter: char) -> Result<HANDLE, String> {
    let vol_path = format!("\\\\.\\{}:", drive_letter);
    let wide: Vec<u16> = vol_path.encode_utf16().chain(Some(0)).collect();

    let handle: HANDLE = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_SEQUENTIAL_SCAN,
            std::ptr::null_mut(),
        )
    };

    if handle == INVALID_HANDLE_VALUE {
        return Err("Requires Administrator privileges to open raw NTFS volume".into());
    }
    Ok(handle)
}

pub fn scan_ntfs_mft(
    drive_letter: char,
    root_path: &Path,
    progress: Arc<ScanProgress>,
) -> Result<DriveArena, String> {
    let handle = open_volume(drive_letter)?;
    let result = read_and_parse_mft_volume(handle, root_path, progress);
    unsafe {
        CloseHandle(handle);
    }
    result
}

fn read_geometry(handle: HANDLE) -> Result<Geometry, String> {
    // Read 4096-byte aligned boot sector buffer
    let mut boot = [0u8; 4096];
    read_exact_at(handle, 0, &mut boot)?;

    if &boot[3..11] != b"NTFS    " {
        return Err("Volume is not NTFS".into());
    }

    let bytes_per_sector = u16::from_le_bytes([boot[0x0B], boot[0x0C]]) as u64;
    let sectors_per_cluster = boot[0x0D] as u64;
    let cluster_size = bytes_per_sector * sectors_per_cluster;
    let mft_lcn = u64::from_le_bytes(boot[0x30..0x38].try_into().unwrap());
    let raw_rec_clusters = boot[0x40] as i8;

    if !(512..=4096).contains(&bytes_per_sector)
        || !bytes_per_sector.is_power_of_two()
        || sectors_per_cluster == 0
        || cluster_size > 64 * 1024 * 1024
    {
        return Err("Invalid NTFS boot sector geometry".into());
    }

    let record_size: usize = if raw_rec_clusters > 0 {
        (raw_rec_clusters as usize) * (cluster_size as usize)
    } else {
        1usize << ((-(raw_rec_clusters as i32)) as u32).min(20)
    };
    if !(512..=65536).contains(&record_size) || !record_size.is_power_of_two() {
        return Err("Invalid NTFS MFT record size".into());
    }
    let mft_offset = mft_lcn
        .checked_mul(cluster_size)
        .ok_or("Invalid $MFT location")?;
    Ok(Geometry {
        cluster_size,
        record_size,
        mft_offset,
    })
}

/// Reads record 0 ($MFT itself) and decodes where the whole table lives on disk.
fn read_mft_extents(handle: HANDLE, geo: &Geometry) -> Result<Vec<(u64, u64)>, String> {
    let mut rec0 = vec![0u8; geo.record_size.max(4096)];
    read_exact_at(handle, geo.mft_offset, &mut rec0)?;
    let mut mft_rec0 = rec0[..geo.record_size].to_vec();
    if !apply_usa_fixup(&mut mft_rec0) {
        return Err("Invalid $MFT Record 0 header".into());
    }

    let extents = extract_mft_data_runs(&mft_rec0, geo.cluster_size)?;
    if extents.is_empty() {
        return Err("Failed to decode $MFT data runs".into());
    }
    Ok(extents)
}

/// Reads one raw MFT record and applies the update-sequence fixups.
fn read_mft_record(
    handle: HANDLE,
    geo: &Geometry,
    extents: &[(u64, u64)],
    record_idx: u64,
) -> Result<Vec<u8>, String> {
    let mut pos = record_idx
        .checked_mul(geo.record_size as u64)
        .ok_or("Invalid record number")?;
    for &(disk_offset, len) in extents {
        if pos < len {
            if pos + geo.record_size as u64 > len {
                break;
            }
            let mut buf = vec![0u8; geo.record_size];
            read_exact_at(handle, disk_offset + pos, &mut buf)?;
            if !apply_usa_fixup(&mut buf) {
                return Err("The file's MFT record is damaged".into());
            }
            return Ok(buf);
        }
        pos -= len;
    }
    Err("MFT record is outside the table".into())
}

/// Loads `$Bitmap` (record 6). Returns `None` when it can't be read, in which case no
/// deleted file can be vouched for.
fn read_cluster_bitmap(handle: HANDLE, geo: &Geometry, extents: &[(u64, u64)]) -> Option<ClusterBitmap> {
    let rec6 = read_mft_record(handle, geo, extents, 6).ok()?;
    let bitmap_extents = extract_mft_data_runs(&rec6, geo.cluster_size).ok()?;
    let total: u64 = bitmap_extents.iter().map(|(_, len)| *len).sum();
    if total == 0 || total > MAX_BITMAP_BYTES {
        return None;
    }
    let mut bits = vec![0u8; total as usize];
    let mut filled = 0usize;
    const CHUNK: usize = 4 * 1024 * 1024;
    for (disk_offset, len) in bitmap_extents {
        let mut done = 0u64;
        while done < len {
            let n = ((len - done) as usize).min(CHUNK);
            read_exact_at(handle, disk_offset + done, &mut bits[filled..filled + n]).ok()?;
            filled += n;
            done += n as u64;
        }
    }
    Some(ClusterBitmap { bits })
}

fn read_and_parse_mft_volume(
    handle: HANDLE,
    root_path: &Path,
    progress: Arc<ScanProgress>,
) -> Result<DriveArena, String> {
    let geo = read_geometry(handle)?;
    let record_size = geo.record_size;
    let extents = read_mft_extents(handle, &geo)?;

    // The cluster bitmap tells us which deleted files still have their data on disk.
    let bitmap = read_cluster_bitmap(handle, &geo, &extents);

    let total_mft_bytes: u64 = extents.iter().map(|(_, len)| *len).sum();
    let est_records = (total_mft_bytes / record_size as u64) as usize;

    // 3. Stream $MFT extents in 4 MB chunks and parse records in parallel via Rayon
    const CHUNK_SIZE: usize = 4 * 1024 * 1024;
    let mut chunk_buf = vec![0u8; CHUNK_SIZE];
    let mut parsed_records: Vec<ParsedMftRecord> = Vec::with_capacity(est_records / 2);
    let mut deleted_files: Vec<(ParsedMftRecord, bool)> = Vec::new();
    let mut deleted_dirs: FxHashMap<u64, ParsedMftRecord> = FxHashMap::default();
    let mut global_rec_idx: u64 = 0;
    let bitmap_ref = bitmap.as_ref();

    for (disk_offset, extent_bytes) in extents {
        let mut read_pos = 0u64;
        while read_pos < extent_bytes && !progress.is_cancelled() {
            let to_read = ((extent_bytes - read_pos) as usize).min(CHUNK_SIZE);
            let aligned_read = (to_read / record_size) * record_size;
            if aligned_read == 0 {
                break;
            }

            read_exact_at(handle, disk_offset + read_pos, &mut chunk_buf[..aligned_read])?;
            let num_recs_in_chunk = aligned_read / record_size;
            let base_idx = global_rec_idx;

            let batch: Vec<Parsed> = chunk_buf[..aligned_read]
                .par_chunks_exact(record_size)
                .enumerate()
                .filter_map(|(i, raw_slice)| {
                    let rec_num = base_idx + i as u64;
                    // Skip NTFS metadata system files (0..24) except Root Directory (5)
                    if rec_num == 5 || rec_num < 24 {
                        return None;
                    }
                    parse_single_mft_record(rec_num, raw_slice, bitmap_ref)
                })
                .collect();

            let mut live = 0u64;
            for p in batch {
                match p {
                    Parsed::Live(rec) => {
                        live += 1;
                        parsed_records.push(rec);
                    }
                    Parsed::DeletedDir(rec) => {
                        deleted_dirs.insert(rec.record_idx, rec);
                    }
                    Parsed::DeletedFile { rec, partial } => deleted_files.push((rec, partial)),
                }
            }
            progress.scanned_items.fetch_add(live, Ordering::Relaxed);

            read_pos += aligned_read as u64;
            global_rec_idx += num_recs_in_chunk as u64;
        }
    }

    // 4. Assemble contiguous DriveArena graph from MFT record indices (Root Dir in NTFS = Record 5)
    let mut arena = DriveArena::with_capacity(root_path.to_path_buf(), parsed_records.len() + 16);
    arena.scanner_backend = "Direct Raw NTFS $MFT Engine (SIMD/Rayon)".to_string();

    let mut mft_to_arena: FxHashMap<u64, NodeId> =
        FxHashMap::with_capacity_and_hasher(parsed_records.len() / 4, Default::default());
    mft_to_arena.insert(5, 0); // NTFS Root Directory Record #5 -> Arena Root NodeId 0
    let mut live_dir_seq: FxHashMap<u64, u16> = FxHashMap::default();

    // Pass 1: Insert all directories so parent NodeIds exist regardless of MFT record ordering.
    // They start detached; pass 2 attaches those that are reachable from the root.
    for rec in &parsed_records {
        if rec.is_dir {
            let id = arena.push_node(INVALID_NODE, &rec.name, 0, 0, FLAG_DIR);
            mft_to_arena.insert(rec.record_idx, id);
            live_dir_seq.insert(rec.record_idx, rec.seq);
        }
    }

    // Pass 2: Wire directory parents & insert files
    for rec in &parsed_records {
        let Some(&parent_node) = mft_to_arena.get(&rec.parent_idx) else {
            continue; // Orphaned or system-internal record not rooted under Record 5
        };
        if rec.is_dir {
            if let Some(&dir_node) = mft_to_arena.get(&rec.record_idx) {
                arena.nodes[dir_node as usize].parent = parent_node;
            }
        } else {
            arena.push_node(
                parent_node,
                &rec.name,
                rec.logical_size,
                rec.allocated_size,
                0,
            );
        }
    }

    // Detached subtrees (system metadata, orphans) are never reached by finalize_hierarchy's
    // traversal from the root, so they do not affect any totals.
    arena.finalize_hierarchy();

    // Permanently deleted files are added last, outside every children slice, so they can
    // never change a folder total, the treemap or the file-type panel.
    if !progress.is_cancelled() {
        attach_deleted(
            &mut arena,
            &mft_to_arena,
            &live_dir_seq,
            &deleted_dirs,
            deleted_files,
        );
    }
    Ok(arena)
}

/// Places freed files in the arena, building their original folder path from live folders and
/// freed folder records.
fn attach_deleted(
    arena: &mut DriveArena,
    mft_to_arena: &FxHashMap<u64, NodeId>,
    live_dir_seq: &FxHashMap<u64, u16>,
    deleted_dirs: &FxHashMap<u64, ParsedMftRecord>,
    mut files: Vec<(ParsedMftRecord, bool)>,
) {
    if files.len() > MAX_DELETED_FILES {
        files.sort_unstable_by_key(|f| std::cmp::Reverse(f.0.logical_size));
        files.truncate(MAX_DELETED_FILES);
    }
    let mut made: FxHashMap<u64, NodeId> = FxHashMap::default();
    let mut unknown: Option<NodeId> = None;

    for (rec, partial) in files {
        let parent = resolve_deleted_parent(
            arena,
            mft_to_arena,
            live_dir_seq,
            deleted_dirs,
            &mut made,
            &mut unknown,
            rec.parent_idx,
            rec.parent_seq,
        );
        let flags = if partial { FLAG_PARTIAL } else { 0 };
        arena.push_undeleted(
            parent,
            &rec.name,
            rec.logical_size,
            rec.allocated_size,
            flags,
            rec.record_idx,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_deleted_parent(
    arena: &mut DriveArena,
    mft_to_arena: &FxHashMap<u64, NodeId>,
    live_dir_seq: &FxHashMap<u64, u16>,
    deleted_dirs: &FxHashMap<u64, ParsedMftRecord>,
    made: &mut FxHashMap<u64, NodeId>,
    unknown: &mut Option<NodeId>,
    parent_idx: u64,
    parent_seq: u16,
) -> NodeId {
    let mut unknown_node = |arena: &mut DriveArena| -> NodeId {
        *unknown.get_or_insert_with(|| {
            arena.push_undeleted(0, "[unknown folder]", 0, 0, FLAG_DIR, 0)
        })
    };

    // Climb through freed folders until a folder that exists now (or a dead end) is found,
    // then create the missing folder nodes from the top down.
    let mut chain: Vec<u64> = Vec::new();
    let (mut idx, mut seq) = (parent_idx, parent_seq);
    let mut parent = loop {
        if let Some(&n) = made.get(&idx) {
            break n;
        }
        if let Some(&n) = mft_to_arena.get(&idx) {
            // A live folder only counts if the record hasn't been reused for another folder
            // since the file was deleted (sequence numbers differ after reuse).
            let same = idx == 5 || live_dir_seq.get(&idx) == Some(&seq);
            break if same && arena.is_attached(n) { n } else { unknown_node(arena) };
        }
        match deleted_dirs.get(&idx) {
            // A freed record's sequence number is one past the value its children recorded.
            Some(d) if chain.len() < 64 && !chain.contains(&idx) && (seq == d.seq || seq == d.seq.wrapping_sub(1)) => {
                chain.push(idx);
                idx = d.parent_idx;
                seq = d.parent_seq;
            }
            _ => break unknown_node(arena),
        }
    };
    for dir_idx in chain.into_iter().rev() {
        let d = &deleted_dirs[&dir_idx];
        parent = arena.push_undeleted(parent, &d.name, 0, 0, FLAG_DIR, dir_idx);
        made.insert(dir_idx, parent);
    }
    parent
}

fn read_exact_at(handle: HANDLE, offset: u64, buf: &mut [u8]) -> Result<(), String> {
    let mut new_pos: i64 = 0;
    let seek_ok = unsafe { SetFilePointerEx(handle, offset as i64, &mut new_pos, FILE_BEGIN) };
    if seek_ok == 0 {
        return Err("SetFilePointerEx failed on volume".into());
    }
    let mut bytes_read: u32 = 0;
    let read_ok = unsafe {
        ReadFile(
            handle,
            buf.as_mut_ptr(),
            buf.len() as u32,
            &mut bytes_read,
            std::ptr::null_mut(),
        )
    };
    if read_ok == 0 || bytes_read as usize != buf.len() {
        return Err("ReadFile failed on raw volume".into());
    }
    Ok(())
}

/// Applies NTFS multi-sector Update Sequence Array (USA) fixup (512-byte stride).
fn apply_usa_fixup(record: &mut [u8]) -> bool {
    if record.len() < 48 || &record[0..4] != b"FILE" {
        return false;
    }
    let usa_off = u16::from_le_bytes([record[4], record[5]]) as usize;
    let usa_count = u16::from_le_bytes([record[6], record[7]]) as usize;
    if usa_count < 2 || usa_off + usa_count * 2 > record.len() {
        return false;
    }
    let usn0 = record[usa_off];
    let usn1 = record[usa_off + 1];

    for i in 1..usa_count {
        let sector_tail = i * 512 - 2;
        if sector_tail + 2 > record.len() {
            break;
        }
        if record[sector_tail] != usn0 || record[sector_tail + 1] != usn1 {
            return false; // Torn write / corrupt MFT record
        }
        record[sector_tail] = record[usa_off + i * 2];
        record[sector_tail + 1] = record[usa_off + i * 2 + 1];
    }
    true
}

/// Decodes Record 0's non-resident $DATA (0x80) runlist into (byte_offset, byte_length) extents.
fn extract_mft_data_runs(rec0: &[u8], cluster_size: u64) -> Result<Vec<(u64, u64)>, String> {
    let mut off = u16::from_le_bytes([rec0[0x14], rec0[0x15]]) as usize;
    let mut extents = Vec::new();

    while off + 16 <= rec0.len() {
        let attr_type = u32::from_le_bytes(rec0[off..off + 4].try_into().unwrap());
        if attr_type == 0xFFFF_FFFF {
            break;
        }
        let attr_len = u32::from_le_bytes(rec0[off + 4..off + 8].try_into().unwrap()) as usize;
        if attr_len < 16 || off + attr_len > rec0.len() {
            break;
        }

        // Unnamed $DATA attribute (0x80)
        if attr_type == 0x80 && attr_len >= 0x40 && rec0[off + 8] == 1 && rec0[off + 9] == 0 {
            let run_off = off + u16::from_le_bytes([rec0[off + 0x20], rec0[off + 0x21]]) as usize;
            let mut pos = run_off;
            let mut current_lcn: i64 = 0;

            while pos < off + attr_len {
                let hdr = rec0[pos];
                pos += 1;
                if hdr == 0 {
                    break;
                }
                let len_bytes = (hdr & 0x0F) as usize;
                let off_bytes = ((hdr >> 4) & 0x0F) as usize;
                if len_bytes == 0 || len_bytes > 8 || off_bytes > 8 || pos + len_bytes + off_bytes > off + attr_len {
                    break;
                }

                let mut run_clusters: u64 = 0;
                for b in 0..len_bytes {
                    run_clusters |= (rec0[pos + b] as u64) << (b * 8);
                }
                pos += len_bytes;

                let mut delta_lcn: i64 = 0;
                for b in 0..off_bytes {
                    delta_lcn |= (rec0[pos + b] as i64) << (b * 8);
                }
                // Sign-extend relative LCN offset
                if off_bytes > 0 && (rec0[pos + off_bytes - 1] & 0x80) != 0 {
                    for b in off_bytes..8 {
                        delta_lcn |= 0xFFi64 << (b * 8);
                    }
                }
                pos += off_bytes;

                if off_bytes > 0 {
                    current_lcn += delta_lcn;
                    if current_lcn > 0 {
                        extents.push((
                            (current_lcn as u64) * cluster_size,
                            run_clusters * cluster_size,
                        ));
                    }
                }
            }
            break;
        }
        off += attr_len;
    }
    Ok(extents)
}

/// Decodes a data-run list into `(start cluster, cluster count)` pairs. Sparse runs
/// (no stored clusters) have no start cluster. Returns `None` on a malformed list.
fn decode_runs(rec: &[u8], mut pos: usize, end: usize) -> Option<Vec<(Option<u64>, u64)>> {
    let end = end.min(rec.len());
    let mut runs = Vec::new();
    let mut lcn: i64 = 0;
    while pos < end {
        let hdr = rec[pos];
        pos += 1;
        if hdr == 0 {
            break;
        }
        let len_bytes = (hdr & 0x0F) as usize;
        let off_bytes = (hdr >> 4) as usize;
        if len_bytes == 0 || len_bytes > 8 || off_bytes > 8 || pos + len_bytes + off_bytes > end {
            return None;
        }
        let mut len = 0u64;
        for b in 0..len_bytes {
            len |= (rec[pos + b] as u64) << (b * 8);
        }
        pos += len_bytes;
        if off_bytes == 0 {
            runs.push((None, len));
            continue;
        }
        let mut delta: i64 = 0;
        for b in 0..off_bytes {
            delta |= (rec[pos + b] as i64) << (b * 8);
        }
        if rec[pos + off_bytes - 1] & 0x80 != 0 {
            for b in off_bytes..8 {
                delta |= 0xFFi64 << (b * 8);
            }
        }
        pos += off_bytes;
        lcn = lcn.checked_add(delta)?;
        if lcn < 0 {
            return None;
        }
        runs.push((Some(lcn as u64), len));
    }
    Some(runs)
}

/// `(free clusters, stored clusters)` across a run list, or `None` if a run points outside the volume.
fn run_clusters_free(runs: &[(Option<u64>, u64)], bitmap: &ClusterBitmap) -> Option<(u64, u64)> {
    let (mut free, mut total) = (0u64, 0u64);
    for &(lcn, len) in runs {
        let Some(lcn) = lcn else { continue };
        if lcn.checked_add(len)? > bitmap.clusters() {
            return None;
        }
        total = total.checked_add(len)?;
        free += bitmap.count_free(lcn, len);
    }
    Some((free, total))
}

fn parse_single_mft_record(
    record_idx: u64,
    raw: &[u8],
    bitmap: Option<&ClusterBitmap>,
) -> Option<Parsed> {
    if raw.len() < 48 || &raw[0..4] != b"FILE" {
        return None;
    }
    let flags = u16::from_le_bytes([raw[0x16], raw[0x17]]);
    let in_use = (flags & 0x0001) != 0;
    // A freed record can only be reported when the bitmap shows whether its data survives.
    if !in_use && bitmap.is_none() {
        return None;
    }

    // Extension records (non-zero base reference) only continue another record's attributes.
    if u64::from_le_bytes(raw[0x20..0x28].try_into().unwrap()) != 0 {
        return None;
    }

    let mut rec = raw.to_vec();
    if !apply_usa_fixup(&mut rec) {
        return None;
    }

    let seq = u16::from_le_bytes([rec[0x10], rec[0x11]]);
    let is_dir = (flags & 0x0002) != 0;
    let mut off = u16::from_le_bytes([rec[0x14], rec[0x15]]) as usize;

    let mut best_name: Option<(u8, u64, u16, String)> = None; // (namespace, parent_idx, parent_seq, filename)
    let mut logical_size = 0u64;
    let mut allocated_size = 0u64;
    let mut has_data_attr = false;
    let mut fn_logical = 0u64;
    let mut fn_alloc = 0u64;
    // Only needed for freed files
    let mut has_attr_list = false;
    let mut data_resident = false;
    let mut data_flags = 0u16;
    let mut run_span: Option<(usize, usize)> = None;

    while off + 16 <= rec.len() {
        let attr_type = u32::from_le_bytes(rec[off..off + 4].try_into().unwrap());
        if attr_type == 0xFFFF_FFFF {
            break;
        }
        let attr_len = u32::from_le_bytes(rec[off + 4..off + 8].try_into().unwrap()) as usize;
        if attr_len < 16 || off + attr_len > rec.len() {
            break;
        }
        let non_resident = rec[off + 8];
        let attr_name_len = rec[off + 9];

        if attr_type == 0x20 {
            has_attr_list = true;
        } else if attr_type == 0x30 && non_resident == 0 && off + 24 <= rec.len() {
            // $FILE_NAME attribute
            let val_len = u32::from_le_bytes(rec[off + 16..off + 20].try_into().unwrap()) as usize;
            let val_off = off + u16::from_le_bytes([rec[off + 20], rec[off + 21]]) as usize;
            if val_len >= 66 && val_off + val_len <= off + attr_len {
                let parent_ref = u64::from_le_bytes(rec[val_off..val_off + 8].try_into().unwrap());
                let parent_idx = parent_ref & 0x0000_FFFF_FFFF_FFFF;
                let parent_seq = (parent_ref >> 48) as u16;
                let fn_a = u64::from_le_bytes(rec[val_off + 0x28..val_off + 0x30].try_into().unwrap());
                let fn_l = u64::from_le_bytes(rec[val_off + 0x30..val_off + 0x38].try_into().unwrap());
                let name_chars = rec[val_off + 64] as usize;
                let namespace = rec[val_off + 65]; // 2 = DOS 8.3 short name

                let str_byte_end = val_off + 66 + name_chars * 2;
                if str_byte_end <= off + attr_len {
                    // Prefer Win32 (1) / Win32&DOS (3) / POSIX (0) over DOS 8.3 (2)
                    let should_take = match &best_name {
                        None => true,
                        Some((prev_ns, _, _, _)) => *prev_ns == 2 && namespace != 2,
                    };
                    if should_take {
                        let utf16: Vec<u16> = rec[val_off + 66..str_byte_end]
                            .chunks_exact(2)
                            .map(|c| u16::from_le_bytes([c[0], c[1]]))
                            .collect();
                        let decoded = String::from_utf16_lossy(&utf16);
                        fn_alloc = fn_a;
                        fn_logical = fn_l;
                        best_name = Some((namespace, parent_idx, parent_seq, decoded));
                    }
                }
            }
        } else if attr_type == 0x80 && attr_name_len == 0 {
            // Primary unnamed $DATA stream
            if non_resident == 0 && off + 24 <= rec.len() {
                has_data_attr = true;
                data_resident = true;
                let val_len = u32::from_le_bytes(rec[off + 16..off + 20].try_into().unwrap()) as u64;
                logical_size += val_len;
                // Resident files live inside the 1KB MFT record and occupy 0 extra disk clusters!
            } else if non_resident == 1 && off + 0x38 <= rec.len() {
                let start_vcn = u64::from_le_bytes(rec[off + 0x10..off + 0x18].try_into().unwrap());
                if start_vcn == 0 {
                    has_data_attr = true;
                    data_flags = u16::from_le_bytes([rec[off + 0x0C], rec[off + 0x0D]]);
                    let run_off = u16::from_le_bytes([rec[off + 0x20], rec[off + 0x21]]) as usize;
                    run_span = Some((off + run_off, off + attr_len));
                    allocated_size += u64::from_le_bytes(rec[off + 0x28..off + 0x30].try_into().unwrap());
                    logical_size += u64::from_le_bytes(rec[off + 0x30..off + 0x38].try_into().unwrap());
                }
            }
        }

        off += attr_len;
    }

    let (_, parent_idx, parent_seq, name) = best_name?;
    if name == "." || name == "$MFT" {
        return None;
    }

    let freed_file_ok = !is_dir && has_data_attr && !has_attr_list;

    // Fallback to $FILE_NAME cached size if record's $DATA lives in an external $ATTRIBUTE_LIST
    if !is_dir && !has_data_attr {
        logical_size = fn_logical;
        allocated_size = fn_alloc;
    }

    let parsed = ParsedMftRecord {
        record_idx,
        seq,
        parent_idx,
        parent_seq,
        name,
        logical_size: if is_dir { 0 } else { logical_size },
        allocated_size: if is_dir { 0 } else { allocated_size },
        is_dir,
    };

    if in_use {
        return Some(Parsed::Live(parsed));
    }
    if is_dir {
        return Some(Parsed::DeletedDir(parsed));
    }

    // A freed file: report it only if its content can still be read back.
    if !freed_file_ok || parsed.logical_size == 0 {
        return None;
    }
    // Compressed (0x0001) and encrypted (0x4000) streams can't be copied out as plain bytes.
    if !data_resident && data_flags & 0x4001 != 0 {
        return None;
    }
    let bitmap = bitmap?;
    let partial = if data_resident {
        false
    } else {
        let (start, end) = run_span?;
        let runs = decode_runs(&rec, start, end)?;
        let (free, total) = run_clusters_free(&runs, bitmap)?;
        if total == 0 || free == 0 {
            return None; // every cluster has been reused
        }
        free < total
    };
    Some(Parsed::DeletedFile { rec: parsed, partial })
}

// ----------------------------------------------------------------------------------
// Recovery of permanently deleted files
// ----------------------------------------------------------------------------------

pub struct Recovered {
    pub path: PathBuf,
    pub bytes: u64,
    /// Bytes that sat in clusters since given to other files; written as zeros.
    pub lost_bytes: u64,
}

enum DataLayout {
    Resident(Vec<u8>),
    NonResident {
        runs: Vec<(Option<u64>, u64)>,
        real_size: u64,
        init_size: u64,
    },
}

fn find_data_layout(rec: &[u8]) -> Option<DataLayout> {
    let mut off = u16::from_le_bytes([rec[0x14], rec[0x15]]) as usize;
    while off + 16 <= rec.len() {
        let attr_type = u32::from_le_bytes(rec[off..off + 4].try_into().unwrap());
        if attr_type == 0xFFFF_FFFF {
            break;
        }
        let attr_len = u32::from_le_bytes(rec[off + 4..off + 8].try_into().unwrap()) as usize;
        if attr_len < 16 || off + attr_len > rec.len() {
            break;
        }
        if attr_type == 0x80 && rec[off + 9] == 0 {
            if rec[off + 8] == 0 {
                let val_len = u32::from_le_bytes(rec[off + 16..off + 20].try_into().unwrap()) as usize;
                let val_off = off + u16::from_le_bytes([rec[off + 20], rec[off + 21]]) as usize;
                if val_off + val_len > off + attr_len {
                    return None;
                }
                return Some(DataLayout::Resident(rec[val_off..val_off + val_len].to_vec()));
            }
            if off + 0x40 > rec.len() || u64::from_le_bytes(rec[off + 0x10..off + 0x18].try_into().unwrap()) != 0 {
                return None;
            }
            let run_off = u16::from_le_bytes([rec[off + 0x20], rec[off + 0x21]]) as usize;
            let real_size = u64::from_le_bytes(rec[off + 0x30..off + 0x38].try_into().unwrap());
            let init_size = u64::from_le_bytes(rec[off + 0x38..off + 0x40].try_into().unwrap());
            let runs = decode_runs(rec, off + run_off, off + attr_len)?;
            return Some(DataLayout::NonResident { runs, real_size, init_size });
        }
        off += attr_len;
    }
    None
}

/// A path in `dir` for `name` that doesn't exist yet: `name`, `name (recovered)`, `name (recovered 2)`...
fn unique_destination(dir: &Path, name: &str) -> Result<(PathBuf, std::fs::File), String> {
    let clean: String = name
        .chars()
        .map(|c| if matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control() { '_' } else { c })
        .collect();
    let clean = clean.trim_end_matches(['.', ' ']).to_string();
    let clean = if clean.is_empty() { "recovered_file".to_string() } else { clean };
    let (stem, ext) = match clean.rfind('.') {
        Some(i) if i > 0 => (clean[..i].to_string(), clean[i..].to_string()),
        _ => (clean.clone(), String::new()),
    };
    for n in 0..1000u32 {
        let candidate = match n {
            0 => clean.clone(),
            1 => format!("{stem} (recovered){ext}"),
            _ => format!("{stem} (recovered {n}){ext}"),
        };
        let path = dir.join(candidate);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(f) => return Ok((path, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Can't create {}: {}", path.display(), e)),
        }
    }
    Err("Too many files with this name already exist in the destination".into())
}

/// Copies a permanently deleted file's content from the raw volume into `dest_dir`.
///
/// The MFT record is read again and checked against what the scan saw (still freed, same
/// name), and the cluster bitmap is re-read, so a file whose space was taken since the scan is
/// reported rather than written out as someone else's data.
pub fn recover_deleted_file(
    drive_letter: char,
    record_idx: u64,
    expected_name: &str,
    dest_dir: &Path,
) -> Result<Recovered, String> {
    let handle = open_volume(drive_letter)?;
    let result = recover_inner(handle, record_idx, expected_name, dest_dir);
    unsafe {
        CloseHandle(handle);
    }
    result
}

fn recover_inner(
    handle: HANDLE,
    record_idx: u64,
    expected_name: &str,
    dest_dir: &Path,
) -> Result<Recovered, String> {
    let geo = read_geometry(handle)?;
    let extents = read_mft_extents(handle, &geo)?;
    let bitmap = read_cluster_bitmap(handle, &geo, &extents).ok_or("Couldn't read the volume's cluster bitmap")?;
    let rec = read_mft_record(handle, &geo, &extents, record_idx)?;

    // Re-validate through the same parser as the scan.
    match parse_single_mft_record(record_idx, &rec_with_usa_stub(&rec), Some(&bitmap)) {
        Some(Parsed::DeletedFile { rec: info, .. }) if info.name == expected_name => {}
        Some(Parsed::Live(_)) => return Err("Windows has since reused this file's record. It can't be recovered.".into()),
        _ => return Err("This file's data has since been overwritten and can't be recovered.".into()),
    }
    let layout = find_data_layout(&rec).ok_or("Couldn't read the file's data layout")?;

    let (path, mut out) = unique_destination(dest_dir, expected_name)?;
    let written = write_recovered(handle, &geo, &bitmap, layout, &mut out);
    drop(out);
    match written {
        Ok((bytes, lost_bytes)) => Ok(Recovered { path, bytes, lost_bytes }),
        Err(e) => {
            let _ = std::fs::remove_file(&path);
            Err(e)
        }
    }
}

/// `parse_single_mft_record` expects a raw record and applies the fixup itself. The record we
/// hold is already fixed up, so re-create a form that passes the check: with every sector-tail
/// guard bytes equal to the update sequence number.
fn rec_with_usa_stub(fixed: &[u8]) -> Vec<u8> {
    let mut raw = fixed.to_vec();
    let usa_off = u16::from_le_bytes([raw[4], raw[5]]) as usize;
    let usa_count = u16::from_le_bytes([raw[6], raw[7]]) as usize;
    if usa_off + usa_count * 2 <= raw.len() {
        let (u0, u1) = (raw[usa_off], raw[usa_off + 1]);
        for i in 1..usa_count {
            let tail = i * 512 - 2;
            if tail + 2 <= raw.len() {
                // The fixup already restored the real bytes; keep them in the array so the
                // parser's own fixup restores them again.
                raw[usa_off + i * 2] = raw[tail];
                raw[usa_off + i * 2 + 1] = raw[tail + 1];
                raw[tail] = u0;
                raw[tail + 1] = u1;
            }
        }
    }
    raw
}

fn write_recovered(
    handle: HANDLE,
    geo: &Geometry,
    bitmap: &ClusterBitmap,
    layout: DataLayout,
    out: &mut std::fs::File,
) -> Result<(u64, u64), String> {
    let io = |e: std::io::Error| format!("Write failed: {}", e);
    let (runs, real_size, init_size) = match layout {
        DataLayout::Resident(data) => {
            out.write_all(&data).map_err(io)?;
            return Ok((data.len() as u64, 0));
        }
        DataLayout::NonResident { runs, real_size, init_size } => (runs, real_size, init_size),
    };
    let cs = geo.cluster_size;
    // Bytes past the initialised size read as zero regardless of what the clusters hold.
    let data_limit = init_size.min(real_size);
    let stored: u64 = runs.iter().map(|r| r.1).sum::<u64>().saturating_mul(cs);
    if stored < real_size.min(init_size) {
        return Err("The file's cluster list is shorter than its size; it can't be recovered.".into());
    }

    const MAX_PIECE: u64 = 1024 * 1024;
    let piece_cap = MAX_PIECE.max(cs);
    let zeros = vec![0u8; piece_cap as usize];
    let mut remaining = data_limit; // real bytes still to write
    let mut lost = 0u64;
    let mut buf = vec![0u8; piece_cap as usize];

    'runs: for (lcn, len) in runs {
        let mut cluster = 0u64;
        while cluster < len {
            if remaining == 0 {
                break 'runs;
            }
            // Group consecutive clusters with the same state so each read is one sequential block.
            let first = lcn.map(|l| l + cluster);
            let state_free = first.map(|l| !bitmap.is_allocated(l));
            let max_clusters = (piece_cap / cs).min(len - cluster);
            let mut n = 1u64;
            while n < max_clusters {
                match first {
                    Some(l) if state_free == Some(!bitmap.is_allocated(l + n)) => n += 1,
                    Some(_) => break,
                    None => n += 1,
                }
            }
            let piece_bytes = n * cs;
            let take = piece_bytes.min(remaining);
            match (first, state_free) {
                (Some(l), Some(true)) => {
                    read_exact_at(handle, l * cs, &mut buf[..piece_bytes as usize])?;
                    out.write_all(&buf[..take as usize]).map_err(io)?;
                }
                (Some(_), _) => {
                    lost += take;
                    out.write_all(&zeros[..take as usize]).map_err(io)?;
                }
                (None, _) => out.write_all(&zeros[..take as usize]).map_err(io)?,
            }
            remaining -= take;
            cluster += n;
        }
    }
    if remaining > 0 {
        return Err("The file's cluster list ended early; it can't be recovered.".into());
    }
    out.set_len(real_size).map_err(io)?;
    Ok((real_size, lost))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bitmap_with_used(total_bytes: usize, used: &[u64]) -> ClusterBitmap {
        let mut bits = vec![0u8; total_bytes];
        for &c in used {
            bits[(c / 8) as usize] |= 1 << (c % 8);
        }
        ClusterBitmap { bits }
    }

    #[test]
    fn counts_free_clusters_across_byte_boundaries() {
        let bm = bitmap_with_used(8, &[3, 10, 11, 40]);
        assert_eq!(bm.count_free(0, 64), 60);
        assert_eq!(bm.count_free(2, 3), 2); // clusters 2,3,4 with 3 used
        assert_eq!(bm.count_free(9, 4), 2); // 9,10,11,12 with 10,11 used
        assert_eq!(bm.count_free(60, 10), 4, "clusters past the bitmap count as used");
        assert!(bm.is_allocated(1000));
    }

    #[test]
    fn decodes_runs_with_negative_offsets_and_sparse_holes() {
        // 4 clusters at 0x100; 2 clusters at -16 (0xF0); a 3-cluster hole; end.
        let list = [0x21, 0x04, 0x00, 0x01, 0x11, 0x02, 0xF0, 0x01, 0x03, 0x00];
        let runs = decode_runs(&list, 0, list.len()).unwrap();
        assert_eq!(runs, vec![(Some(0x100), 4), (Some(0xF0), 2), (None, 3)]);
        assert!(decode_runs(&[0x21, 0x04], 0, 2).is_none(), "truncated run");
        assert!(decode_runs(&[0x11, 0x01, 0x80, 0x00], 0, 4).is_none(), "negative start cluster");
    }

    struct Sample {
        in_use: bool,
        is_dir: bool,
        data_flags: u16,
        runlist: Vec<u8>,
    }

    fn put16(b: &mut [u8], at: usize, v: u16) {
        b[at..at + 2].copy_from_slice(&v.to_le_bytes());
    }
    fn put32(b: &mut [u8], at: usize, v: u32) {
        b[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn put64(b: &mut [u8], at: usize, v: u64) {
        b[at..at + 8].copy_from_slice(&v.to_le_bytes());
    }

    /// A 1 KB MFT record named "a.txt" in folder record 100 (sequence 3) with a non-resident $DATA.
    fn record(s: &Sample) -> Vec<u8> {
        let mut r = vec![0u8; 1024];
        r[0..4].copy_from_slice(b"FILE");
        put16(&mut r, 4, 0x30); // update sequence array offset
        put16(&mut r, 6, 3); // USN + 2 sector entries
        put16(&mut r, 0x10, 7); // sequence number
        put16(&mut r, 0x14, 0x38); // first attribute
        put16(&mut r, 0x16, (s.in_use as u16) | if s.is_dir { 2 } else { 0 });
        put16(&mut r, 0x30, 0x0001); // USN; original sector-tail bytes are zero
        for tail in [510, 1022] {
            put16(&mut r, tail, 0x0001);
        }

        // $FILE_NAME (resident), 5 UTF-16 chars
        let mut at = 0x38;
        let val_len = 0x42 + 5 * 2;
        let attr_len = (0x18 + val_len + 7) & !7;
        put32(&mut r, at, 0x30);
        put32(&mut r, at + 4, attr_len as u32);
        put32(&mut r, at + 0x10, val_len as u32);
        put16(&mut r, at + 0x14, 0x18);
        let v = at + 0x18;
        put64(&mut r, v, 100 | (3u64 << 48)); // parent record 100, sequence 3
        r[v + 64] = 5;
        r[v + 65] = 1; // Win32 namespace
        for (i, c) in "a.txt".encode_utf16().enumerate() {
            put16(&mut r, v + 66 + i * 2, c);
        }
        at += attr_len;

        // $DATA (non-resident): 8192 bytes in the supplied run list
        let attr_len = (0x40 + s.runlist.len() + 7) & !7;
        put32(&mut r, at, 0x80);
        put32(&mut r, at + 4, attr_len as u32);
        r[at + 8] = 1;
        put16(&mut r, at + 0x0C, s.data_flags);
        put16(&mut r, at + 0x20, 0x40);
        put64(&mut r, at + 0x28, 8192);
        put64(&mut r, at + 0x30, 5000);
        put64(&mut r, at + 0x38, 5000);
        r[at + 0x40..at + 0x40 + s.runlist.len()].copy_from_slice(&s.runlist);
        at += attr_len;
        put32(&mut r, at, 0xFFFF_FFFF);
        r
    }

    fn sample(in_use: bool) -> Sample {
        // two clusters at cluster 20
        Sample { in_use, is_dir: false, data_flags: 0, runlist: vec![0x11, 0x02, 0x14, 0x00] }
    }

    fn parse(s: &Sample, bm: &ClusterBitmap) -> Option<Parsed> {
        parse_single_mft_record(50, &record(s), Some(bm))
    }

    #[test]
    fn live_records_are_reported_as_live() {
        let bm = bitmap_with_used(16, &[]);
        let Some(Parsed::Live(rec)) = parse(&sample(true), &bm) else { panic!("expected live") };
        assert_eq!((rec.name.as_str(), rec.parent_idx, rec.parent_seq, rec.seq), ("a.txt", 100, 3, 7));
        assert_eq!((rec.logical_size, rec.allocated_size), (5000, 8192));
    }

    #[test]
    fn freed_file_with_free_clusters_is_recoverable() {
        let bm = bitmap_with_used(16, &[]);
        let Some(Parsed::DeletedFile { rec, partial }) = parse(&sample(false), &bm) else { panic!("expected deleted file") };
        assert_eq!((rec.record_idx, rec.logical_size, partial), (50, 5000, false));
    }

    #[test]
    fn freed_file_with_some_clusters_reused_is_partial() {
        let bm = bitmap_with_used(16, &[21]);
        let Some(Parsed::DeletedFile { partial, .. }) = parse(&sample(false), &bm) else { panic!("expected deleted file") };
        assert!(partial);
    }

    #[test]
    fn freed_file_with_every_cluster_reused_is_dropped() {
        let bm = bitmap_with_used(16, &[20, 21]);
        assert!(parse(&sample(false), &bm).is_none());
    }

    #[test]
    fn compressed_or_encrypted_freed_files_are_dropped() {
        let bm = bitmap_with_used(16, &[]);
        for flags in [0x0001u16, 0x4000] {
            let mut s = sample(false);
            s.data_flags = flags;
            assert!(parse(&s, &bm).is_none(), "flags {flags:#x}");
        }
    }

    #[test]
    fn freed_records_are_ignored_without_a_bitmap() {
        assert!(parse_single_mft_record(50, &record(&sample(false)), None).is_none());
    }

    #[test]
    fn freed_folders_are_kept_for_path_building() {
        let bm = bitmap_with_used(16, &[]);
        let mut s = sample(false);
        s.is_dir = true;
        assert!(matches!(parse(&s, &bm), Some(Parsed::DeletedDir(_))));
    }

    #[test]
    fn record_stub_round_trips_through_the_parser() {
        let bm = bitmap_with_used(16, &[]);
        let mut fixed = record(&sample(false));
        assert!(apply_usa_fixup(&mut fixed));
        let again = rec_with_usa_stub(&fixed);
        assert!(matches!(
            parse_single_mft_record(50, &again, Some(&bm)),
            Some(Parsed::DeletedFile { .. })
        ));
    }

    #[test]
    fn data_layout_reads_runs_and_sizes() {
        let mut fixed = record(&sample(false));
        assert!(apply_usa_fixup(&mut fixed));
        match find_data_layout(&fixed) {
            Some(DataLayout::NonResident { runs, real_size, init_size }) => {
                assert_eq!(runs, vec![(Some(20), 2)]);
                assert_eq!((real_size, init_size), (5000, 5000));
            }
            _ => panic!("expected non-resident layout"),
        }
    }

    #[test]
    fn deleted_parent_resolution_builds_the_original_path() {
        let mut arena = DriveArena::with_capacity(PathBuf::from("C:\\"), 8);
        let users = arena.push_node(0, "Users", 0, 0, FLAG_DIR);
        arena.finalize_hierarchy();
        let mut mft: FxHashMap<u64, NodeId> = FxHashMap::default();
        mft.insert(5, 0);
        mft.insert(60, users);
        let mut seqs = FxHashMap::default();
        seqs.insert(60u64, 2u16);
        let dir = |idx, seq, parent_idx, parent_seq, name: &str| ParsedMftRecord {
            record_idx: idx, seq, parent_idx, parent_seq, name: name.into(),
            logical_size: 0, allocated_size: 0, is_dir: true,
        };
        let mut gone = FxHashMap::default();
        gone.insert(70u64, dir(70, 5, 60, 2, "me")); // freed: children recorded seq 4
        gone.insert(71u64, dir(71, 9, 70, 4, "old"));
        let (mut made, mut unknown) = (FxHashMap::default(), None);

        let p = resolve_deleted_parent(&mut arena, &mft, &seqs, &gone, &mut made, &mut unknown, 71, 8);
        let leaf = arena.push_undeleted(p, "f.txt", 1, 1, 0, 50);
        assert_eq!(arena.full_path(leaf), PathBuf::from("C:\\").join("Users").join("me").join("old").join("f.txt"));

        // A live folder whose record was reused (sequence mismatch) is not trusted.
        let p = resolve_deleted_parent(&mut arena, &mft, &seqs, &gone, &mut made, &mut unknown, 60, 1);
        assert_eq!(arena.node_name(p), "[unknown folder]");
        assert_eq!(arena.nodes[users as usize].children_len, 0, "undeleted nodes never join children");
    }
}
