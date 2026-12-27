//! Nested pixel-space Bruls squarified treemap with van Wijk parabolic cushion
//! rasterization and 64x64 CSR hit-test grid (`CushionTreemap.h/.cpp`).

use crate::ui_theme::{ColorF, RectF};

use super::tree::{K_STORAGE_CATEGORY_COUNT, K_STORAGE_CATEGORY_OTHER, StorageTree};

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct CushionSurface {
    pub ax: f64,
    pub bx: f64,
    pub ay: f64,
    pub by: f64,
}

impl CushionSurface {
    pub fn add_ridge(&mut self, x1: f64, y1: f64, x2: f64, y2: f64, h: f64) {
        let w = x2 - x1;
        if w > 1e-6 {
            let fx = (4.0 * h) / w;
            self.ax -= fx;
            self.bx += fx * (x1 + x2);
        }
        let hh = y2 - y1;
        if hh > 1e-6 {
            let fy = (4.0 * h) / hh;
            self.ay -= fy;
            self.by += fy * (y1 + y2);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TreemapLayoutOptions {
    pub width: f32,
    pub height: f32,
    pub root_node_idx: u32,
    pub use_allocated_bytes: bool,
    pub dark_theme: bool,
    pub colorblind_safe: bool,
    pub color_by_extension: bool,
    pub show_folder_headers: bool,
    pub folder_header_height: f32,
    pub max_depth: u32,
    pub min_tile_dim_px: f32,
    pub min_tile_area_px: f32,
    pub cushion_height: f32,
    pub cushion_scale: f32,
    pub ambient_light: f32,
    pub diffuse_light: f32,
    pub highlight_ext_id: u16,
    pub highlight_category: i8,
    pub selected_node_idx: u32,
}

impl Default for TreemapLayoutOptions {
    fn default() -> Self {
        Self {
            width: 0.0,
            height: 0.0,
            root_node_idx: 0,
            use_allocated_bytes: false,
            dark_theme: true,
            colorblind_safe: false,
            color_by_extension: false,
            show_folder_headers: false,
            folder_header_height: 18.0,
            max_depth: 16,
            min_tile_dim_px: 2.0,
            min_tile_area_px: 6.0,
            cushion_height: 0.50,
            cushion_scale: 0.78,
            ambient_light: 0.24,
            diffuse_light: 0.76,
            highlight_ext_id: 0,
            highlight_category: -1,
            selected_node_idx: u32::MAX,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct TreemapLeafTile {
    pub node_idx: u32,
    pub parent_node_idx: u32,
    pub rect: RectF,
    pub parent_rect: RectF,
    pub cushion: CushionSurface,
    pub bytes: u64,
    pub ext_id: u16,
    pub category_index: u8,
    pub depth: u8,
    pub aggregated_count: u32,
    pub is_dir: bool,
    pub is_aggregated: bool,
    pub is_cloud_placeholder: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct TreemapFolderRegion {
    pub node_idx: u32,
    pub rect: RectF,
    pub header_rect: RectF,
    pub bytes: u64,
    pub depth: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct TreemapHitResult {
    pub hit: bool,
    pub tile_index: u32,
    pub node_idx: u32,
    pub parent_node_idx: u32,
    pub tile_rect: RectF,
    pub parent_rect: RectF,
    pub is_aggregated: bool,
    pub aggregated_count: u32,
}

#[derive(Debug, Clone, Copy)]
struct ChildWeight {
    node_idx: u32,
    bytes: u64,
    weight: f64,
}

fn fnv1a_hash(text: &str) -> u32 {
    let mut h = 2_166_136_261u32;
    for unit in text.encode_utf16() {
        h ^= u32::from(unit);
        h = h.wrapping_mul(16_777_619);
    }
    h
}

fn rgb_to_hsl(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let max_c = r.max(g).max(b);
    let min_c = r.min(g).min(b);
    let delta = max_c - min_c;
    let l = 0.5 * (max_c + min_c);
    if delta < 1e-5 {
        return (0.0, 0.0, l);
    }
    let s = if l > 0.5 {
        delta / (2.0 - max_c - min_c)
    } else {
        delta / (max_c + min_c)
    };
    let h = if (max_c - r).abs() < f32::EPSILON {
        (g - b) / delta + if g < b { 6.0 } else { 0.0 }
    } else if (max_c - g).abs() < f32::EPSILON {
        (b - r) / delta + 2.0
    } else {
        (r - g) / delta + 4.0
    };
    (h * 60.0, s, l)
}

fn hue_to_rgb_channel(p: f32, q: f32, mut t: f32) -> f32 {
    if t < 0.0 {
        t += 1.0;
    }
    if t > 1.0 {
        t -= 1.0;
    }
    if t < 1.0 / 6.0 {
        return p + (q - p) * 6.0 * t;
    }
    if t < 0.5 {
        return q;
    }
    if t < 2.0 / 3.0 {
        return p + (q - p) * (2.0 / 3.0 - t) * 6.0;
    }
    p
}

fn hsl_to_rgb(h_deg: f32, s: f32, l: f32) -> ColorF {
    let mut h = h_deg % 360.0;
    if h < 0.0 {
        h += 360.0;
    }
    let h_norm = h / 360.0;
    let sat = s.clamp(0.0, 1.0);
    let lig = l.clamp(0.0, 1.0);
    if sat < 1e-5 {
        return ColorF::new(lig, lig, lig, 1.0);
    }
    let q = if lig < 0.5 {
        lig * (1.0 + sat)
    } else {
        lig + sat - lig * sat
    };
    let p = 2.0 * lig - q;
    ColorF::new(
        hue_to_rgb_channel(p, q, h_norm + 1.0 / 3.0),
        hue_to_rgb_channel(p, q, h_norm),
        hue_to_rgb_channel(p, q, h_norm - 1.0 / 3.0),
        1.0,
    )
}

fn worst_aspect_ratio(sum_area: f64, max_area: f64, min_area: f64, side_len: f64) -> f64 {
    if sum_area <= 0.0 || min_area <= 0.0 || side_len <= 0.0 {
        return f64::MAX;
    }
    let s2 = side_len * side_len;
    let sum2 = sum_area * sum_area;
    let r1 = (s2 * max_area) / sum2;
    let r2 = sum2 / (s2 * min_area);
    r1.max(r2)
}

const fn make_rect_f(x1: f64, y1: f64, x2: f64, y2: f64) -> RectF {
    RectF::new(x1 as f32, y1 as f32, x2 as f32, y2 as f32)
}

#[derive(Debug, Clone, Default)]
pub struct CushionTreemap {
    width: f32,
    height: f32,
    root_node_idx: u32,
    total_bytes: u64,
    leaf_tiles: Vec<TreemapLeafTile>,
    folder_regions: Vec<TreemapFolderRegion>,
    grid_offsets: Vec<u32>,
    grid_tile_indices: Vec<u32>,
}

impl CushionTreemap {
    const GRID_COLS: u32 = 64;
    const GRID_ROWS: u32 = 64;

    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn leaf_tiles(&self) -> &[TreemapLeafTile] {
        &self.leaf_tiles
    }

    #[must_use]
    pub fn folder_regions(&self) -> &[TreemapFolderRegion] {
        &self.folder_regions
    }

    #[must_use]
    pub const fn width(&self) -> f32 {
        self.width
    }

    #[must_use]
    pub const fn height(&self) -> f32 {
        self.height
    }

    #[must_use]
    pub const fn root_node_idx(&self) -> u32 {
        self.root_node_idx
    }

    #[must_use]
    pub const fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    #[must_use]
    pub fn pack_bgra_premultiplied(r: f32, g: f32, b: f32, a: f32) -> u32 {
        let alpha = a.clamp(0.0, 1.0);
        let ab = (alpha * 255.0 + 0.5).clamp(0.0, 255.0) as u32;
        let rb = (r * alpha * 255.0 + 0.5).clamp(0.0, 255.0) as u32;
        let gb = (g * alpha * 255.0 + 0.5).clamp(0.0, 255.0) as u32;
        let bb = (b * alpha * 255.0 + 0.5).clamp(0.0, 255.0) as u32;
        (ab << 24) | (rb << 16) | (gb << 8) | bb
    }

    #[must_use]
    pub const fn category_color(
        category_index: u8,
        dark_theme: bool,
        colorblind_safe: bool,
    ) -> ColorF {
        let idx = if (category_index as usize) < K_STORAGE_CATEGORY_COUNT {
            category_index as usize
        } else {
            K_STORAGE_CATEGORY_OTHER as usize
        };
        if colorblind_safe {
            const OKABE_ITO_DARK: [u32; K_STORAGE_CATEGORY_COUNT] = [
                0x788492, 0xD55E00, 0x009E73, 0xE69F00, 0x0072B2, 0xCC79A7, 0xD9CC3B, 0x56B4E9,
                0x3D5A80, 0xA65628,
            ];
            const OKABE_ITO_LIGHT: [u32; K_STORAGE_CATEGORY_COUNT] = [
                0x8795A3, 0xD55E00, 0x009E73, 0xE69F00, 0x0072B2, 0xCC79A7, 0xE6D839, 0x56B4E9,
                0x456990, 0xB05E2E,
            ];
            return ColorF::from_rgb(if dark_theme {
                OKABE_ITO_DARK[idx]
            } else {
                OKABE_ITO_LIGHT[idx]
            });
        }
        const FLUENT_DARK: [u32; K_STORAGE_CATEGORY_COUNT] = [
            0x6E7B8B, 0xD96B78, 0x3BB5A5, 0xD99B43, 0x4F8FE8, 0x8B76E6, 0xD97E4A, 0x52AD77,
            0x439EC4, 0xC26DB8,
        ];
        const FLUENT_LIGHT: [u32; K_STORAGE_CATEGORY_COUNT] = [
            0x8B98A8, 0xDE6876, 0x2FA898, 0xDF9B35, 0x4482E0, 0x7E68DE, 0xDE7D45, 0x48A66E,
            0x3A95BD, 0xBD65B3,
        ];
        ColorF::from_rgb(if dark_theme {
            FLUENT_DARK[idx]
        } else {
            FLUENT_LIGHT[idx]
        })
    }

    #[must_use]
    pub fn extension_color(
        ext_lower: &str,
        category_index: u8,
        dark_theme: bool,
        colorblind_safe: bool,
        color_by_extension: bool,
    ) -> ColorF {
        if colorblind_safe {
            return Self::category_color(category_index, dark_theme, true);
        }
        if color_by_extension && !ext_lower.is_empty() {
            let hash = fnv1a_hash(ext_lower);
            let hue = ((hash & 0xFFFF) as f32 * 137.507_77) % 360.0;
            let sat = if dark_theme {
                0.50 + ((hash >> 16) & 0xF) as f32 * 0.008
            } else {
                0.54 + ((hash >> 16) & 0xF) as f32 * 0.008
            };
            let lig = if dark_theme {
                0.50 + ((hash >> 20) & 0xF) as f32 * 0.006
            } else {
                0.53 + ((hash >> 20) & 0xF) as f32 * 0.006
            };
            return hsl_to_rgb(hue, sat, lig);
        }
        let base = Self::category_color(category_index, dark_theme, false);
        if ext_lower.is_empty() {
            return base;
        }
        let hash = fnv1a_hash(ext_lower);
        let (h, s, l) = rgb_to_hsl(base.r, base.g, base.b);
        let hue_shift = (((hash & 0x1F) as f32 / 31.0) - 0.5) * 16.0;
        let lig_shift = ((((hash >> 8) & 0x1F) as f32 / 31.0) - 0.5) * 0.08;
        hsl_to_rgb(h + hue_shift, s, (l + lig_shift).clamp(0.28, 0.78))
    }

    pub fn build_layout(&mut self, tree: &StorageTree, options: &TreemapLayoutOptions) {
        self.leaf_tiles.clear();
        self.folder_regions.clear();
        self.grid_offsets.clear();
        self.grid_tile_indices.clear();

        self.width = if options.width.is_finite() {
            options.width.max(0.0)
        } else {
            0.0
        };
        self.height = if options.height.is_finite() {
            options.height.max(0.0)
        } else {
            0.0
        };
        self.root_node_idx = options.root_node_idx;
        self.total_bytes = 0;

        if self.width < 1.0
            || self.height < 1.0
            || tree.is_empty()
            || (self.root_node_idx as usize) >= tree.nodes.len()
        {
            return;
        }

        let root = tree.nodes[self.root_node_idx as usize];
        self.total_bytes = tree.metric_bytes(self.root_node_idx, options.use_allocated_bytes);
        if self.total_bytes == 0 {
            return;
        }

        let full_rect = RectF::new(0.0, 0.0, self.width, self.height);
        let mut base_cushion = CushionSurface::default();

        if !root.is_dir() || root.child_count == 0 {
            base_cushion.add_ridge(
                0.0,
                0.0,
                f64::from(self.width),
                f64::from(self.height),
                f64::from(options.cushion_height),
            );
            self.leaf_tiles.push(TreemapLeafTile {
                node_idx: self.root_node_idx,
                parent_node_idx: root.parent_idx,
                rect: full_rect,
                parent_rect: full_rect,
                cushion: base_cushion,
                bytes: self.total_bytes,
                ext_id: root.ext_id,
                category_index: root.category_index,
                depth: 0,
                aggregated_count: 0,
                is_dir: root.is_dir(),
                is_aggregated: false,
                is_cloud_placeholder: root.is_cloud_placeholder(),
            });
        } else {
            self.leaf_tiles.reserve(4096);
            self.folder_regions.reserve(512);
            self.layout_directory(
                tree,
                self.root_node_idx,
                0.0,
                0.0,
                f64::from(self.width),
                f64::from(self.height),
                base_cushion,
                f64::from(options.cushion_height),
                0,
                options,
                full_rect,
            );
        }

        self.build_spatial_grid();
    }

    #[allow(clippy::too_many_arguments)]
    fn layout_directory(
        &mut self,
        tree: &StorageTree,
        dir_node_idx: u32,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        parent_cushion: CushionSurface,
        cushion_height: f64,
        depth: u32,
        options: &TreemapLayoutOptions,
        enclosing_parent_rect: RectF,
    ) {
        if w <= 0.0 || h <= 0.0 || (dir_node_idx as usize) >= tree.nodes.len() {
            return;
        }
        let dir = tree.nodes[dir_node_idx as usize];
        let dir_rect = make_rect_f(x, y, x + w, y + h);

        let mut dir_cushion = parent_cushion;
        if depth > 0 {
            dir_cushion.add_ridge(x, y, x + w, y + h, cushion_height);
        }

        let mut cx = x;
        let mut cy = y;
        let mut cw = w;
        let mut ch = h;

        let mut header_rect = RectF::default();
        let header_h = f64::from(options.folder_header_height.max(12.0));
        let use_header = options.show_folder_headers
            && depth > 0
            && depth <= 3
            && w >= 64.0
            && h >= header_h + 24.0;
        if use_header {
            header_rect = make_rect_f(x, y, x + w, y + header_h);
            cx = x + 1.0;
            cy = y + header_h;
            cw = (w - 2.0).max(0.0);
            ch = (h - header_h - 1.0).max(0.0);
        }

        if depth > 0 && (use_header || (w >= 24.0 && h >= 18.0)) {
            self.folder_regions.push(TreemapFolderRegion {
                node_idx: dir_node_idx,
                rect: dir_rect,
                header_rect,
                bytes: tree.metric_bytes(dir_node_idx, options.use_allocated_bytes),
                depth: depth.min(255) as u8,
            });
        }

        let start = dir.first_child_idx as usize;
        let count = dir.child_count as usize;
        if count == 0 || start >= tree.nodes.len() || count > tree.nodes.len() - start {
            self.leaf_tiles.push(TreemapLeafTile {
                node_idx: dir_node_idx,
                parent_node_idx: dir.parent_idx,
                rect: dir_rect,
                parent_rect: enclosing_parent_rect,
                cushion: dir_cushion,
                bytes: tree.metric_bytes(dir_node_idx, options.use_allocated_bytes),
                ext_id: 0,
                category_index: K_STORAGE_CATEGORY_OTHER,
                depth: depth.min(255) as u8,
                aggregated_count: 0,
                is_dir: true,
                is_aggregated: false,
                is_cloud_placeholder: false,
            });
            return;
        }

        let mut items = Vec::with_capacity(count);
        let mut total_weight = 0.0f64;
        let mut already_sorted = true;
        let mut prev_weight = f64::MAX;

        for c in start..start + count {
            let b = tree.metric_bytes(c as u32, options.use_allocated_bytes);
            if b == 0 {
                continue;
            }
            let wt = b as f64;
            if wt > prev_weight {
                already_sorted = false;
            }
            prev_weight = wt;
            total_weight += wt;
            items.push(ChildWeight {
                node_idx: c as u32,
                bytes: b,
                weight: wt,
            });
        }

        if items.is_empty() || total_weight <= 0.0 || cw <= 0.0 || ch <= 0.0 {
            let own_bytes = tree.metric_bytes(dir_node_idx, options.use_allocated_bytes);
            if own_bytes > 0 && w > 0.0 && h > 0.0 {
                self.leaf_tiles.push(TreemapLeafTile {
                    node_idx: dir_node_idx,
                    parent_node_idx: dir.parent_idx,
                    rect: dir_rect,
                    parent_rect: enclosing_parent_rect,
                    cushion: dir_cushion,
                    bytes: own_bytes,
                    ext_id: 0,
                    category_index: K_STORAGE_CATEGORY_OTHER,
                    depth: depth.min(255) as u8,
                    aggregated_count: 0,
                    is_dir: true,
                    is_aggregated: false,
                    is_cloud_placeholder: false,
                });
            }
            return;
        }

        if !already_sorted {
            items.sort_by(|a, b| {
                b.bytes
                    .cmp(&a.bytes)
                    .then_with(|| a.node_idx.cmp(&b.node_idx))
            });
        }

        let min_dim = f64::from(options.min_tile_dim_px.max(1.0));
        let min_area = f64::from(options.min_tile_area_px.max(1.0));
        let next_cushion_height = if depth == 0 {
            cushion_height
        } else {
            cushion_height * f64::from(options.cushion_scale)
        };

        let mut idx = 0usize;
        let n = items.len();
        let mut remaining_weight = total_weight;

        while idx < n && cw > 0.0 && ch > 0.0 && remaining_weight > 0.0 {
            let rem_area = cw * ch;
            let area_per_byte = rem_area / remaining_weight;
            let largest_remaining_area = items[idx].weight * area_per_byte;
            if cw < min_dim
                || ch < min_dim
                || rem_area < min_area
                || (largest_remaining_area < 1.5 && (n - idx) > 1)
            {
                let tail_bytes: u64 = items[idx..n]
                    .iter()
                    .map(|it| it.bytes)
                    .fold(0u64, u64::saturating_add);
                let mut tail_cushion = dir_cushion;
                tail_cushion.add_ridge(cx, cy, cx + cw, cy + ch, next_cushion_height);
                self.leaf_tiles.push(TreemapLeafTile {
                    node_idx: dir_node_idx,
                    parent_node_idx: dir_node_idx,
                    rect: make_rect_f(cx, cy, cx + cw, cy + ch),
                    parent_rect: dir_rect,
                    cushion: tail_cushion,
                    bytes: tail_bytes,
                    ext_id: 0,
                    category_index: K_STORAGE_CATEGORY_OTHER,
                    depth: (depth + 1).min(255) as u8,
                    aggregated_count: (n - idx) as u32,
                    is_dir: true,
                    is_aggregated: true,
                    is_cloud_placeholder: false,
                });
                break;
            }

            let short_side = cw.min(ch);
            let mut row_weight = items[idx].weight;
            let mut row_area = items[idx].weight * area_per_byte;
            let max_item_area = row_area;
            let mut current_worst =
                worst_aspect_ratio(row_area, max_item_area, row_area, short_side);

            let mut row_end = idx + 1;
            while row_end < n {
                let next_item_area = items[row_end].weight * area_per_byte;
                if next_item_area < 0.75 {
                    break;
                }
                let next_row_area = row_area + next_item_area;
                let next_worst =
                    worst_aspect_ratio(next_row_area, max_item_area, next_item_area, short_side);
                if next_worst <= current_worst {
                    row_weight += items[row_end].weight;
                    row_area = next_row_area;
                    current_worst = next_worst;
                    row_end += 1;
                } else {
                    break;
                }
            }

            let horizontal_split = cw >= ch;
            if horizontal_split {
                let strip_w = if row_end == n {
                    cw
                } else {
                    cw.min(row_area / ch)
                };
                let mut cursor_y = cy;
                let end_y = cy + ch;

                for (k, &item) in items.iter().enumerate().take(row_end).skip(idx) {
                    let item_h = if k + 1 == row_end {
                        end_y - cursor_y
                    } else if row_weight > 0.0 {
                        (item.weight / row_weight) * ch
                    } else {
                        0.0
                    };
                    let ix1 = cx;
                    let iy1 = cursor_y;
                    let ix2 = cx + strip_w;
                    let iy2 = if k + 1 == row_end {
                        end_y
                    } else {
                        cursor_y + item_h
                    };
                    cursor_y = iy2;

                    let iw = ix2 - ix1;
                    let ih = iy2 - iy1;
                    if iw <= 0.0 || ih <= 0.0 {
                        continue;
                    }
                    self.emit_or_recurse(
                        tree,
                        dir_node_idx,
                        item,
                        ix1,
                        iy1,
                        ix2,
                        iy2,
                        dir_cushion,
                        next_cushion_height,
                        depth,
                        options,
                        dir_rect,
                        min_dim,
                        min_area,
                    );
                }
                cx += strip_w;
                cw = (cw - strip_w).max(0.0);
            } else {
                let strip_h = if row_end == n {
                    ch
                } else {
                    ch.min(row_area / cw)
                };
                let mut cursor_x = cx;
                let end_x = cx + cw;

                for (k, &item) in items.iter().enumerate().take(row_end).skip(idx) {
                    let item_w = if k + 1 == row_end {
                        end_x - cursor_x
                    } else if row_weight > 0.0 {
                        (item.weight / row_weight) * cw
                    } else {
                        0.0
                    };
                    let ix1 = cursor_x;
                    let iy1 = cy;
                    let ix2 = if k + 1 == row_end {
                        end_x
                    } else {
                        cursor_x + item_w
                    };
                    let iy2 = cy + strip_h;
                    cursor_x = ix2;

                    let iw = ix2 - ix1;
                    let ih = iy2 - iy1;
                    if iw <= 0.0 || ih <= 0.0 {
                        continue;
                    }
                    self.emit_or_recurse(
                        tree,
                        dir_node_idx,
                        item,
                        ix1,
                        iy1,
                        ix2,
                        iy2,
                        dir_cushion,
                        next_cushion_height,
                        depth,
                        options,
                        dir_rect,
                        min_dim,
                        min_area,
                    );
                }
                cy += strip_h;
                ch = (ch - strip_h).max(0.0);
            }

            remaining_weight = (remaining_weight - row_weight).max(0.0);
            idx = row_end;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_or_recurse(
        &mut self,
        tree: &StorageTree,
        dir_node_idx: u32,
        item: ChildWeight,
        ix1: f64,
        iy1: f64,
        ix2: f64,
        iy2: f64,
        dir_cushion: CushionSurface,
        next_cushion_height: f64,
        depth: u32,
        options: &TreemapLayoutOptions,
        dir_rect: RectF,
        min_dim: f64,
        min_area: f64,
    ) {
        let iw = ix2 - ix1;
        let ih = iy2 - iy1;
        let child_idx = item.node_idx;
        let child_node = tree.nodes[child_idx as usize];
        let can_recurse = child_node.is_dir()
            && child_node.child_count > 0
            && (depth + 1 < options.max_depth)
            && iw >= min_dim
            && ih >= min_dim
            && (iw * ih) >= min_area;
        if can_recurse {
            self.layout_directory(
                tree,
                child_idx,
                ix1,
                iy1,
                iw,
                ih,
                dir_cushion,
                next_cushion_height,
                depth + 1,
                options,
                dir_rect,
            );
        } else {
            let mut tile_cushion = dir_cushion;
            tile_cushion.add_ridge(ix1, iy1, ix2, iy2, next_cushion_height);
            self.leaf_tiles.push(TreemapLeafTile {
                node_idx: child_idx,
                parent_node_idx: dir_node_idx,
                rect: make_rect_f(ix1, iy1, ix2, iy2),
                parent_rect: dir_rect,
                cushion: tile_cushion,
                bytes: item.bytes,
                ext_id: child_node.ext_id,
                category_index: child_node.category_index,
                depth: (depth + 1).min(255) as u8,
                aggregated_count: 0,
                is_dir: child_node.is_dir(),
                is_aggregated: false,
                is_cloud_placeholder: child_node.is_cloud_placeholder(),
            });
        }
    }

    fn build_spatial_grid(&mut self) {
        let cell_count = (Self::GRID_COLS * Self::GRID_ROWS) as usize;
        self.grid_offsets.clear();
        self.grid_offsets.resize(cell_count + 1, 0);
        self.grid_tile_indices.clear();

        if self.leaf_tiles.is_empty() || self.width <= 0.0 || self.height <= 0.0 {
            return;
        }

        let inv_cell_w = Self::GRID_COLS as f32 / self.width;
        let inv_cell_h = Self::GRID_ROWS as f32 / self.height;

        let cell_range = |r: &RectF| -> (u32, u32, u32, u32) {
            let gx0 = (r.left * inv_cell_w).floor() as i32;
            let gy0 = (r.top * inv_cell_h).floor() as i32;
            let gx1 = (r.left.max(r.right - 0.001) * inv_cell_w).floor() as i32;
            let gy1 = (r.top.max(r.bottom - 0.001) * inv_cell_h).floor() as i32;
            let x0 = gx0.clamp(0, Self::GRID_COLS as i32 - 1) as u32;
            let y0 = gy0.clamp(0, Self::GRID_ROWS as i32 - 1) as u32;
            let x1 = gx1.clamp(0, Self::GRID_COLS as i32 - 1) as u32;
            let y1 = gy1.clamp(0, Self::GRID_ROWS as i32 - 1) as u32;
            (x0, y0, x1, y1)
        };

        for tile in &self.leaf_tiles {
            let (x0, y0, x1, y1) = cell_range(&tile.rect);
            for gy in y0..=y1 {
                let row_base = gy * Self::GRID_COLS;
                for gx in x0..=x1 {
                    self.grid_offsets[(row_base + gx) as usize + 1] += 1;
                }
            }
        }

        for i in 0..cell_count {
            self.grid_offsets[i + 1] += self.grid_offsets[i];
        }

        self.grid_tile_indices
            .resize(self.grid_offsets[cell_count] as usize, 0);
        let mut write_cursor = self.grid_offsets[..cell_count].to_vec();

        for (ti, tile) in self.leaf_tiles.iter().enumerate() {
            let (x0, y0, x1, y1) = cell_range(&tile.rect);
            for gy in y0..=y1 {
                let row_base = gy * Self::GRID_COLS;
                for gx in x0..=x1 {
                    let cell = (row_base + gx) as usize;
                    let slot = write_cursor[cell] as usize;
                    self.grid_tile_indices[slot] = ti as u32;
                    write_cursor[cell] += 1;
                }
            }
        }
    }

    pub fn render_to_bgra_buffer(
        &self,
        tree: &StorageTree,
        options: &TreemapLayoutOptions,
    ) -> (Vec<u32>, u32, u32) {
        let w_int = self.width.round() as i32;
        let h_int = self.height.round() as i32;
        if w_int <= 0 || h_int <= 0 || w_int > 16384 || h_int > 16384 {
            return (Vec::new(), 0, 0);
        }

        let out_width = w_int as u32;
        let out_height = h_int as u32;
        let pixel_count = (out_width as usize) * (out_height as usize);

        let canvas_bg = if options.dark_theme {
            Self::pack_bgra_premultiplied(
                0x12 as f32 / 255.0,
                0x15 as f32 / 255.0,
                0x1A as f32 / 255.0,
                1.0,
            )
        } else {
            Self::pack_bgra_premultiplied(
                0xF6 as f32 / 255.0,
                0xF8 as f32 / 255.0,
                0xFB as f32 / 255.0,
                1.0,
            )
        };
        let mut out_bgra = vec![canvas_bg; pixel_count];

        if options.show_folder_headers && !self.folder_regions.is_empty() {
            let header_fill = if options.dark_theme {
                Self::pack_bgra_premultiplied(
                    0x1F as f32 / 255.0,
                    0x25 as f32 / 255.0,
                    0x30 as f32 / 255.0,
                    1.0,
                )
            } else {
                Self::pack_bgra_premultiplied(
                    0xE8 as f32 / 255.0,
                    0xED as f32 / 255.0,
                    0xF5 as f32 / 255.0,
                    1.0,
                )
            };
            let header_border = if options.dark_theme {
                Self::pack_bgra_premultiplied(
                    0x2F as f32 / 255.0,
                    0x38 as f32 / 255.0,
                    0x48 as f32 / 255.0,
                    1.0,
                )
            } else {
                Self::pack_bgra_premultiplied(
                    0xCB as f32 / 255.0,
                    0xD5 as f32 / 255.0,
                    0xE1 as f32 / 255.0,
                    1.0,
                )
            };
            for reg in &self.folder_regions {
                if reg.header_rect.right <= reg.header_rect.left
                    || reg.header_rect.bottom <= reg.header_rect.top
                {
                    continue;
                }
                let x0 = (reg.header_rect.left.floor() as i32).clamp(0, w_int);
                let y0 = (reg.header_rect.top.floor() as i32).clamp(0, h_int);
                let x1 = (reg.header_rect.right.ceil() as i32).clamp(0, w_int);
                let y1 = (reg.header_rect.bottom.ceil() as i32).clamp(0, h_int);
                for py in y0..y1 {
                    let row_start = (py as usize) * (out_width as usize);
                    let col = if py + 1 == y1 {
                        header_border
                    } else {
                        header_fill
                    };
                    for px in x0..x1 {
                        out_bgra[row_start + px as usize] = col;
                    }
                }
            }
        }

        const RAW_LX: f64 = -0.35;
        const RAW_LY: f64 = -0.45;
        const RAW_LZ: f64 = 0.82;
        let inv_light_len = 1.0 / (RAW_LX * RAW_LX + RAW_LY * RAW_LY + RAW_LZ * RAW_LZ).sqrt();
        let lx = RAW_LX * inv_light_len;
        let ly = RAW_LY * inv_light_len;
        let lz = RAW_LZ * inv_light_len;

        let ia = f64::from(options.ambient_light.clamp(0.05, 0.85));
        let is_diff = f64::from(options.diffuse_light.clamp(0.10, 1.00));

        let spotlight_ext = options.highlight_ext_id != 0;
        let spotlight_cat = !spotlight_ext
            && options.highlight_category >= 0
            && (options.highlight_category as usize) < K_STORAGE_CATEGORY_COUNT;
        let spotlight_active = spotlight_ext || spotlight_cat;

        let dim_bg_r = if options.dark_theme {
            0x12 as f32 / 255.0
        } else {
            0xE8 as f32 / 255.0
        };
        let dim_bg_g = if options.dark_theme {
            0x15 as f32 / 255.0
        } else {
            0xED as f32 / 255.0
        };
        let dim_bg_b = if options.dark_theme {
            0x1A as f32 / 255.0
        } else {
            0xF3 as f32 / 255.0
        };

        for tile in &self.leaf_tiles {
            let x0 = (tile.rect.left.floor() as i32).clamp(0, w_int);
            let y0 = (tile.rect.top.floor() as i32).clamp(0, h_int);
            let x1 = (tile.rect.right.ceil() as i32).clamp(0, w_int);
            let y1 = (tile.rect.bottom.ceil() as i32).clamp(0, h_int);
            if x1 <= x0 || y1 <= y0 {
                continue;
            }

            let ext_lower = if tile.is_dir {
                ""
            } else {
                tree.extension_of(tile.ext_id)
            };
            let mut base_color = if tile.is_aggregated {
                ColorF::from_rgb(if options.dark_theme {
                    0x4E5968
                } else {
                    0x9BA7B6
                })
            } else {
                Self::extension_color(
                    ext_lower,
                    tile.category_index,
                    options.dark_theme,
                    options.colorblind_safe,
                    options.color_by_extension,
                )
            };

            if spotlight_active {
                let matches = if spotlight_ext {
                    !tile.is_dir && !tile.is_aggregated && tile.ext_id == options.highlight_ext_id
                } else if spotlight_cat {
                    !tile.is_dir
                        && !tile.is_aggregated
                        && tile.category_index == options.highlight_category as u8
                } else {
                    false
                };
                if matches {
                    base_color.r = (base_color.r * 1.12).min(1.0);
                    base_color.g = (base_color.g * 1.12).min(1.0);
                    base_color.b = (base_color.b * 1.12).min(1.0);
                } else {
                    let luma = 0.299 * base_color.r + 0.587 * base_color.g + 0.114 * base_color.b;
                    let desat_r = base_color.r * 0.55 + luma * 0.45;
                    let desat_g = base_color.g * 0.55 + luma * 0.45;
                    let desat_b = base_color.b * 0.55 + luma * 0.45;
                    base_color.r = desat_r * 0.25 + dim_bg_r * 0.12;
                    base_color.g = desat_g * 0.25 + dim_bg_g * 0.12;
                    base_color.b = desat_b * 0.25 + dim_bg_b * 0.12;
                }
            }

            let br = f64::from(base_color.r) * 255.0;
            let bg = f64::from(base_color.g) * 255.0;
            let bb = f64::from(base_color.b) * 255.0;

            let CushionSurface { ax, bx, ay, by } = tile.cushion;
            let dnx = -2.0 * ax;
            let nx_start = -(2.0 * ax * (f64::from(x0) + 0.5) + bx);
            let draw_edge_hairline = (x1 - x0 >= 4) && (y1 - y0 >= 4);

            for py in y0..y1 {
                let ny = -(2.0 * ay * (f64::from(py) + 0.5) + by);
                let ny2_plus_1 = ny * ny + 1.0;
                let ny_ly_plus_lz = ny * ly + lz;
                let bottom_edge = draw_edge_hairline && (py + 1 == y1);
                let row_start = (py as usize) * (out_width as usize);
                let mut nx = nx_start;

                for px in x0..x1 {
                    let dot = nx * lx + ny_ly_plus_lz;
                    let mut intensity = ia;
                    if dot > 0.0 {
                        let inv_len = 1.0 / (nx * nx + ny2_plus_1).sqrt();
                        intensity += is_diff * (dot * inv_len);
                    }
                    if bottom_edge || (draw_edge_hairline && px + 1 == x1) {
                        intensity *= 0.88;
                    }
                    if intensity > 1.08 {
                        intensity = 1.08;
                    }
                    let r = (br * intensity + 0.5).clamp(0.0, 255.0) as u32;
                    let g = (bg * intensity + 0.5).clamp(0.0, 255.0) as u32;
                    let b = (bb * intensity + 0.5).clamp(0.0, 255.0) as u32;
                    out_bgra[row_start + px as usize] = 0xFF00_0000 | (r << 16) | (g << 8) | b;

                    nx += dnx;
                }
            }
        }

        (out_bgra, out_width, out_height)
    }

    #[must_use]
    pub fn hit_test(&self, x: f32, y: f32) -> TreemapHitResult {
        if self.leaf_tiles.is_empty()
            || self.grid_offsets.is_empty()
            || x < 0.0
            || y < 0.0
            || x >= self.width
            || y >= self.height
        {
            return TreemapHitResult::default();
        }
        let gx = ((x / self.width) * Self::GRID_COLS as f32).floor() as i32;
        let gy = ((y / self.height) * Self::GRID_ROWS as f32).floor() as i32;
        let gx = gx.clamp(0, Self::GRID_COLS as i32 - 1) as u32;
        let gy = gy.clamp(0, Self::GRID_ROWS as i32 - 1) as u32;

        let cell = (gy * Self::GRID_COLS + gx) as usize;
        let begin = self.grid_offsets[cell] as usize;
        let end = self.grid_offsets[cell + 1] as usize;

        for &ti in &self.grid_tile_indices[begin..end] {
            let tile = &self.leaf_tiles[ti as usize];
            if tile.rect.contains(x, y) {
                return TreemapHitResult {
                    hit: true,
                    tile_index: ti,
                    node_idx: tile.node_idx,
                    parent_node_idx: tile.parent_node_idx,
                    tile_rect: tile.rect,
                    parent_rect: tile.parent_rect,
                    is_aggregated: tile.is_aggregated,
                    aggregated_count: tile.aggregated_count,
                };
            }
        }
        TreemapHitResult::default()
    }

    #[must_use]
    pub fn try_get_node_rect(&self, node_idx: u32) -> Option<RectF> {
        if self.width <= 0.0 || self.height <= 0.0 {
            return None;
        }
        if node_idx == self.root_node_idx {
            return Some(RectF::new(0.0, 0.0, self.width, self.height));
        }
        for reg in &self.folder_regions {
            if reg.node_idx == node_idx {
                return Some(reg.rect);
            }
        }
        for tile in &self.leaf_tiles {
            if !tile.is_aggregated && tile.node_idx == node_idx {
                return Some(tile.rect);
            }
        }
        None
    }
}
