use crate::arena::{DriveArena, NodeId};

#[derive(Clone, Copy, Debug)]
pub struct LayoutRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

#[derive(Clone, Copy, Debug)]
pub struct TreemapTile {
    pub node_id: NodeId,
    pub rect: LayoutRect,
    pub depth: u8,
}

pub fn build_treemap(
    arena: &DriveArena,
    focus_root: NodeId,
    bounds: LayoutRect,
    use_allocated: bool,
    max_depth: u8,
) -> Vec<TreemapTile> {
    let mut tiles = Vec::with_capacity(4096);
    layout_node_recursive(arena, focus_root, bounds, use_allocated, 0, max_depth, &mut tiles);
    tiles
}

fn layout_node_recursive(
    arena: &DriveArena,
    parent_id: NodeId,
    bounds: LayoutRect,
    use_allocated: bool,
    depth: u8,
    max_depth: u8,
    out: &mut Vec<TreemapTile>,
) {
    if bounds.w < 2.5 || bounds.h < 2.5 || depth > max_depth {
        return;
    }

    let children = arena.children(parent_id);
    if children.is_empty() {
        return;
    }

    let items: Vec<(NodeId, f64)> = children
        .iter()
        .copied()
        .filter_map(|cid| {
            let n = &arena.nodes[cid as usize];
            if n.is_deleted() {
                return None;
            }
            let size = if use_allocated {
                n.allocated_size
            } else {
                n.logical_size
            };
            if size > 0 {
                Some((cid, size as f64))
            } else {
                None
            }
        })
        .take(250) // Cap tiny tail items per directory for crisp visual legibility
        .collect();

    let total_weight: f64 = items.iter().map(|(_, w)| *w).sum();
    if total_weight <= 0.0 {
        return;
    }

    let mut level_rects = Vec::with_capacity(items.len());
    squarify_slice(&items, total_weight, bounds, &mut level_rects);

    for (cid, rect) in level_rects {
        if rect.w < 2.0 || rect.h < 2.0 {
            continue;
        }
        let is_dir = arena.nodes[cid as usize].is_dir();
        if is_dir && depth < max_depth && rect.w > 12.0 && rect.h > 12.0 {
            // Inset directory padding slightly to expose structural grouping
            let inner = LayoutRect {
                x: rect.x + 1.0,
                y: rect.y + 1.0,
                w: (rect.w - 2.0).max(0.0),
                h: (rect.h - 2.0).max(0.0),
            };
            layout_node_recursive(
                arena,
                cid,
                inner,
                use_allocated,
                depth + 1,
                max_depth,
                out,
            );
        } else {
            out.push(TreemapTile {
                node_id: cid,
                rect,
                depth,
            });
        }
    }
}

fn squarify_slice(
    items: &[(NodeId, f64)],
    mut remaining_weight: f64,
    mut bounds: LayoutRect,
    out: &mut Vec<(NodeId, LayoutRect)>,
) {
    let mut idx = 0;
    let mut row: Vec<(NodeId, f64)> = Vec::with_capacity(16);

    while idx < items.len() && bounds.w > 0.5 && bounds.h > 0.5 && remaining_weight > 0.0 {
        let candidate = items[idx];
        if row.is_empty() {
            row.push(candidate);
            idx += 1;
            continue;
        }

        let total_area = (bounds.w as f64) * (bounds.h as f64);
        let short_side = bounds.w.min(bounds.h) as f64;

        let current_worst = worst_ratio(&row, remaining_weight, total_area, short_side);
        row.push(candidate);
        let next_worst = worst_ratio(&row, remaining_weight, total_area, short_side);

        if next_worst <= current_worst {
            idx += 1;
        } else {
            row.pop();
            let consumed = commit_row(&row, remaining_weight, &mut bounds, out);
            remaining_weight -= consumed;
            row.clear();
        }
    }

    if !row.is_empty() && remaining_weight > 0.0 {
        commit_row(&row, remaining_weight, &mut bounds, out);
    }
}

fn worst_ratio(row: &[(NodeId, f64)], rem_weight: f64, total_area: f64, side: f64) -> f64 {
    if side <= 0.0 || rem_weight <= 0.0 {
        return f64::MAX;
    }
    let row_weight: f64 = row.iter().map(|(_, w)| *w).sum();
    let row_area = (row_weight / rem_weight) * total_area;
    if row_area <= 0.0 {
        return f64::MAX;
    }

    let side_sq = side * side;
    let mut worst = 0.0f64;
    for &(_, w) in row {
        let item_area = (w / row_weight) * row_area;
        if item_area > 0.0 {
            let r = (side_sq * item_area / (row_area * row_area))
                .max(row_area * row_area / (side_sq * item_area));
            worst = worst.max(r);
        }
    }
    worst
}

fn commit_row(
    row: &[(NodeId, f64)],
    rem_weight: f64,
    bounds: &mut LayoutRect,
    out: &mut Vec<(NodeId, LayoutRect)>,
) -> f64 {
    let row_weight: f64 = row.iter().map(|(_, w)| *w).sum();
    let fraction = (row_weight / rem_weight).clamp(0.0, 1.0) as f32;

    if bounds.w >= bounds.h {
        let row_w = bounds.w * fraction;
        let mut cur_y = bounds.y;
        for &(id, w) in row {
            let item_h = bounds.h * (w / row_weight) as f32;
            out.push((
                id,
                LayoutRect {
                    x: bounds.x,
                    y: cur_y,
                    w: row_w,
                    h: item_h,
                },
            ));
            cur_y += item_h;
        }
        bounds.x += row_w;
        bounds.w = (bounds.w - row_w).max(0.0);
    } else {
        let row_h = bounds.h * fraction;
        let mut cur_x = bounds.x;
        for &(id, w) in row {
            let item_w = bounds.w * (w / row_weight) as f32;
            out.push((
                id,
                LayoutRect {
                    x: cur_x,
                    y: bounds.y,
                    w: item_w,
                    h: row_h,
                },
            ));
            cur_x += item_w;
        }
        bounds.y += row_h;
        bounds.h = (bounds.h - row_h).max(0.0);
    }
    row_weight
}