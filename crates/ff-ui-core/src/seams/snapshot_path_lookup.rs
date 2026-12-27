//! Case-insensitive snapshot directory lookup (`SnapshotPathLookup.h`).

use std::collections::BTreeMap;

use ff_protocol::snapshot_format::SnapshotDirectory;
use ff_protocol::windows_path::{windows_path_equal, windows_path_equal_u16};

#[must_use]
pub fn matches_pending_snapshot_path(column_path: &str, pending_path: &str) -> bool {
    pending_path.is_empty() || windows_path_equal(column_path, pending_path)
}

#[must_use]
pub fn find_snapshot_directory<'a>(
    snapshot: &'a BTreeMap<String, SnapshotDirectory>,
    path: &str,
) -> Option<&'a SnapshotDirectory> {
    if let Some(exact) = snapshot.get(path) {
        return Some(exact);
    }
    snapshot
        .iter()
        .find(|(candidate, _)| windows_path_equal(candidate, path))
        .map(|(_, dir)| dir)
}

#[must_use]
pub fn find_snapshot_directory_u16<'a>(
    snapshot: &'a BTreeMap<Vec<u16>, SnapshotDirectory>,
    path: &[u16],
) -> Option<&'a SnapshotDirectory> {
    if let Some(exact) = snapshot.get(path) {
        return Some(exact);
    }
    snapshot
        .iter()
        .find(|(candidate, _)| windows_path_equal_u16(candidate, path))
        .map(|(_, dir)| dir)
}
