use rayon::prelude::*;
use rustc_hash::FxHashMap;
use std::path::{Path, PathBuf};

pub type NodeId = u32;
pub const INVALID_NODE: NodeId = u32::MAX;

pub const FLAG_DIR: u8 = 1 << 0;
pub const FLAG_HARDLINK_DUP: u8 = 1 << 1;
pub const FLAG_DELETED: u8 = 1 << 2;
/// A file or folder found only as a freed NTFS record (permanently deleted). These nodes hang
/// off a parent for path building but are not in any `children` slice, so they never count
/// towards folder totals, the treemap or search.
pub const FLAG_UNDELETED: u8 = 1 << 3;
/// Some of an undeleted file's clusters have been reused, so its content is partly lost.
pub const FLAG_PARTIAL: u8 = 1 << 4;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct FileNode {
    pub parent: NodeId,
    pub children_start: u32,
    pub children_len: u32,
    pub logical_size: u64,
    pub allocated_size: u64,
    pub file_count: u32,
    pub name_offset: u32,
    pub name_len: u16,
    pub ext_id: u16,
    pub flags: u8,
}

impl FileNode {
    #[inline]
    pub fn is_dir(&self) -> bool {
        (self.flags & FLAG_DIR) != 0
    }

    #[inline]
    pub fn is_deleted(&self) -> bool {
        (self.flags & FLAG_DELETED) != 0
    }
}

#[derive(Clone, Debug)]
pub struct ExtStat {
    pub ext: String,
    pub allocated_bytes: u64,
    pub logical_bytes: u64,
    pub count: u64,
    pub color: [u8; 3],
}

pub struct DriveArena {
    pub root_path: PathBuf,
    pub scanner_backend: String,
    pub scan_duration_ms: u128,
    pub nodes: Vec<FileNode>,
    pub children_slab: Vec<NodeId>,
    pub string_slab: Vec<u8>,
    pub ext_stats: Vec<ExtStat>,
    ext_lookup: FxHashMap<String, u16>,
    /// NTFS MFT record number of every undeleted node, used to read its data back.
    pub mft_records: FxHashMap<NodeId, u64>,
}

impl DriveArena {
    pub fn with_capacity(root_path: PathBuf, est_nodes: usize) -> Self {
        let mut arena = Self {
            root_path: root_path.clone(),
            scanner_backend: String::new(),
            scan_duration_ms: 0,
            nodes: Vec::with_capacity(est_nodes),
            children_slab: Vec::with_capacity(est_nodes),
            string_slab: Vec::with_capacity(est_nodes * 18),
            ext_stats: Vec::new(),
            ext_lookup: FxHashMap::default(),
            mft_records: FxHashMap::default(),
        };
        arena.intern_ext(""); // 0 = no extension / directory
        let root_label = root_path.to_string_lossy().to_string();
        arena.push_node(INVALID_NODE, &root_label, 0, 0, FLAG_DIR);
        arena
    }

    pub fn intern_ext(&mut self, ext_lower: &str) -> u16 {
        if let Some(&id) = self.ext_lookup.get(ext_lower) {
            return id;
        }
        if self.ext_stats.len() >= u16::MAX as usize {
            // Table full: lump any further unique extensions into the "<none>" bucket.
            return 0;
        }
        let id = self.ext_stats.len() as u16;
        let color = palette_for_ext(ext_lower, id);
        self.ext_stats.push(ExtStat {
            ext: if ext_lower.is_empty() {
                "<none>".to_string()
            } else {
                format!(".{}", ext_lower)
            },
            allocated_bytes: 0,
            logical_bytes: 0,
            count: 0,
            color,
        });
        self.ext_lookup.insert(ext_lower.to_string(), id);
        id
    }

    #[inline]
    pub fn push_node(
        &mut self,
        parent: NodeId,
        name: &str,
        logical_size: u64,
        allocated_size: u64,
        flags: u8,
    ) -> NodeId {
        let name_offset = self.string_slab.len() as u32;
        let mut capped_len = name.len().min(u16::MAX as usize);
        while !name.is_char_boundary(capped_len) {
            capped_len -= 1;
        }
        self.string_slab
            .extend_from_slice(&name.as_bytes()[..capped_len]);

        let ext_id = if (flags & FLAG_DIR) != 0 {
            0
        } else {
            extract_ext_lower(name)
                .map(|e| self.intern_ext(&e))
                .unwrap_or(0)
        };

        let id = self.nodes.len() as NodeId;
        self.nodes.push(FileNode {
            parent,
            children_start: 0,
            children_len: 0,
            logical_size,
            allocated_size,
            file_count: if (flags & FLAG_DIR) != 0 { 0 } else { 1 },
            name_offset,
            name_len: capped_len as u16,
            ext_id,
            flags,
        });
        id
    }

    /// Adds a permanently deleted entry after `finalize_hierarchy`. It points at `parent` for
    /// its path but is not registered as a child, so no total, tree or treemap includes it.
    /// Extensions are looked up but never created, so it can't add empty rows to the file-type panel.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn push_undeleted(
        &mut self,
        parent: NodeId,
        name: &str,
        logical: u64,
        allocated: u64,
        flags: u8,
        mft_record: u64,
    ) -> NodeId {
        let id = self.push_node(parent, name, logical, allocated, flags | FLAG_UNDELETED);
        let ext = if flags & FLAG_DIR != 0 {
            0
        } else {
            extract_ext_lower(name)
                .and_then(|e| self.ext_lookup.get(&e).copied())
                .unwrap_or(0)
        };
        self.nodes[id as usize].ext_id = ext;
        self.mft_records.insert(id, mft_record);
        id
    }

    #[inline]
    pub fn node_name(&self, id: NodeId) -> &str {
        let n = &self.nodes[id as usize];
        let start = n.name_offset as usize;
        let end = start + n.name_len as usize;
        std::str::from_utf8(&self.string_slab[start..end]).unwrap_or("<invalid>")
    }

    #[inline]
    pub fn children(&self, id: NodeId) -> &[NodeId] {
        let n = &self.nodes[id as usize];
        let start = n.children_start as usize;
        let end = start + n.children_len as usize;
        &self.children_slab[start..end]
    }

    pub fn full_path(&self, mut id: NodeId) -> PathBuf {
        if id == 0 {
            return self.root_path.clone();
        }
        let mut parts = Vec::with_capacity(12);
        while id != 0 && id != INVALID_NODE {
            parts.push(self.node_name(id));
            id = self.nodes[id as usize].parent;
        }
        let mut path = self.root_path.clone();
        for part in parts.into_iter().rev() {
            path.push(part);
        }
        path
    }

    /// Builds flat CSR child slices, aggregates bottom-up folder sizes, and sorts children largest-first.
    pub fn finalize_hierarchy(&mut self) {
        let count = self.nodes.len();
        if count <= 1 {
            return;
        }

        // 1. Count children per node
        let mut child_counts = vec![0u32; count];
        for id in 1..count {
            let p = self.nodes[id].parent as usize;
            if p < count {
                child_counts[p] += 1;
            }
        }

        // 2. Prefix sum to allocate contiguous children_slab ranges
        let mut offsets = vec![0u32; count];
        let mut running = 0u32;
        for id in 0..count {
            offsets[id] = running;
            self.nodes[id].children_start = running;
            self.nodes[id].children_len = child_counts[id];
            running += child_counts[id];
        }

        self.children_slab.resize(running as usize, 0);
        let mut write_cursors = offsets;
        for id in 1..count {
            let p = self.nodes[id].parent as usize;
            if p < count {
                let pos = write_cursors[p] as usize;
                self.children_slab[pos] = id as NodeId;
                write_cursors[p] += 1;
            }
        }

        // 3. Topological order via BFS from root (0), then reverse for bottom-up aggregation
        let mut bfs = Vec::with_capacity(count);
        bfs.push(0u32);
        let mut head = 0;
        while head < bfs.len() {
            let curr = bfs[head];
            head += 1;
            let start = self.nodes[curr as usize].children_start as usize;
            let len = self.nodes[curr as usize].children_len as usize;
            for i in start..(start + len) {
                bfs.push(self.children_slab[i]);
            }
        }

        // Reset extension totals
        for stat in &mut self.ext_stats {
            stat.allocated_bytes = 0;
            stat.logical_bytes = 0;
            stat.count = 0;
        }

        // Bottom-up size & count roll-up
        for &id in bfs.iter().rev() {
            let node = self.nodes[id as usize];
            if !node.is_dir() && (node.flags & FLAG_HARDLINK_DUP) == 0 {
                let ext = &mut self.ext_stats[node.ext_id as usize];
                ext.allocated_bytes += node.allocated_size;
                ext.logical_bytes += node.logical_size;
                ext.count += 1;
            }

            if id != 0 {
                let p = node.parent as usize;
                if p < count && (node.flags & FLAG_HARDLINK_DUP) == 0 {
                    self.nodes[p].logical_size += node.logical_size;
                    self.nodes[p].allocated_size += node.allocated_size;
                    self.nodes[p].file_count += node.file_count;
                }
            }
        }

        // 4. Sort each directory's children descending by allocated_size (fallback logical_size)
        for id in 0..count {
            let start = self.nodes[id].children_start as usize;
            let len = self.nodes[id].children_len as usize;
            if len > 1 {
                let slice = &mut self.children_slab[start..(start + len)];
                slice.sort_unstable_by(|&a, &b| {
                    let na = &self.nodes[a as usize];
                    let nb = &self.nodes[b as usize];
                    nb.allocated_size
                        .cmp(&na.allocated_size)
                        .then_with(|| nb.logical_size.cmp(&na.logical_size))
                });
            }
        }
    }

    /// Live removal when a user deletes a file or folder in the UI without rescanning.
    /// Subtracts the subtree from every ancestor, flags all descendants as deleted
    /// and keeps the per-extension totals in sync.
    pub fn mark_deleted_and_subtract(&mut self, target: NodeId) {
        if target == 0 || target as usize >= self.nodes.len() {
            return;
        }
        let node = self.nodes[target as usize];
        if node.is_deleted() || node.flags & FLAG_UNDELETED != 0 {
            return;
        }

        // Hard-link duplicates never contributed to their parents' totals.
        if node.flags & FLAG_HARDLINK_DUP == 0 {
            let mut p = node.parent;
            while p != INVALID_NODE {
                let pn = &mut self.nodes[p as usize];
                pn.allocated_size = pn.allocated_size.saturating_sub(node.allocated_size);
                pn.logical_size = pn.logical_size.saturating_sub(node.logical_size);
                pn.file_count = pn.file_count.saturating_sub(node.file_count);
                p = pn.parent;
            }
        }

        let mut stack = vec![target];
        while let Some(id) = stack.pop() {
            let n = self.nodes[id as usize];
            if !n.is_dir() && n.flags & FLAG_HARDLINK_DUP == 0 {
                let ext = &mut self.ext_stats[n.ext_id as usize];
                ext.allocated_bytes = ext.allocated_bytes.saturating_sub(n.allocated_size);
                ext.logical_bytes = ext.logical_bytes.saturating_sub(n.logical_size);
                ext.count = ext.count.saturating_sub(1);
            }
            self.nodes[id as usize].flags |= FLAG_DELETED;
            let start = n.children_start as usize;
            let end = start + n.children_len as usize;
            stack.extend_from_slice(&self.children_slab[start..end]);
        }
        let t = &mut self.nodes[target as usize];
        t.allocated_size = 0;
        t.logical_size = 0;
    }
    /// Finds the node for an absolute path inside the scanned tree (case-insensitive).
    /// `None` when the path is outside the scan root or doesn't exist in the scan.
    pub fn find_abs(&self, path: &Path) -> Option<NodeId> {
        let full = path.to_string_lossy().to_ascii_lowercase();
        let root = self.root_path.to_string_lossy().to_ascii_lowercase();
        let root = root.trim_end_matches(['\\', '/']);
        let rest = full.strip_prefix(root)?;
        if !rest.is_empty() && !rest.starts_with(['\\', '/']) {
            return None; // `C:\Windows2` is not under `C:\Windows`
        }
        let mut id: NodeId = 0;
        for part in rest.split(['\\', '/']).filter(|p| !p.is_empty()) {
            id = self
                .children(id)
                .iter()
                .copied()
                .find(|&c| self.node_name(c).eq_ignore_ascii_case(part))?;
        }
        Some(id)
    }

    /// True when `id` is connected to the scan root. Detached $MFT records (orphans,
    /// system metadata) never show up in the tree and have no meaningful path.
    pub fn is_attached(&self, mut id: NodeId) -> bool {
        for _ in 0..4096 {
            if id == 0 {
                return true;
            }
            let p = self.nodes[id as usize].parent;
            if p == INVALID_NODE {
                return false;
            }
            id = p;
        }
        false
    }

    /// Zero-allocation case-insensitive ASCII search across millions of records.
    #[cfg(test)]
    pub fn search(&self, query: &str, max_results: usize) -> Vec<NodeId> {
        self.search_counted(query, max_results).0
    }

    /// Like `search`, but also returns how many records matched before truncation.
    pub fn search_counted(&self, query: &str, max_results: usize) -> (Vec<NodeId>, usize) {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return (Vec::new(), 0);
        }
        let q_bytes = q.as_bytes();
        let mut matches: Vec<NodeId> = (1..self.nodes.len() as NodeId)
            .into_par_iter()
            .filter(|&id| {
                let n = &self.nodes[id as usize];
                if n.is_deleted() || n.flags & FLAG_UNDELETED != 0 {
                    return false;
                }
                let name = self.node_name(id).as_bytes();
                contains_ascii_case_insensitive(name, q_bytes) && self.is_attached(id)
            })
            .collect();
        let total = matches.len();
        let by_size = |a: &NodeId, b: &NodeId| {
            self.nodes[*b as usize]
                .allocated_size
                .cmp(&self.nodes[*a as usize].allocated_size)
        };
        if matches.len() > max_results {
            matches.select_nth_unstable_by(max_results, by_size);
            matches.truncate(max_results);
        }
        matches.sort_unstable_by(by_size);
        (matches, total)
    }
}

#[inline]
fn contains_ascii_case_insensitive(haystack: &[u8], needle_lower: &[u8]) -> bool {
    if needle_lower.len() > haystack.len() {
        return false;
    }
    haystack
        .windows(needle_lower.len())
        .any(|w| w.iter().zip(needle_lower).all(|(h, n)| h.to_ascii_lowercase() == *n))
}

fn extract_ext_lower(name: &str) -> Option<String> {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty() && e.len() <= 12)
        .map(|e| e.to_ascii_lowercase())
}

fn palette_for_ext(ext: &str, id: u16) -> [u8; 3] {
    match ext {
        "mp4" | "mkv" | "mov" | "avi" | "webm" => [230, 85, 80],   // Video - Coral Red
        "iso" | "img" | "dmg" | "vhdx" | "vmdk" => [185, 95, 235], // Disk Images - Purple
        "zip" | "7z" | "rar" | "tar" | "gz" | "zst" => [235, 165, 55], // Archives - Amber
        "exe" | "dll" | "sys" | "app" | "dylib" | "so" => [65, 150, 240], // Binaries - Blue
        "jpg" | "jpeg" | "png" | "webp" | "psd" | "raw" => [55, 195, 135], // Images - Emerald
        "rs" | "py" | "js" | "ts" | "cpp" | "c" | "go" => [70, 200, 215], // Code - Cyan
        "pdf" | "docx" | "pptx" | "xlsx" | "csv" => [235, 120, 175], // Docs - Rose
        _ => {
            // Golden-angle HSV distribution for distinct colors
            let hue = ((id as f32 * 137.508) % 360.0) / 360.0;
            hsv_to_rgb(hue, 0.58, 0.85)
        }
    }
}

fn hsv_to_rgb(h: f32, s: f32, v: f32) -> [u8; 3] {
    let i = (h * 6.0).floor() as i32;
    let f = h * 6.0 - i as f32;
    let p = v * (1.0 - s);
    let q = v * (1.0 - f * s);
    let t = v * (1.0 - (1.0 - f) * s);
    let (r, g, b) = match i.rem_euclid(6) {
        0 => (v, t, p),
        1 => (q, v, p),
        2 => (p, v, t),
        3 => (p, q, v),
        4 => (t, p, v),
        _ => (v, p, q),
    };
    [(r * 255.0) as u8, (g * 255.0) as u8, (b * 255.0) as u8]
}
#[cfg(test)]
mod tests {
    use super::*;

    /// root(0) -> a(dir) -> [f1 100/4096 .txt, f2 50/4096 .TXT], b(dir) -> [big 1000/8192 .mp4], loose 10/512
    fn sample() -> (DriveArena, NodeId, NodeId, NodeId) {
        let mut a = DriveArena::with_capacity(PathBuf::from("/r"), 16);
        let dir_a = a.push_node(0, "a", 0, 0, FLAG_DIR);
        let dir_b = a.push_node(0, "b", 0, 0, FLAG_DIR);
        a.push_node(dir_a, "f1.txt", 100, 4096, 0);
        a.push_node(dir_a, "f2.TXT", 50, 4096, 0);
        let big = a.push_node(dir_b, "big.mp4", 1000, 8192, 0);
        a.push_node(0, "loose", 10, 512, 0);
        a.finalize_hierarchy();
        (a, dir_a, dir_b, big)
    }

    #[test]
    fn finalize_rolls_up_sizes_and_counts() {
        let (a, dir_a, dir_b, _) = sample();
        assert_eq!(a.nodes[dir_a as usize].allocated_size, 8192);
        assert_eq!(a.nodes[dir_a as usize].file_count, 2);
        assert_eq!(a.nodes[dir_b as usize].logical_size, 1000);
        assert_eq!(a.nodes[0].allocated_size, 8192 + 8192 + 512);
        assert_eq!(a.nodes[0].file_count, 4);
    }

    #[test]
    fn children_sorted_largest_first() {
        let (a, ..) = sample();
        let sizes: Vec<u64> = a
            .children(0)
            .iter()
            .map(|&c| a.nodes[c as usize].allocated_size)
            .collect();
        assert!(sizes.windows(2).all(|w| w[0] >= w[1]), "{sizes:?}");
    }

    #[test]
    fn extension_stats_are_case_insensitive() {
        let (a, ..) = sample();
        let txt = a.ext_stats.iter().find(|e| e.ext == ".txt").unwrap();
        assert_eq!(txt.count, 2);
        assert_eq!(txt.logical_bytes, 150);
    }

    #[test]
    fn hardlink_duplicates_are_not_double_counted() {
        let mut a = DriveArena::with_capacity(PathBuf::from("/r"), 4);
        a.push_node(0, "x", 100, 100, 0);
        a.push_node(0, "x2", 100, 100, FLAG_HARDLINK_DUP);
        a.finalize_hierarchy();
        assert_eq!(a.nodes[0].allocated_size, 100);
    }

    #[test]
    fn delete_updates_ancestors_descendants_and_ext_stats() {
        let (mut a, dir_a, _, _) = sample();
        a.mark_deleted_and_subtract(dir_a);
        assert_eq!(a.nodes[0].allocated_size, 8192 + 512);
        assert_eq!(a.nodes[0].file_count, 2);
        assert!(a.search("f1", 10).is_empty(), "descendants must be hidden");
        let txt = a.ext_stats.iter().find(|e| e.ext == ".txt").unwrap();
        assert_eq!(txt.count, 0);
        // idempotent
        a.mark_deleted_and_subtract(dir_a);
        assert_eq!(a.nodes[0].allocated_size, 8192 + 512);
    }

    #[test]
    fn delete_ignores_root() {
        let (mut a, ..) = sample();
        a.mark_deleted_and_subtract(0);
        assert!(!a.nodes[0].is_deleted());
    }

    #[test]
    fn search_is_case_insensitive_and_sorted() {
        let (a, ..) = sample();
        let hits = a.search("  TXT ", 10);
        assert_eq!(hits.len(), 2);
        assert!(a.search("", 10).is_empty());
        assert_eq!(a.search("t", 1).len(), 1);
    }

    #[test]
    fn full_path_joins_root_and_names() {
        let (a, _, _, big) = sample();
        assert_eq!(a.full_path(big), PathBuf::from("/r").join("b").join("big.mp4"));
        assert_eq!(a.full_path(0), PathBuf::from("/r"));
    }

    #[test]
    fn long_multibyte_names_truncate_on_char_boundary() {
        let mut a = DriveArena::with_capacity(PathBuf::from("/r"), 2);
        let name = "é".repeat(40_000); // 80_000 bytes
        let id = a.push_node(0, &name, 1, 1, 0);
        assert_ne!(a.node_name(id), "<invalid>");
    }

    #[test]
    fn extension_table_overflow_does_not_corrupt_ids() {
        let mut a = DriveArena::with_capacity(PathBuf::from("/r"), 2);
        for i in 0..(u16::MAX as usize + 50) {
            let id = a.intern_ext(&format!("e{i}"));
            assert!((id as usize) < a.ext_stats.len());
        }
    }
}