#![cfg(windows)]

use crate::arena::{DriveArena, NodeId, FLAG_DIR, INVALID_NODE};
use crate::scanner::ScanProgress;
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_READ, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, SetFilePointerEx, FILE_BEGIN, FILE_FLAG_SEQUENTIAL_SCAN,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};

#[derive(Clone, Debug)]
struct ParsedMftRecord {
    record_idx: u64,
    parent_idx: u64,
    name: String,
    logical_size: u64,
    allocated_size: u64,
    is_dir: bool,
}

pub fn scan_ntfs_mft(
    drive_letter: char,
    root_path: &Path,
    progress: Arc<ScanProgress>,
) -> Result<DriveArena, String> {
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

    let result = read_and_parse_mft_volume(handle, root_path, progress);
    unsafe {
        CloseHandle(handle);
    }
    result
}

fn read_and_parse_mft_volume(
    handle: HANDLE,
    root_path: &Path,
    progress: Arc<ScanProgress>,
) -> Result<DriveArena, String> {
    // 1. Read 4096-byte aligned boot sector buffer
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

    // 2. Read Record 0 ($MFT itself) to extract $MFT Data Runs across the volume
    let mut rec0 = vec![0u8; record_size.max(4096)];
    read_exact_at(handle, mft_offset, &mut rec0)?;
    let mut mft_rec0 = rec0[..record_size].to_vec();
    if !apply_usa_fixup(&mut mft_rec0) {
        return Err("Invalid $MFT Record 0 header".into());
    }

    let extents = extract_mft_data_runs(&mft_rec0, cluster_size)?;
    if extents.is_empty() {
        return Err("Failed to decode $MFT data runs".into());
    }

    let total_mft_bytes: u64 = extents.iter().map(|(_, len)| *len).sum();
    let est_records = (total_mft_bytes / record_size as u64) as usize;

    // 3. Stream $MFT extents in 4 MB chunks and parse records in parallel via Rayon
    const CHUNK_SIZE: usize = 4 * 1024 * 1024;
    let mut chunk_buf = vec![0u8; CHUNK_SIZE];
    let mut parsed_records: Vec<ParsedMftRecord> = Vec::with_capacity(est_records / 2);
    let mut global_rec_idx: u64 = 0;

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

            let batch: Vec<ParsedMftRecord> = chunk_buf[..aligned_read]
                .par_chunks_exact(record_size)
                .enumerate()
                .filter_map(|(i, raw_slice)| {
                    let rec_num = base_idx + i as u64;
                    // Skip NTFS metadata system files (0..24) except Root Directory (5)
                    if rec_num == 5 || rec_num < 24 {
                        return None;
                    }
                    parse_single_mft_record(rec_num, raw_slice)
                })
                .collect();

            progress
                .scanned_items
                .fetch_add(batch.len() as u64, Ordering::Relaxed);
            parsed_records.extend(batch);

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

    // Pass 1: Insert all directories so parent NodeIds exist regardless of MFT record ordering.
    // They start detached; pass 2 attaches those that are reachable from the root.
    for rec in &parsed_records {
        if rec.is_dir {
            let id = arena.push_node(INVALID_NODE, &rec.name, 0, 0, FLAG_DIR);
            mft_to_arena.insert(rec.record_idx, id);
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
    Ok(arena)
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

fn parse_single_mft_record(record_idx: u64, raw: &[u8]) -> Option<ParsedMftRecord> {
    if raw.len() < 48 || &raw[0..4] != b"FILE" {
        return None;
    }
    let flags = u16::from_le_bytes([raw[0x16], raw[0x17]]);
    if (flags & 0x0001) == 0 {
        return None; // Record not in use (deleted)
    }

    // Extension records (non-zero base reference) only continue another record's attributes.
    if u64::from_le_bytes(raw[0x20..0x28].try_into().unwrap()) != 0 {
        return None;
    }

    let mut rec = raw.to_vec();
    if !apply_usa_fixup(&mut rec) {
        return None;
    }

    let is_dir = (flags & 0x0002) != 0;
    let mut off = u16::from_le_bytes([rec[0x14], rec[0x15]]) as usize;

    let mut best_name: Option<(u8, u64, String)> = None; // (namespace, parent_idx, filename)
    let mut logical_size = 0u64;
    let mut allocated_size = 0u64;
    let mut has_data_attr = false;
    let mut fn_logical = 0u64;
    let mut fn_alloc = 0u64;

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

        if attr_type == 0x30 && non_resident == 0 && off + 24 <= rec.len() {
            // $FILE_NAME attribute
            let val_len = u32::from_le_bytes(rec[off + 16..off + 20].try_into().unwrap()) as usize;
            let val_off = off + u16::from_le_bytes([rec[off + 20], rec[off + 21]]) as usize;
            if val_len >= 66 && val_off + val_len <= off + attr_len {
                let parent_ref = u64::from_le_bytes(rec[val_off..val_off + 8].try_into().unwrap());
                let parent_idx = parent_ref & 0x0000_FFFF_FFFF_FFFF;
                let fn_a = u64::from_le_bytes(rec[val_off + 0x28..val_off + 0x30].try_into().unwrap());
                let fn_l = u64::from_le_bytes(rec[val_off + 0x30..val_off + 0x38].try_into().unwrap());
                let name_chars = rec[val_off + 64] as usize;
                let namespace = rec[val_off + 65]; // 2 = DOS 8.3 short name

                let str_byte_end = val_off + 66 + name_chars * 2;
                if str_byte_end <= off + attr_len {
                    // Prefer Win32 (1) / Win32&DOS (3) / POSIX (0) over DOS 8.3 (2)
                    let should_take = match &best_name {
                        None => true,
                        Some((prev_ns, _, _)) => *prev_ns == 2 && namespace != 2,
                    };
                    if should_take {
                        let utf16: Vec<u16> = rec[val_off + 66..str_byte_end]
                            .chunks_exact(2)
                            .map(|c| u16::from_le_bytes([c[0], c[1]]))
                            .collect();
                        let decoded = String::from_utf16_lossy(&utf16);
                        fn_alloc = fn_a;
                        fn_logical = fn_l;
                        best_name = Some((namespace, parent_idx, decoded));
                    }
                }
            }
        } else if attr_type == 0x80 && attr_name_len == 0 {
            // Primary unnamed $DATA stream
            if non_resident == 0 && off + 24 <= rec.len() {
                has_data_attr = true;
                let val_len = u32::from_le_bytes(rec[off + 16..off + 20].try_into().unwrap()) as u64;
                logical_size += val_len;
                // Resident files live inside the 1KB MFT record and occupy 0 extra disk clusters!
            } else if non_resident == 1 && off + 0x38 <= rec.len() {
                let start_vcn = u64::from_le_bytes(rec[off + 0x10..off + 0x18].try_into().unwrap());
                if start_vcn == 0 {
                    has_data_attr = true;
                    allocated_size += u64::from_le_bytes(rec[off + 0x28..off + 0x30].try_into().unwrap());
                    logical_size += u64::from_le_bytes(rec[off + 0x30..off + 0x38].try_into().unwrap());
                }
            }
        }

        off += attr_len;
    }

    let (_, parent_idx, name) = best_name?;
    if name == "." || name == "$MFT" {
        return None;
    }

    // Fallback to $FILE_NAME cached size if record's $DATA lives in an external $ATTRIBUTE_LIST
    if !is_dir && !has_data_attr {
        logical_size = fn_logical;
        allocated_size = fn_alloc;
    }

    Some(ParsedMftRecord {
        record_idx,
        parent_idx,
        name,
        logical_size: if is_dir { 0 } else { logical_size },
        allocated_size: if is_dir { 0 } else { allocated_size },
        is_dir,
    })
}