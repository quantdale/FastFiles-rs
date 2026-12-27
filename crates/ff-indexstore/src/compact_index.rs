//! UFFS-inspired compact flat search index with CSR trigram, extension, and children arrays.
//!
//! Designed for sub-5ms interactive search across 1M+ entries with zero mutex contention
//! (readers hold an immutable `Arc<CompactSearchIndex>`) and ~50ms binary cold-start loading
//! via [`crate::compact_cache`].

use std::collections::HashMap;

use crate::fold_classification::name_requires_candidate_side_set;
use crate::identity::{EntryKey, FileId, VolumeKey, VolumeRowId};
use crate::projection::Projection;
use crate::store::Store;

/// Bit flags packed into [`CompactRecord::flags`].
pub const K_COMPACT_FLAG_IS_DIR: u16 = 1 << 0;
pub const K_COMPACT_FLAG_ALLOC_KNOWN: u16 = 1 << 1;
pub const K_COMPACT_FLAG_NAME_ASCII: u16 = 1 << 2;
pub const K_COMPACT_FLAG_IS_VOLUME_ROOT: u16 = 1 << 3;
pub const K_COMPACT_FLAG_EXCEPTIONAL_FOLD: u16 = 1 << 4;

const K_FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
const K_MAX_PATH_DEPTH: usize = 512;

/// Metadata for one indexed volume inside [`CompactSearchIndex`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactVolumeInfo {
    pub row_id: VolumeRowId,
    pub key: VolumeKey,
    /// Drive prefix without trailing backslash (e.g. `"C:"`, `"D:"`).
    pub prefix: String,
    /// Index of this volume's root directory record inside `records` (`u32::MAX` if absent).
    pub root_idx: u32,
    pub available: bool,
}

/// Compact flat search row (`72` bytes) storing direct array indices (`parent_idx`),
/// offsets into contiguous UTF-8 name arenas, interned extension ID, and 64-bit char bitmask.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CompactRecord {
    pub volume_idx: u16,
    pub ext_id: u16,
    pub name_len: u16,
    pub flags: u16,
    pub name_offset: u32,
    pub parent_idx: u32,
    pub frn_low: u64,
    pub frn_high: u64,
    pub size_bytes: u64,
    pub allocated_size_bytes: u64,
    pub modified_time: u64,
    pub created_time: u64,
    pub char_mask: u64,
}

impl CompactRecord {
    #[inline]
    pub const fn is_dir(&self) -> bool {
        (self.flags & K_COMPACT_FLAG_IS_DIR) != 0
    }

    #[inline]
    pub const fn allocated_known(&self) -> bool {
        (self.flags & K_COMPACT_FLAG_ALLOC_KNOWN) != 0
    }

    #[inline]
    pub const fn name_is_ascii(&self) -> bool {
        (self.flags & K_COMPACT_FLAG_NAME_ASCII) != 0
    }

    #[inline]
    pub const fn is_volume_root(&self) -> bool {
        (self.flags & K_COMPACT_FLAG_IS_VOLUME_ROOT) != 0
    }

    #[inline]
    pub const fn is_exceptional_fold(&self) -> bool {
        (self.flags & K_COMPACT_FLAG_EXCEPTIONAL_FOLD) != 0
    }
}

/// Outcome of querying [`CsrTrigramIndex`] for literal search terms.
#[derive(Debug, PartialEq, Eq)]
pub enum TrigramLookup {
    /// No selective trigram could be used (e.g. all terms < 3 chars, or all trigrams pruned,
    /// or candidate count exceeded `max_candidates`). Caller should run parallel full/masked scan.
    FullScan,
    /// Authoritative sorted candidate record indices (may be empty if a required trigram is absent).
    Candidates(Vec<u32>),
}

/// Compressed Sparse Row (CSR) character-trigram inverted index (UFFS layout).
///
/// Keys are sorted `u64` packed ASCII-folded 3-byte ASCII trigrams (or 3 UTF-16 code units).
/// Zero per-posting heap allocations; cache-friendly contiguous arrays; bulk-serializable.
#[derive(Clone, Debug, Default)]
pub struct CsrTrigramIndex {
    pub keys: Vec<u64>,
    pub offsets: Vec<u32>,
    pub values: Vec<u32>,
    /// Sorted trigram keys pruned for exceeding the high-frequency cap (> 25% of records).
    /// Queries skip pruned trigrams instead of treating them as absent.
    pub pruned_keys: Vec<u64>,
    /// Sorted record indices whose names require the host fold-exceptional side-set.
    pub exceptional: Vec<u32>,
}

/// Stack-allocated small set for deduplicating trigrams inside one filename without heap allocs.
struct TinyTriSet {
    stack: [u64; 32],
    stack_len: usize,
    overflow: Vec<u64>,
}

impl TinyTriSet {
    #[inline]
    fn new() -> Self {
        Self {
            stack: [0; 32],
            stack_len: 0,
            overflow: Vec::new(),
        }
    }

    #[inline]
    fn clear(&mut self) {
        self.stack_len = 0;
        self.overflow.clear();
    }

    #[inline]
    fn insert(&mut self, key: u64) -> bool {
        for &existing in &self.stack[..self.stack_len] {
            if existing == key {
                return false;
            }
        }
        if self.stack_len < self.stack.len() {
            self.stack[self.stack_len] = key;
            self.stack_len += 1;
            return true;
        }
        if self.overflow.contains(&key) {
            return false;
        }
        self.overflow.push(key);
        true
    }
}

#[inline]
fn pack_trigram_u16(c0: u16, c1: u16, c2: u16) -> u64 {
    u64::from(c0) | (u64::from(c1) << 16) | (u64::from(c2) << 32)
}

#[inline]
fn extract_record_trigrams(
    rec: &CompactRecord,
    names_folded: &[u8],
    seen: &mut TinyTriSet,
    u16_scratch: &mut Vec<u16>,
    mut emit: impl FnMut(u64),
) {
    let start = rec.name_offset as usize;
    let end = start.saturating_add(rec.name_len as usize);
    let Some(bytes) = names_folded.get(start..end) else {
        return;
    };
    seen.clear();
    if rec.name_is_ascii() {
        if bytes.len() < 3 {
            return;
        }
        for w in bytes.windows(3) {
            let tri = pack_trigram_u16(u16::from(w[0]), u16::from(w[1]), u16::from(w[2]));
            if seen.insert(tri) {
                emit(tri);
            }
        }
    } else if let Ok(s) = std::str::from_utf8(bytes) {
        u16_scratch.clear();
        u16_scratch.extend(s.encode_utf16());
        if u16_scratch.len() < 3 {
            return;
        }
        for w in u16_scratch.windows(3) {
            let tri = pack_trigram_u16(w[0], w[1], w[2]);
            if seen.insert(tri) {
                emit(tri);
            }
        }
    }
}

impl CsrTrigramIndex {
    /// Builds a CSR trigram index via parallel Pass-1 counting + prefix sum + sequential
    /// in-order Pass-2 scatter (so every posting list is strictly sorted without per-list sorts).
    pub fn build(records: &[CompactRecord], names_folded: &[u8]) -> Self {
        if records.is_empty() {
            return Self {
                keys: Vec::new(),
                offsets: vec![0],
                values: Vec::new(),
                pruned_keys: Vec::new(),
                exceptional: Vec::new(),
            };
        }

        let threads = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(4)
            .clamp(1, 8);
        let chunk_size = records.len().div_ceil(threads).max(4096);

        // Pass 1: count unique trigrams per chunk + gather exceptional indices in parallel.
        let chunk_results: Vec<(HashMap<u64, u32>, Vec<u32>)> = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            let mut offset = 0usize;
            while offset < records.len() {
                let end = (offset + chunk_size).min(records.len());
                let slice = &records[offset..end];
                let base_idx = offset as u32;
                handles.push(scope.spawn(move || {
                    let mut counts: HashMap<u64, u32> = HashMap::with_capacity(4096);
                    let mut exc: Vec<u32> = Vec::new();
                    let mut seen = TinyTriSet::new();
                    let mut u16_scratch = Vec::with_capacity(64);
                    for (local_i, rec) in slice.iter().enumerate() {
                        let rec_idx = base_idx + local_i as u32;
                        if rec.is_exceptional_fold() {
                            exc.push(rec_idx);
                        }
                        if rec.is_volume_root() {
                            continue;
                        }
                        extract_record_trigrams(
                            rec,
                            names_folded,
                            &mut seen,
                            &mut u16_scratch,
                            |tri| {
                                *counts.entry(tri).or_insert(0) += 1;
                            },
                        );
                    }
                    (counts, exc)
                }));
                offset = end;
            }
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or_default())
                .collect()
        });

        let mut global_counts: HashMap<u64, u32> = HashMap::with_capacity(16_384);
        let mut exceptional: Vec<u32> = Vec::new();
        for (counts, exc) in chunk_results {
            exceptional.extend(exc);
            for (tri, cnt) in counts {
                *global_counts.entry(tri).or_insert(0) += cnt;
            }
        }

        // Prune high-frequency trigrams (> 25% of records, floor 4096).
        let freq_cap = (records.len() / 4).max(4096);
        let mut pruned_keys: Vec<u64> = Vec::new();
        let mut sorted_keys: Vec<(u64, u32)> = Vec::with_capacity(global_counts.len());
        for (tri, cnt) in global_counts {
            if (cnt as usize) > freq_cap {
                pruned_keys.push(tri);
            } else {
                sorted_keys.push((tri, cnt));
            }
        }
        pruned_keys.sort_unstable();
        sorted_keys.sort_unstable_by_key(|&(tri, _)| tri);

        let key_count = sorted_keys.len();
        let mut keys = Vec::with_capacity(key_count);
        let mut offsets = Vec::with_capacity(key_count + 1);
        let mut lut: HashMap<u64, u32> = HashMap::with_capacity(key_count);
        let mut running = 0u32;
        for (ki, &(tri, cnt)) in sorted_keys.iter().enumerate() {
            keys.push(tri);
            offsets.push(running);
            lut.insert(tri, ki as u32);
            running = running.saturating_add(cnt);
        }
        offsets.push(running);

        // Pass 2: scatter record indices in ascending order so every posting list is sorted.
        let mut write_pos = offsets[..key_count].to_vec();
        let mut values = vec![0u32; running as usize];
        let mut seen = TinyTriSet::new();
        let mut u16_scratch = Vec::with_capacity(64);
        for (rec_i, rec) in records.iter().enumerate() {
            if rec.is_volume_root() {
                continue;
            }
            let rec_idx = rec_i as u32;
            extract_record_trigrams(rec, names_folded, &mut seen, &mut u16_scratch, |tri| {
                if let Some(&ki) = lut.get(&tri) {
                    let wp = &mut write_pos[ki as usize];
                    let pos = *wp as usize;
                    if pos < values.len() {
                        values[pos] = rec_idx;
                        *wp += 1;
                    }
                }
            });
        }

        Self {
            keys,
            offsets,
            values,
            pruned_keys,
            exceptional,
        }
    }

    #[inline]
    pub fn get_posting(&self, packed: u64) -> Option<&[u32]> {
        let idx = self.keys.binary_search(&packed).ok()?;
        let start = *self.offsets.get(idx)? as usize;
        let end = *self.offsets.get(idx + 1)? as usize;
        self.values.get(start..end)
    }

    #[inline]
    pub fn is_pruned(&self, packed: u64) -> bool {
        self.pruned_keys.binary_search(&packed).is_ok()
    }

    /// Intersects posting lists for all ASCII literal terms (len >= 3).
    /// Returns [`TrigramLookup::Candidates`] (including empty if any non-pruned trigram is absent),
    /// or [`TrigramLookup::FullScan`] if no usable trigram exists or candidates exceed `max_candidates`.
    pub fn lookup_terms(
        &self,
        folded_ascii_terms: &[&[u16]],
        max_candidates: usize,
    ) -> TrigramLookup {
        let mut query_trigrams: Vec<u64> = Vec::new();
        for &term in folded_ascii_terms {
            if term.len() < 3 || !term.iter().all(|&c| c <= 0x7f) {
                continue;
            }
            for w in term.windows(3) {
                query_trigrams.push(pack_trigram_u16(w[0], w[1], w[2]));
            }
        }
        if query_trigrams.is_empty() {
            return TrigramLookup::FullScan;
        }
        query_trigrams.sort_unstable();
        query_trigrams.dedup();

        let mut postings: Vec<&[u32]> = Vec::with_capacity(query_trigrams.len());
        let mut any_missing = false;
        for tri in query_trigrams {
            if let Some(p) = self.get_posting(tri) {
                postings.push(p);
            } else if !self.is_pruned(tri) {
                any_missing = true;
                break;
            }
        }

        if any_missing {
            if self.exceptional.is_empty() {
                return TrigramLookup::Candidates(Vec::new());
            }
            if max_candidates != 0 && self.exceptional.len() > max_candidates {
                return TrigramLookup::FullScan;
            }
            return TrigramLookup::Candidates(self.exceptional.clone());
        }

        if postings.is_empty() {
            // Every query trigram was pruned as high-frequency.
            return TrigramLookup::FullScan;
        }

        postings.sort_unstable_by_key(|p| p.len());
        let mut acc: Vec<u32> = if postings.len() == 1 {
            if max_candidates != 0 && postings[0].len() > max_candidates {
                return TrigramLookup::FullScan;
            }
            postings[0].to_vec()
        } else {
            let mut out = Vec::with_capacity(postings[0].len().min(4096));
            intersect_sorted_gallop(&mut out, postings[0], postings[1]);
            let mut scratch = Vec::new();
            for &posting in &postings[2..] {
                if out.is_empty() {
                    break;
                }
                scratch.clear();
                intersect_sorted_gallop(&mut scratch, &out, posting);
                std::mem::swap(&mut out, &mut scratch);
            }
            if max_candidates != 0 && out.len() > max_candidates {
                return TrigramLookup::FullScan;
            }
            out
        };

        if !self.exceptional.is_empty() {
            let mut merged = Vec::with_capacity(acc.len().saturating_add(self.exceptional.len()));
            union_sorted(&mut merged, &acc, &self.exceptional);
            if max_candidates != 0 && merged.len() > max_candidates {
                return TrigramLookup::FullScan;
            }
            acc = merged;
        }

        TrigramLookup::Candidates(acc)
    }
}

/// Compressed Sparse Row (CSR) lowercase-ASCII extension inverted index (`ext_id -> &[u32]`).
#[derive(Clone, Debug, Default)]
pub struct CsrExtensionIndex {
    /// Sorted unique lowercase extensions; index `i` corresponds to `ext_id = (i + 1) as u16`.
    pub ext_names: Vec<String>,
    /// CSR offsets (`len = ext_names.len() + 1`).
    pub offsets: Vec<u32>,
    /// Sorted record indices grouped by `ext_id`.
    pub values: Vec<u32>,
}

impl CsrExtensionIndex {
    #[inline]
    pub fn ext_id_of(&self, ext_lower: &str) -> Option<u16> {
        let idx = self
            .ext_names
            .binary_search_by(|s| s.as_str().cmp(ext_lower))
            .ok()?;
        u16::try_from(idx + 1).ok()
    }

    #[inline]
    pub fn posting_for_ext(&self, ext_lower: &str) -> Option<&[u32]> {
        let idx = self
            .ext_names
            .binary_search_by(|s| s.as_str().cmp(ext_lower))
            .ok()?;
        let start = *self.offsets.get(idx)? as usize;
        let end = *self.offsets.get(idx + 1)? as usize;
        self.values.get(start..end)
    }

    /// Returns sorted union of record indices across all matching lowercase extensions.
    pub fn lookup_extensions(
        &self,
        exts_lower: &[&str],
        max_candidates: usize,
    ) -> Option<Vec<u32>> {
        if exts_lower.is_empty() {
            return None;
        }
        let mut lists: Vec<&[u32]> = Vec::with_capacity(exts_lower.len());
        let mut total_len = 0usize;
        for ext in exts_lower {
            if let Some(slice) = self.posting_for_ext(ext)
                && !slice.is_empty()
            {
                total_len = total_len.saturating_add(slice.len());
                if max_candidates != 0 && total_len > max_candidates {
                    return None;
                }
                lists.push(slice);
            }
        }
        if lists.is_empty() {
            return Some(Vec::new());
        }
        if lists.len() == 1 {
            return Some(lists[0].to_vec());
        }
        let mut merged = Vec::with_capacity(total_len);
        for slice in lists {
            merged.extend_from_slice(slice);
        }
        merged.sort_unstable();
        merged.dedup();
        Some(merged)
    }
}

/// Complete immutable UFFS-style compact search index kept in RAM behind `Arc<CompactSearchIndex>`.
#[derive(Clone, Debug, Default)]
pub struct CompactSearchIndex {
    /// Database file size (`fastfiles.db`) when this snapshot was constructed (0 for in-memory).
    pub source_db_size: u64,
    /// `query_visible_epoch` of `IndexPipeline` when built (0 when loaded from cold binary cache).
    pub built_epoch: u64,
    pub volumes: Vec<CompactVolumeInfo>,
    pub records: Vec<CompactRecord>,
    /// Contiguous UTF-8 original-case filename arena.
    pub names_utf8: Vec<u8>,
    /// Contiguous UTF-8 ASCII-folded filename arena (1:1 byte offsets with `names_utf8`).
    pub names_folded: Vec<u8>,
    /// CSR children index (`len(child_offsets) == records.len() + 1`).
    pub child_offsets: Vec<u32>,
    pub child_values: Vec<u32>,
    pub trigrams: CsrTrigramIndex,
    pub extensions: CsrExtensionIndex,
}

impl CompactSearchIndex {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    #[inline]
    pub fn record_count(&self) -> usize {
        self.records.len()
    }

    #[inline]
    pub fn name_utf8_at(&self, rec: &CompactRecord) -> &str {
        let start = rec.name_offset as usize;
        let end = start.saturating_add(rec.name_len as usize);
        self.names_utf8
            .get(start..end)
            .and_then(|b| std::str::from_utf8(b).ok())
            .unwrap_or("")
    }

    #[inline]
    pub fn name_folded_bytes_at(&self, rec: &CompactRecord) -> &[u8] {
        let start = rec.name_offset as usize;
        let end = start.saturating_add(rec.name_len as usize);
        self.names_folded.get(start..end).unwrap_or(&[])
    }

    #[inline]
    pub fn children_of(&self, dir_idx: u32) -> &[u32] {
        let i = dir_idx as usize;
        if i + 1 >= self.child_offsets.len() {
            return &[];
        }
        let s = self.child_offsets[i] as usize;
        let e = self.child_offsets[i + 1] as usize;
        self.child_values.get(s..e).unwrap_or(&[])
    }

    /// Resolves a normalized Windows directory path (e.g. `D:\Documents\tryPython\FastFiles-rs`
    /// or `C:\`) to its `record_idx` in `O(depth * avg_dir_children)`.
    pub fn find_dir_index_by_path(&self, path: &str) -> Option<u32> {
        let trimmed = path.trim().trim_end_matches(['\\', '/']);
        if trimmed.len() < 2 || trimmed.as_bytes()[1] != b':' {
            return None;
        }
        let drive_prefix = &trimmed[..2];
        let vol = self
            .volumes
            .iter()
            .find(|v| v.available && v.prefix.eq_ignore_ascii_case(drive_prefix))?;
        if vol.root_idx == u32::MAX || (vol.root_idx as usize) >= self.records.len() {
            return None;
        }
        let mut cur = vol.root_idx;
        let rest = trimmed[2..].trim_start_matches(['\\', '/']);
        if rest.is_empty() {
            return Some(cur);
        }
        for segment in rest.split(['\\', '/']).filter(|s| !s.is_empty()) {
            let seg_folded = fold_ascii_str(segment);
            let mut found = None;
            for &child_idx in self.children_of(cur) {
                let rec = &self.records[child_idx as usize];
                if !rec.is_dir() {
                    continue;
                }
                if self.name_folded_bytes_at(rec) == seg_folded.as_bytes() {
                    found = Some(child_idx);
                    break;
                }
            }
            cur = found?;
        }
        Some(cur)
    }

    /// Returns `true` iff `rec_idx` is a direct child (when `!recursive`) or descendant
    /// (when `recursive`) of `scope_dir_idx` via direct `parent_idx` array hops.
    #[inline]
    pub fn is_in_subtree(&self, rec_idx: u32, scope_dir_idx: u32, recursive: bool) -> bool {
        let Some(rec) = self.records.get(rec_idx as usize) else {
            return false;
        };
        if rec.is_volume_root() {
            return false;
        }
        if !recursive {
            return rec.parent_idx == scope_dir_idx;
        }
        let mut cur = rec.parent_idx;
        let mut steps = 0usize;
        while cur != u32::MAX && steps < K_MAX_PATH_DEPTH {
            if cur == scope_dir_idx {
                return true;
            }
            let Some(parent) = self.records.get(cur as usize) else {
                break;
            };
            if parent.parent_idx == cur {
                break;
            }
            cur = parent.parent_idx;
            steps += 1;
        }
        false
    }

    /// Resolves the parent folder path of `rec_idx` using a per-query `DirCache` (UFFS pattern).
    /// Returns the directory path (e.g. `D:\Documents\tryPython\FastFiles-rs` or `C:\`).
    pub fn resolve_folder_cached(
        &self,
        rec_idx: u32,
        dir_cache: &mut HashMap<u32, String>,
    ) -> String {
        let Some(rec) = self.records.get(rec_idx as usize) else {
            return String::new();
        };
        let parent_idx = rec.parent_idx;
        if rec.is_volume_root() || parent_idx == u32::MAX {
            return self
                .volumes
                .get(rec.volume_idx as usize)
                .map(|v| format!("{}\\", v.prefix))
                .unwrap_or_default();
        }
        self.resolve_dir_path_cached(parent_idx, dir_cache)
    }

    /// Resolves the full directory path of directory slot `dir_idx` with memoization.
    pub fn resolve_dir_path_cached(
        &self,
        dir_idx: u32,
        dir_cache: &mut HashMap<u32, String>,
    ) -> String {
        if let Some(cached) = dir_cache.get(&dir_idx) {
            return cached.clone();
        }

        // Collect ancestor chain up to the first cached ancestor or volume root.
        let mut chain: Vec<u32> = Vec::with_capacity(16);
        let mut cur = dir_idx;
        let mut base_path: Option<String> = None;
        let mut steps = 0usize;
        while cur != u32::MAX && steps < K_MAX_PATH_DEPTH {
            if let Some(cached) = dir_cache.get(&cur) {
                base_path = Some(cached.clone());
                break;
            }
            let Some(rec) = self.records.get(cur as usize) else {
                break;
            };
            if rec.is_volume_root() || rec.parent_idx == cur || rec.parent_idx == u32::MAX {
                let prefix = self
                    .volumes
                    .get(rec.volume_idx as usize)
                    .map(|v| v.prefix.as_str())
                    .unwrap_or("");
                let root_str = if prefix.is_empty() {
                    String::new()
                } else {
                    format!("{prefix}\\")
                };
                dir_cache.insert(cur, root_str.clone());
                base_path = Some(root_str);
                break;
            }
            chain.push(cur);
            cur = rec.parent_idx;
            steps += 1;
        }

        let mut path = base_path.unwrap_or_else(|| {
            self.records
                .get(dir_idx as usize)
                .and_then(|r| self.volumes.get(r.volume_idx as usize))
                .map(|v| format!("{}\\", v.prefix))
                .unwrap_or_default()
        });

        for &node_idx in chain.iter().rev() {
            let rec = &self.records[node_idx as usize];
            let seg = self.name_utf8_at(rec);
            if !seg.is_empty() {
                if !path.is_empty() && !path.ends_with('\\') {
                    path.push('\\');
                }
                path.push_str(seg);
            }
            dir_cache.insert(node_idx, path.clone());
        }

        path
    }

    /// Builds a [`CompactSearchIndex`] directly from an in-memory [`Projection`] plus resolved
    /// volume prefixes (`volume_row_id -> (VolumeKey, prefix_utf8, available)`).
    pub fn build_from_projection(
        projection: &Projection,
        volumes_meta: &[(VolumeRowId, VolumeKey, String, bool)],
        source_db_size: u64,
        built_epoch: u64,
    ) -> Self {
        let mut vol_index_map: HashMap<VolumeRowId, u16> =
            HashMap::with_capacity(volumes_meta.len());
        let mut volumes: Vec<CompactVolumeInfo> = Vec::with_capacity(volumes_meta.len());
        for (row_id, key, prefix, available) in volumes_meta {
            if let Ok(vidx) = u16::try_from(volumes.len()) {
                vol_index_map.insert(*row_id, vidx);
                volumes.push(CompactVolumeInfo {
                    row_id: *row_id,
                    key: *key,
                    prefix: prefix.clone(),
                    root_idx: u32::MAX,
                    available: *available,
                });
            }
        }

        let est_rows = projection.entry_count();
        let mut records: Vec<CompactRecord> = Vec::with_capacity(est_rows);
        let mut names_utf8: Vec<u8> = Vec::with_capacity(est_rows.saturating_mul(24));
        let mut names_folded: Vec<u8> = Vec::with_capacity(est_rows.saturating_mul(24));
        let mut key_to_slot: HashMap<EntryKey, u32> = HashMap::with_capacity(est_rows);
        let mut raw_parents: Vec<(VolumeRowId, FileId)> = Vec::with_capacity(est_rows);

        let mut ext_to_id: HashMap<String, u16> = HashMap::with_capacity(2048);
        let mut ext_names: Vec<String> = Vec::new();
        let mut ext_counts: Vec<u32> = Vec::new();

        projection.for_each_entry_value(|entry| {
            let Some(&vol_idx) = vol_index_map.get(&entry.volume_row_id) else {
                return;
            };
            let is_root = entry.parent_frn == entry.frn;
            let name_u16 = projection.names().get(entry.name_id);
            let name_str = String::from_utf16_lossy(name_u16);
            let name_bytes = name_str.as_bytes();
            let Ok(name_offset) = u32::try_from(names_utf8.len()) else {
                return;
            };
            let name_len = name_bytes.len().min(u16::MAX as usize) as u16;
            let slice = &name_bytes[..name_len as usize];
            names_utf8.extend_from_slice(slice);
            for &b in slice {
                names_folded.push(if b.is_ascii_uppercase() { b + 0x20 } else { b });
            }

            let is_dir = (entry.attributes & K_FILE_ATTRIBUTE_DIRECTORY) != 0;
            let name_is_ascii = entry.name_is_ascii;
            let exceptional = !name_is_ascii && name_requires_candidate_side_set(name_u16);

            let mut flags = 0u16;
            if is_dir {
                flags |= K_COMPACT_FLAG_IS_DIR;
            }
            if entry.allocated_size_known {
                flags |= K_COMPACT_FLAG_ALLOC_KNOWN;
            }
            if name_is_ascii {
                flags |= K_COMPACT_FLAG_NAME_ASCII;
            }
            if is_root {
                flags |= K_COMPACT_FLAG_IS_VOLUME_ROOT;
            }
            if exceptional {
                flags |= K_COMPACT_FLAG_EXCEPTIONAL_FOLD;
            }

            let ext_id = if !is_dir && !is_root {
                intern_extension_from_folded(
                    &names_folded[name_offset as usize..name_offset as usize + name_len as usize],
                    &mut ext_to_id,
                    &mut ext_names,
                    &mut ext_counts,
                )
            } else {
                0
            };

            let char_mask = compute_folded_bytes_char_mask(
                &names_folded[name_offset as usize..name_offset as usize + name_len as usize],
                name_is_ascii,
            );

            let slot = records.len() as u32;
            if is_root {
                volumes[vol_idx as usize].root_idx = slot;
            }
            key_to_slot.insert(EntryKey::new(entry.volume_row_id, entry.frn), slot);
            raw_parents.push((entry.volume_row_id, entry.parent_frn));
            records.push(CompactRecord {
                volume_idx: vol_idx,
                ext_id,
                name_len,
                flags,
                name_offset,
                parent_idx: u32::MAX,
                frn_low: entry.frn.low,
                frn_high: entry.frn.high,
                size_bytes: entry.size_bytes,
                allocated_size_bytes: entry.allocated_size_bytes,
                modified_time: entry.last_modified_time,
                created_time: entry.creation_time,
                char_mask,
            });
        });

        finalize_compact_index(
            volumes,
            records,
            names_utf8,
            names_folded,
            key_to_slot,
            raw_parents,
            ext_names,
            ext_counts,
            source_db_size,
            built_epoch,
        )
    }

    /// Builds a [`CompactSearchIndex`] directly from SQLite [`Store`] in one sequential scan
    /// per volume (much faster than rebuilding `Projection` when volumes were evicted/cold).
    pub fn build_from_store(
        store: &Store,
        volumes_meta: &[(VolumeRowId, VolumeKey, String, bool)],
        source_db_size: u64,
        built_epoch: u64,
    ) -> Self {
        let mut volumes: Vec<CompactVolumeInfo> = Vec::with_capacity(volumes_meta.len());
        let mut est_rows = 0usize;
        for (row_id, key, prefix, available) in volumes_meta {
            if let Some(meta) = store.get_volume_metadata(*row_id) {
                est_rows = est_rows.saturating_add(meta.entry_count as usize);
            }
            volumes.push(CompactVolumeInfo {
                row_id: *row_id,
                key: *key,
                prefix: prefix.clone(),
                root_idx: u32::MAX,
                available: *available,
            });
        }

        let mut records: Vec<CompactRecord> = Vec::with_capacity(est_rows);
        let mut names_utf8: Vec<u8> = Vec::with_capacity(est_rows.saturating_mul(24));
        let mut names_folded: Vec<u8> = Vec::with_capacity(est_rows.saturating_mul(24));
        let mut key_to_slot: HashMap<EntryKey, u32> = HashMap::with_capacity(est_rows);
        let mut raw_parents: Vec<(VolumeRowId, FileId)> = Vec::with_capacity(est_rows);

        let mut ext_to_id: HashMap<String, u16> = HashMap::with_capacity(2048);
        let mut ext_names: Vec<String> = Vec::new();
        let mut ext_counts: Vec<u32> = Vec::new();

        for (v_i, vol) in volumes.iter_mut().enumerate() {
            if !vol.available || vol.prefix.is_empty() {
                continue;
            }
            let Ok(vol_idx) = u16::try_from(v_i) else {
                break;
            };
            let vol_row_id = vol.row_id;
            let mut u16_scratch: Vec<u16> = Vec::with_capacity(64);
            let _ = store.for_each_entry_utf8(vol_row_id, |rec| {
                let is_root = rec.parent_id == rec.id;
                let Ok(name_offset) = u32::try_from(names_utf8.len()) else {
                    return;
                };
                let name_is_ascii = rec.name_bytes.is_ascii();
                let (name_len, exceptional) = if name_is_ascii {
                    let len = rec.name_bytes.len().min(u16::MAX as usize);
                    let slice = &rec.name_bytes[..len];
                    names_utf8.extend_from_slice(slice);
                    names_folded.extend(
                        slice
                            .iter()
                            .map(|&b| if b.is_ascii_uppercase() { b + 0x20 } else { b }),
                    );
                    (len as u16, false)
                } else {
                    let cow = String::from_utf8_lossy(rec.name_bytes);
                    let raw = cow.as_bytes();
                    let len = raw.len().min(u16::MAX as usize);
                    let slice = &raw[..len];
                    names_utf8.extend_from_slice(slice);
                    names_folded.extend(
                        slice
                            .iter()
                            .map(|&b| if b.is_ascii_uppercase() { b + 0x20 } else { b }),
                    );
                    u16_scratch.clear();
                    u16_scratch.extend(cow.encode_utf16());
                    (len as u16, name_requires_candidate_side_set(&u16_scratch))
                };

                let is_dir = (rec.attributes & K_FILE_ATTRIBUTE_DIRECTORY) != 0;

                let mut flags = 0u16;
                if is_dir {
                    flags |= K_COMPACT_FLAG_IS_DIR;
                }
                if rec.allocated_size_known {
                    flags |= K_COMPACT_FLAG_ALLOC_KNOWN;
                }
                if name_is_ascii {
                    flags |= K_COMPACT_FLAG_NAME_ASCII;
                }
                if is_root {
                    flags |= K_COMPACT_FLAG_IS_VOLUME_ROOT;
                }
                if exceptional {
                    flags |= K_COMPACT_FLAG_EXCEPTIONAL_FOLD;
                }

                let ext_id = if !is_dir && !is_root {
                    intern_extension_from_folded(
                        &names_folded
                            [name_offset as usize..name_offset as usize + name_len as usize],
                        &mut ext_to_id,
                        &mut ext_names,
                        &mut ext_counts,
                    )
                } else {
                    0
                };

                let char_mask = compute_folded_bytes_char_mask(
                    &names_folded[name_offset as usize..name_offset as usize + name_len as usize],
                    name_is_ascii,
                );

                let slot = records.len() as u32;
                if is_root {
                    vol.root_idx = slot;
                }
                key_to_slot.insert(EntryKey::new(vol_row_id, rec.id), slot);
                raw_parents.push((vol_row_id, rec.parent_id));
                records.push(CompactRecord {
                    volume_idx: vol_idx,
                    ext_id,
                    name_len,
                    flags,
                    name_offset,
                    parent_idx: u32::MAX,
                    frn_low: rec.id.low,
                    frn_high: rec.id.high,
                    size_bytes: rec.size_bytes,
                    allocated_size_bytes: rec.allocated_size_bytes,
                    modified_time: rec.last_modified_time,
                    created_time: rec.creation_time,
                    char_mask,
                });
            });
        }

        finalize_compact_index(
            volumes,
            records,
            names_utf8,
            names_folded,
            key_to_slot,
            raw_parents,
            ext_names,
            ext_counts,
            source_db_size,
            built_epoch,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn finalize_compact_index(
    volumes: Vec<CompactVolumeInfo>,
    mut records: Vec<CompactRecord>,
    names_utf8: Vec<u8>,
    names_folded: Vec<u8>,
    key_to_slot: HashMap<EntryKey, u32>,
    raw_parents: Vec<(VolumeRowId, FileId)>,
    ext_names_unsorted: Vec<String>,
    ext_counts_unsorted: Vec<u32>,
    source_db_size: u64,
    built_epoch: u64,
) -> CompactSearchIndex {
    let n = records.len();

    // 1. Resolve `parent_idx` + count children per parent in one pass.
    let mut child_counts = vec![0u32; n];
    for (i, rec) in records.iter_mut().enumerate() {
        if rec.is_volume_root() {
            rec.parent_idx = u32::MAX;
            continue;
        }
        let (vol_id, parent_frn) = raw_parents[i];
        if let Some(&p_slot) = key_to_slot.get(&EntryKey::new(vol_id, parent_frn))
            && p_slot as usize != i
        {
            rec.parent_idx = p_slot;
            child_counts[p_slot as usize] = child_counts[p_slot as usize].saturating_add(1);
        }
    }
    drop(key_to_slot);
    drop(raw_parents);

    // 2. Build CSR children index.
    let mut child_offsets = Vec::with_capacity(n + 1);
    let mut running_children = 0u32;
    for &c in &child_counts {
        child_offsets.push(running_children);
        running_children = running_children.saturating_add(c);
    }
    child_offsets.push(running_children);
    let mut child_write = child_offsets[..n].to_vec();
    let mut child_values = vec![0u32; running_children as usize];
    for (i, rec) in records.iter().enumerate() {
        let p = rec.parent_idx;
        if p != u32::MAX && (p as usize) < n {
            let wp = &mut child_write[p as usize];
            let pos = *wp as usize;
            if pos < child_values.len() {
                child_values[pos] = i as u32;
                *wp += 1;
            }
        }
    }
    drop(child_counts);
    drop(child_write);

    // 3. Canonicalize extension IDs in sorted order and build CSR ExtensionIndex.
    let ext_len = ext_names_unsorted.len();
    let mut ext_order: Vec<usize> = (0..ext_len).collect();
    ext_order.sort_unstable_by(|&a, &b| ext_names_unsorted[a].cmp(&ext_names_unsorted[b]));
    let mut old_to_new_ext: Vec<u16> = vec![0u16; ext_len + 1];
    let mut sorted_ext_names: Vec<String> = Vec::with_capacity(ext_len);
    let mut ext_offsets: Vec<u32> = Vec::with_capacity(ext_len + 1);
    let mut ext_running = 0u32;
    for (new_i, &old_i) in ext_order.iter().enumerate() {
        old_to_new_ext[old_i + 1] = (new_i + 1) as u16;
        sorted_ext_names.push(ext_names_unsorted[old_i].clone());
        ext_offsets.push(ext_running);
        ext_running = ext_running.saturating_add(ext_counts_unsorted[old_i]);
    }
    ext_offsets.push(ext_running);

    let mut ext_write = ext_offsets[..ext_len].to_vec();
    let mut ext_values = vec![0u32; ext_running as usize];
    for (i, rec) in records.iter_mut().enumerate() {
        if rec.ext_id != 0 {
            let new_id = old_to_new_ext[rec.ext_id as usize];
            rec.ext_id = new_id;
            if new_id != 0 {
                let wp = &mut ext_write[(new_id - 1) as usize];
                let pos = *wp as usize;
                if pos < ext_values.len() {
                    ext_values[pos] = i as u32;
                    *wp += 1;
                }
            }
        }
    }
    let extensions = CsrExtensionIndex {
        ext_names: sorted_ext_names,
        offsets: ext_offsets,
        values: ext_values,
    };

    // 4. Build CSR TrigramIndex in parallel.
    let trigrams = CsrTrigramIndex::build(&records, &names_folded);

    CompactSearchIndex {
        source_db_size,
        built_epoch,
        volumes,
        records,
        names_utf8,
        names_folded,
        child_offsets,
        child_values,
        trigrams,
        extensions,
    }
}

#[inline]
fn intern_extension_from_folded(
    folded_bytes: &[u8],
    ext_to_id: &mut HashMap<String, u16>,
    ext_names: &mut Vec<String>,
    ext_counts: &mut Vec<u32>,
) -> u16 {
    let Some(dot_pos) = folded_bytes.iter().rposition(|&b| b == b'.') else {
        return 0;
    };
    // Leading dot (`.gitignore`) or trailing dot (`foo.`) has no extension.
    if dot_pos == 0 || dot_pos + 1 >= folded_bytes.len() {
        return 0;
    }
    let ext_slice = &folded_bytes[dot_pos + 1..];
    if ext_slice.len() > 24
        || !ext_slice
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return 0;
    }
    let Ok(ext_str) = std::str::from_utf8(ext_slice) else {
        return 0;
    };
    if let Some(&id) = ext_to_id.get(ext_str) {
        ext_counts[(id - 1) as usize] = ext_counts[(id - 1) as usize].saturating_add(1);
        return id;
    }
    if ext_names.len() >= (u16::MAX as usize - 1) {
        return 0;
    }
    let new_id = (ext_names.len() + 1) as u16;
    let owned = ext_str.to_owned();
    ext_to_id.insert(owned.clone(), new_id);
    ext_names.push(owned);
    ext_counts.push(1);
    new_id
}

/// Computes the 64-bit ASCII-folded character presence bitmask (compatible with `Projection`).
#[inline]
pub fn compute_folded_bytes_char_mask(folded_bytes: &[u8], is_ascii: bool) -> u64 {
    let mut mask = if is_ascii { 0u64 } else { 1u64 << 63 };
    for &b in folded_bytes {
        if b < 0x80 {
            let bit = ascii_char_mask_bit(b);
            if bit < 63 {
                mask |= 1u64 << bit;
            }
        } else {
            mask |= 1u64 << 63;
        }
    }
    mask
}

/// Computes the required 64-bit char bitmask for a lowercase ASCII needle slice.
#[inline]
pub fn compute_needle_char_mask(folded_ascii_needle: &[u8]) -> u64 {
    let mut mask = 0u64;
    for &b in folded_ascii_needle {
        if b < 0x80 {
            let bit = ascii_char_mask_bit(b);
            if bit < 63 {
                mask |= 1u64 << bit;
            }
        }
    }
    mask
}

#[inline]
const fn ascii_char_mask_bit(b: u8) -> u32 {
    match b {
        b'a'..=b'z' => (b - b'a') as u32,
        b'0'..=b'9' => 26 + (b - b'0') as u32,
        b'.' => 36,
        b'_' => 37,
        b'-' => 38,
        b' ' => 39,
        _ => 40 + ((b as u32) % 23),
    }
}

#[inline]
fn fold_ascii_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        out.push(if b.is_ascii_uppercase() {
            (b + 0x20) as char
        } else {
            b as char
        });
    }
    out
}

/// Galloping/merge intersection for two sorted `u32` posting slices.
/// Uses exponential (galloping) search when `right.len() >= left.len() * 8`.
pub fn intersect_sorted_gallop(out: &mut Vec<u32>, left: &[u32], right: &[u32]) {
    if left.is_empty() || right.is_empty() {
        return;
    }
    let (short, long) = if left.len() <= right.len() {
        (left, right)
    } else {
        (right, left)
    };

    if long.len() >= short.len().saturating_mul(8) {
        let mut lo = 0usize;
        for &target in short {
            if lo >= long.len() {
                break;
            }
            if long[lo] == target {
                out.push(target);
                lo += 1;
                continue;
            }
            if long[lo] > target {
                continue;
            }
            // Exponential gallop forward to bracket `target`.
            let mut step = 1usize;
            let mut hi = lo + 1;
            while hi < long.len() && long[hi] < target {
                lo = hi;
                step <<= 1;
                hi = (lo + step).min(long.len());
            }
            match long[lo..hi].binary_search(&target) {
                Ok(rel) => {
                    out.push(target);
                    lo = lo + rel + 1;
                }
                Err(rel) => {
                    lo += rel;
                }
            }
        }
    } else {
        let mut i = 0usize;
        let mut j = 0usize;
        while i < short.len() && j < long.len() {
            match short[i].cmp(&long[j]) {
                std::cmp::Ordering::Less => i += 1,
                std::cmp::Ordering::Greater => j += 1,
                std::cmp::Ordering::Equal => {
                    out.push(short[i]);
                    i += 1;
                    j += 1;
                }
            }
        }
    }
}

fn union_sorted(out: &mut Vec<u32>, left: &[u32], right: &[u32]) {
    let mut i = 0usize;
    let mut j = 0usize;
    while i < left.len() && j < right.len() {
        match left[i].cmp(&right[j]) {
            std::cmp::Ordering::Less => {
                out.push(left[i]);
                i += 1;
            }
            std::cmp::Ordering::Greater => {
                out.push(right[j]);
                j += 1;
            }
            std::cmp::Ordering::Equal => {
                out.push(left[i]);
                i += 1;
                j += 1;
            }
        }
    }
    if i < left.len() {
        out.extend_from_slice(&left[i..]);
    }
    if j < right.len() {
        out.extend_from_slice(&right[j..]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entry_record::EntryRecord;

    fn make_rec(frn: u64, parent: u64, name: &str, is_dir: bool) -> EntryRecord {
        EntryRecord {
            id: FileId::from_ntfs(frn),
            parent_id: FileId::from_ntfs(parent),
            name: name.encode_utf16().collect(),
            size_bytes: if is_dir { 0 } else { 1024 },
            allocated_size_bytes: if is_dir { 0 } else { 4096 },
            allocated_size_known: true,
            creation_time: 100,
            last_modified_time: 200,
            last_access_time: 300,
            attributes: if is_dir {
                K_FILE_ATTRIBUTE_DIRECTORY
            } else {
                0x20
            },
        }
    }

    #[test]
    fn compact_index_trigram_extension_subtree_and_path_resolution() {
        let mut proj = Projection::new();
        let vol_id = VolumeRowId(1);
        let key = VolumeKey::new([7u8; 16], 42);
        proj.upsert(vol_id, &make_rec(5, 5, "D:", true));
        proj.upsert(vol_id, &make_rec(10, 5, "Documents", true));
        proj.upsert(vol_id, &make_rec(20, 10, "FastFiles-rs", true));
        proj.upsert(vol_id, &make_rec(30, 20, "Cargo.toml", false));
        proj.upsert(vol_id, &make_rec(31, 20, "README.md", false));
        proj.upsert(vol_id, &make_rec(32, 10, "report.pdf", false));

        let idx = CompactSearchIndex::build_from_projection(
            &proj,
            &[(vol_id, key, "D:".to_owned(), true)],
            1234,
            9,
        );
        assert_eq!(idx.record_count(), 6);

        // Trigram lookup for "cargo"
        let needle: Vec<u16> = "cargo".encode_utf16().collect();
        let TrigramLookup::Candidates(cands) = idx.trigrams.lookup_terms(&[&needle], 1024) else {
            panic!("expected trigram candidates");
        };
        assert_eq!(cands.len(), 1);
        assert_eq!(
            idx.name_utf8_at(&idx.records[cands[0] as usize]),
            "Cargo.toml"
        );

        // Extension lookup for "toml"
        let ext_hits = idx.extensions.lookup_extensions(&["toml"], 1024).unwrap();
        assert_eq!(ext_hits, cands);

        // Absent trigram -> instant empty
        let miss: Vec<u16> = "zzzzq".encode_utf16().collect();
        assert_eq!(
            idx.trigrams.lookup_terms(&[&miss], 1024),
            TrigramLookup::Candidates(Vec::new())
        );

        // Subtree lookup & DirCache path resolution
        let dir_idx = idx
            .find_dir_index_by_path(r"D:\Documents\FastFiles-rs")
            .expect("find dir");
        assert!(idx.is_in_subtree(cands[0], dir_idx, true));
        assert!(idx.is_in_subtree(cands[0], dir_idx, false));
        let mut cache = HashMap::new();
        assert_eq!(
            idx.resolve_folder_cached(cands[0], &mut cache),
            r"D:\Documents\FastFiles-rs"
        );
    }
}
