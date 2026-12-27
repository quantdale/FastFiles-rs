//! Storage ranking scope normalization, containment, and top-100 snapshot ranking (`StorageRanking.h`).

use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap};

use ff_protocol::snapshot_format::{DirectoryEnumerationStatus, SnapshotDirectory};
use ff_protocol::windows_path::windows_path_equal;

pub const K_STORAGE_RANKING_LIMIT: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct StorageRankingColumnWidths {
    pub name: f32,
    pub size: f32,
    pub location: f32,
}

#[must_use]
pub fn compute_storage_ranking_column_widths(available_dip: f32) -> StorageRankingColumnWidths {
    let available = if available_dip.is_finite() {
        available_dip.max(0.0)
    } else {
        0.0
    };
    let name = (available * 0.38).clamp(96.0, 220.0);
    let size = (available * 0.18).clamp(64.0, 100.0);
    StorageRankingColumnWidths {
        name,
        size,
        location: (available - name - size).max(64.0),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StorageRankingScope {
    pub match_path: String,
    pub indexed_supported: bool,
}

#[must_use]
pub fn normalize_storage_ranking_scope(path: &str) -> Option<StorageRankingScope> {
    let mut normalized = path.replace('/', "\\");
    if normalized.len() >= 8 && normalized[..8].eq_ignore_ascii_case("\\\\?\\UNC\\") {
        normalized = format!("\\\\{}", &normalized[8..]);
    } else if let Some(rest) = normalized.strip_prefix("\\\\?\\") {
        normalized = rest.to_owned();
    }

    let b = normalized.as_bytes();
    let drive = b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\';
    let unc = normalized.starts_with("\\\\") && normalized.len() > 4;
    if !drive && !unc {
        return None;
    }

    let start = if drive { 3 } else { 2 };
    let mut norm_clean = normalized;
    let mut pos = start;
    let mut comp_count = 0usize;
    while pos < norm_clean.len() {
        let end = norm_clean[pos..]
            .find('\\')
            .map(|off| pos + off)
            .unwrap_or(norm_clean.len());
        let part = &norm_clean[pos..end];
        if part.is_empty() || part == "." || part == ".." || part.contains(':') {
            return None;
        }
        comp_count += 1;
        if end == norm_clean.len() {
            break;
        }
        pos = end + 1;
    }
    if unc && comp_count < 2 {
        return None;
    }
    while norm_clean.len() > 3 && norm_clean.ends_with('\\') {
        norm_clean.pop();
    }
    Some(StorageRankingScope {
        match_path: norm_clean,
        indexed_supported: drive,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageRankingDisplayIdentity {
    pub scope: StorageRankingScope,
    pub source_epoch: u64,
    pub indexed: bool,
}

#[must_use]
pub fn storage_ranking_display_can_refresh(
    display: Option<&StorageRankingDisplayIdentity>,
    current_path: &str,
    source_epoch: u64,
    visible: bool,
    recursive: bool,
) -> bool {
    let Some(display) = display else {
        return false;
    };
    if !visible || !recursive || display.source_epoch != source_epoch {
        return false;
    }
    let Some(scope) = normalize_storage_ranking_scope(current_path) else {
        return false;
    };
    scope.match_path.len() == display.scope.match_path.len()
        && windows_path_equal(&scope.match_path, &display.scope.match_path)
}

#[must_use]
pub const fn storage_ranking_refreshing_status_text(indexed: bool) -> &'static str {
    if indexed {
        "Coverage unverified \u{2014} refreshing previous known files\u{2026}"
    } else {
        "Partial coverage \u{2014} refreshing previous known files\u{2026}"
    }
}

#[must_use]
pub fn storage_ranking_contains(scope: &StorageRankingScope, folder: &str) -> bool {
    if scope.match_path.is_empty() {
        return false;
    }
    let Some(normalized) = normalize_storage_ranking_scope(folder) else {
        return false;
    };
    if normalized.match_path.len() < scope.match_path.len() {
        return false;
    }
    let prefix = &normalized.match_path[..scope.match_path.len()];
    if !windows_path_equal(&scope.match_path, prefix) {
        return false;
    }
    normalized.match_path.len() == scope.match_path.len()
        || scope.match_path.ends_with('\\')
        || normalized.match_path.as_bytes()[scope.match_path.len()] == b'\\'
}

#[must_use]
pub fn storage_ranking_location_text(scope_folder: &str, folder: &str) -> String {
    let Some(scope) = normalize_storage_ranking_scope(scope_folder) else {
        return folder.to_owned();
    };
    let Some(normalized) = normalize_storage_ranking_scope(folder) else {
        return folder.to_owned();
    };
    if !storage_ranking_contains(&scope, folder) {
        return folder.to_owned();
    }
    if scope.match_path.len() == normalized.match_path.len() {
        return "This folder".to_owned();
    }
    let offset = scope.match_path.len() + usize::from(!scope.match_path.ends_with('\\'));
    normalized.match_path[offset..].to_owned()
}

#[must_use]
pub fn storage_ranking_completion_matches(
    generation: u64,
    current_generation: u64,
    current_path: &str,
    completion_scope: &StorageRankingScope,
    visible: bool,
    recursive: bool,
) -> bool {
    if !visible || !recursive || generation == 0 || generation != current_generation {
        return false;
    }
    let Some(scope) = normalize_storage_ranking_scope(current_path) else {
        return false;
    };
    scope.match_path.len() == completion_scope.match_path.len()
        && windows_path_equal(&scope.match_path, &completion_scope.match_path)
}

#[must_use]
pub fn storage_ranking_item_path(folder: &str, name: &str) -> String {
    if normalize_storage_ranking_scope(folder).is_none()
        || name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['\\', '/', ':'])
    {
        return String::new();
    }
    if folder.ends_with('\\') || folder.ends_with('/') {
        format!("{folder}{name}")
    } else {
        format!("{folder}\\{name}")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageRankingItem {
    pub name: String,
    pub folder: String,
    pub size_bytes: u64,
    pub modified_time: u64,
    pub created_time: u64,
    pub volume_id: i64,
    pub id: u64,
    pub parent_id: u64,
    pub persistent_indexed: bool,
    pub allocated_size_bytes: u64,
    pub allocated_size_known: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StorageRankingResponse {
    pub items: Vec<StorageRankingItem>,
    pub cancelled: bool,
    pub truncated: bool,
    pub total_matched: usize,
}

#[derive(Clone, Eq, PartialEq)]
struct MinHeapItem(StorageRankingItem);

impl Ord for MinHeapItem {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reverse ordering so BinaryHeap (max-heap) pops smallest size first,
        // keeping the top-100 largest files.
        other
            .0
            .size_bytes
            .cmp(&self.0.size_bytes)
            .then_with(|| self.0.folder.cmp(&other.0.folder))
            .then_with(|| self.0.name.cmp(&other.0.name))
    }
}

impl PartialOrd for MinHeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[must_use]
pub fn rank_known_storage_snapshot<F>(
    snapshot: &BTreeMap<String, SnapshotDirectory>,
    scope: &StorageRankingScope,
    mut cancelled: F,
) -> StorageRankingResponse
where
    F: FnMut() -> bool,
{
    let mut heap: BinaryHeap<MinHeapItem> = BinaryHeap::with_capacity(K_STORAGE_RANKING_LIMIT + 1);
    let mut total_matched = 0usize;

    for (folder, directory) in snapshot {
        if cancelled() {
            return StorageRankingResponse {
                items: Vec::new(),
                cancelled: true,
                truncated: false,
                total_matched: 0,
            };
        }
        if directory.status != DirectoryEnumerationStatus::Success
            || !storage_ranking_contains(scope, folder)
        {
            continue;
        }
        for entry in &directory.entries {
            if entry.is_directory {
                continue;
            }
            let name = String::from_utf16_lossy(&entry.name);
            if storage_ranking_item_path(folder, &name).is_empty() {
                continue;
            }
            total_matched += 1;
            let item = StorageRankingItem {
                name,
                folder: folder.clone(),
                size_bytes: entry.size_bytes,
                modified_time: entry.last_modified_time,
                created_time: entry.creation_time,
                volume_id: entry.volume_row_id,
                id: entry.file_id_low,
                parent_id: entry.parent_id_low,
                persistent_indexed: entry.volume_row_id != 0,
                allocated_size_bytes: entry.allocated_size_bytes,
                allocated_size_known: entry.allocated_size_known,
            };
            if heap.len() < K_STORAGE_RANKING_LIMIT {
                heap.push(MinHeapItem(item));
            } else if let Some(smallest) = heap.peek()
                && item.size_bytes > smallest.0.size_bytes
            {
                heap.pop();
                heap.push(MinHeapItem(item));
            }
        }
    }

    let mut items: Vec<StorageRankingItem> = heap.into_iter().map(|w| w.0).collect();
    items.sort_by(|a, b| {
        b.size_bytes
            .cmp(&a.size_bytes)
            .then_with(|| a.folder.cmp(&b.folder))
            .then_with(|| a.name.cmp(&b.name))
    });

    StorageRankingResponse {
        items,
        cancelled: false,
        truncated: total_matched > K_STORAGE_RANKING_LIMIT,
        total_matched,
    }
}

#[must_use]
pub fn storage_ranking_status_text(count: usize, indexed: bool, truncated: bool) -> String {
    let prefix = if indexed {
        "Coverage unverified \u{2014} indexed files: "
    } else {
        "Partial coverage \u{2014} known files: "
    };
    let tail = if truncated {
        "top 100 logical sizes"
    } else {
        "up to 100 logical sizes"
    };
    format!("{prefix}{count}; subfolders included; {tail}; sorting affects displayed rows")
}
