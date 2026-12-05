use rustc_hash::FxHashMap;
use std::path::{Path, PathBuf};

pub type NodeId = u32;
pub const INVALID_NODE: NodeId = u32::MAX;

pub const FLAG_DIR: u8 = 1 << 0;
pub const FLAG_HARDLINK_DUP: u8 = 1 << 1;
pub const FLAG_DELETED: u8 = 1 << 2;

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
        let id = self.ext_stats.len().min(u16::MAX as usize) as u16;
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
        let name_bytes = name.as_bytes();
        let name_offset = self.string_slab.len() as u32;
        let capped_len = name_bytes.len().min(u16::MAX as usize);
        self.string_slab.extend_from_slice(&name_bytes[..capped_len]);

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

    /// Live O(depth) subtraction when a user deletes a file or folder in the UI without rescanning!
    pub fn mark_deleted_and_subtract(&mut self, target: NodeId) {
        let node = self.nodes[target as usize];
        if node.is_deleted() {
            return;
        }
        let sub_alloc = node.allocated_size;
        let sub_logic = node.logical_size;
        let sub_files = node.file_count;

        self.nodes[target as usize].flags |= FLAG_DELETED;
        self.nodes[target as usize].allocated_size = 0;
        self.nodes[target as usize].logical_size = 0;

        let mut p = node.parent;
        while p != INVALID_NODE {
            let pn = &mut self.nodes[p as usize];
            pn.allocated_size = pn.allocated_size.saturating_sub(sub_alloc);
            pn.logical_size = pn.logical_size.saturating_sub(sub_logic);
            pn.file_count = pn.file_count.saturating_sub(sub_files);
            p = pn.parent;
        }
    }

    /// Zero-allocation case-insensitive ASCII search across millions of records.
    pub fn search(&self, query: &str, max_results: usize) -> Vec<NodeId> {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return Vec::new();
        }
        let q_bytes = q.as_bytes();
        let mut matches: Vec<NodeId> = (1..self.nodes.len() as NodeId)
            .filter(|&id| {
                let n = &self.nodes[id as usize];
                if n.is_deleted() {
                    return false;
                }
                let name = self.node_name(id).as_bytes();
                contains_ascii_case_insensitive(name, q_bytes)
            })
            .collect();

        matches.sort_unstable_by(|&a, &b| {
            self.nodes[b as usize]
                .allocated_size
                .cmp(&self.nodes[a as usize].allocated_size)
        });
        matches.truncate(max_results);
        matches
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