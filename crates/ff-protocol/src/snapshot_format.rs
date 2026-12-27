//! Shared-memory filesystem snapshot format v3 (engine writer, UI reader).

use std::collections::BTreeMap;

/// Maximum payload bytes allowed in a single snapshot publication (256 MiB).
pub const K_SNAPSHOT_MAXIMUM_PAYLOAD_BYTES: usize = 256 * 1024 * 1024;

/// Snapshot shared-memory format version implemented by this build.
pub const K_SNAPSHOT_FORMAT_VERSION: u32 = 3;

#[must_use]
pub const fn is_snapshot_format_compatible(format_version: u32) -> bool {
    format_version == K_SNAPSHOT_FORMAT_VERSION
}

/// 24-byte shared-memory header (`generation` sits at byte offset 8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SnapshotSharedHeader {
    pub format_version: u32,
    pub reserved: u32,
    pub generation: u64,
    pub payload_size_bytes: u64,
}

impl SnapshotSharedHeader {
    pub const WIRE_SIZE: usize = 24;
    pub const GENERATION_OFFSET: usize = 8;

    #[must_use]
    pub fn from_le_bytes(bytes: [u8; Self::WIRE_SIZE]) -> Self {
        Self {
            format_version: u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            reserved: u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            generation: u64::from_le_bytes([
                bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14],
                bytes[15],
            ]),
            payload_size_bytes: u64::from_le_bytes([
                bytes[16], bytes[17], bytes[18], bytes[19], bytes[20], bytes[21], bytes[22],
                bytes[23],
            ]),
        }
    }

    #[must_use]
    pub fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        let mut out = [0u8; Self::WIRE_SIZE];
        out[0..4].copy_from_slice(&self.format_version.to_le_bytes());
        out[4..8].copy_from_slice(&self.reserved.to_le_bytes());
        out[8..16].copy_from_slice(&self.generation.to_le_bytes());
        out[16..24].copy_from_slice(&self.payload_size_bytes.to_le_bytes());
        out
    }
}

#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DirectoryEnumerationStatus {
    Success = 0,
    AccessDenied = 1,
    #[default]
    NotFound = 2,
    IoError = 3,
}

impl DirectoryEnumerationStatus {
    #[must_use]
    pub const fn from_u32(raw: u32) -> Option<Self> {
        match raw {
            0 => Some(Self::Success),
            1 => Some(Self::AccessDenied),
            2 => Some(Self::NotFound),
            3 => Some(Self::IoError),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SnapshotDirectoryEntry {
    pub name: Vec<u16>,
    pub is_directory: bool,
    pub size_bytes: u64,
    pub allocated_size_bytes: u64,
    pub allocated_size_known: bool,
    pub attributes: u32,
    pub creation_time: u64,
    pub last_modified_time: u64,
    pub volume_row_id: i64,
    pub file_id_low: u64,
    pub file_id_high: u64,
    pub parent_id_low: u64,
    pub parent_id_high: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SnapshotDirectory {
    pub status: DirectoryEnumerationStatus,
    pub entries: Vec<SnapshotDirectoryEntry>,
    pub volume_row_id: i64,
    pub directory_id_low: u64,
    pub directory_id_high: u64,
    pub parent_id_low: u64,
    pub parent_id_high: u64,
}

/// Pooled directory entry storing `(offset, len)` indices into [`PooledSnapshotDirectory::name_chars`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PooledSnapshotEntry {
    pub name_offset: u32,
    pub name_len: u32,
    pub is_directory: bool,
    pub size_bytes: u64,
    pub allocated_size_bytes: u64,
    pub allocated_size_known: bool,
    pub attributes: u32,
    pub creation_time: u64,
    pub last_modified_time: u64,
    pub volume_row_id: i64,
    pub file_id_low: u64,
    pub file_id_high: u64,
    pub parent_id_low: u64,
    pub parent_id_high: u64,
}

/// Engine-side pooled directory representation: zero self-referential lifetimes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PooledSnapshotDirectory {
    pub status: DirectoryEnumerationStatus,
    pub name_chars: Vec<u16>,
    pub entries: Vec<PooledSnapshotEntry>,
    pub volume_row_id: i64,
    pub directory_id_low: u64,
    pub directory_id_high: u64,
    pub parent_id_low: u64,
    pub parent_id_high: u64,
}

impl PooledSnapshotDirectory {
    #[must_use]
    pub fn entry_name(&self, idx: usize) -> Option<&[u16]> {
        let entry = self.entries.get(idx)?;
        let start = entry.name_offset as usize;
        let end = start.checked_add(entry.name_len as usize)?;
        self.name_chars.get(start..end)
    }
}

#[derive(Debug, Default)]
pub struct PooledSnapshotDirectoryBuilder {
    status: DirectoryEnumerationStatus,
    name_chars: Vec<u16>,
    entries: Vec<PooledSnapshotEntry>,
    volume_row_id: i64,
    directory_id_low: u64,
    directory_id_high: u64,
    parent_id_low: u64,
    parent_id_high: u64,
}

impl PooledSnapshotDirectoryBuilder {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_status(&mut self, status: DirectoryEnumerationStatus) {
        self.status = status;
    }

    pub fn set_identity(
        &mut self,
        volume_row_id: i64,
        directory_id_low: u64,
        directory_id_high: u64,
        parent_id_low: u64,
        parent_id_high: u64,
    ) {
        self.volume_row_id = volume_row_id;
        self.directory_id_low = directory_id_low;
        self.directory_id_high = directory_id_high;
        self.parent_id_low = parent_id_low;
        self.parent_id_high = parent_id_high;
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_entry(
        &mut self,
        name: &[u16],
        is_directory: bool,
        size_bytes: u64,
        allocated_size_bytes: u64,
        allocated_size_known: bool,
        attributes: u32,
        creation_time: u64,
        last_modified_time: u64,
        volume_row_id: i64,
        file_id_low: u64,
        file_id_high: u64,
        parent_id_low: u64,
        parent_id_high: u64,
    ) -> bool {
        let Ok(name_offset) = u32::try_from(self.name_chars.len()) else {
            return false;
        };
        let Ok(name_len) = u32::try_from(name.len()) else {
            return false;
        };
        self.name_chars.extend_from_slice(name);
        self.entries.push(PooledSnapshotEntry {
            name_offset,
            name_len,
            is_directory,
            size_bytes,
            allocated_size_bytes,
            allocated_size_known,
            attributes,
            creation_time,
            last_modified_time,
            volume_row_id,
            file_id_low,
            file_id_high,
            parent_id_low,
            parent_id_high,
        });
        true
    }

    #[must_use]
    pub fn build(self) -> PooledSnapshotDirectory {
        PooledSnapshotDirectory {
            status: self.status,
            name_chars: self.name_chars,
            entries: self.entries,
            volume_row_id: self.volume_row_id,
            directory_id_low: self.directory_id_low,
            directory_id_high: self.directory_id_high,
            parent_id_low: self.parent_id_low,
            parent_id_high: self.parent_id_high,
        }
    }
}

/// Fixed byte count per serialized entry before the length-prefixed name:
/// `1 (is_dir) + 8 (size) + 8 (alloc) + 1 (alloc_known) + 4 (attrs) + 7*8 (times/ids) = 78`.
const ENTRY_FIXED_BYTES: usize = 78;
/// Fixed byte count per directory header (after path): `4 (status) + 5*8 (ids) + 4 (entry_count) = 48`.
const DIR_FIXED_BYTES: usize = 48;

fn add_wide_bytes(current: usize, len_units: usize) -> Option<usize> {
    let _ = u32::try_from(len_units).ok()?;
    let byte_len = len_units.checked_mul(2)?;
    current.checked_add(4)?.checked_add(byte_len)
}

fn serialized_size_iter<'a, I>(count: usize, iter: I) -> usize
where
    I: Iterator<
        Item = (
            &'a [u16],
            DirectoryEnumerationStatus,
            usize,
            Box<dyn Iterator<Item = usize> + 'a>,
        ),
    >,
{
    if u32::try_from(count).is_err() {
        return 0;
    }
    let mut total = 4usize;
    for (path, _status, entry_count, entry_name_lens) in iter {
        let Some(next) = add_wide_bytes(total, path.len()) else {
            return 0;
        };
        let Some(next) = next.checked_add(DIR_FIXED_BYTES) else {
            return 0;
        };
        if u32::try_from(entry_count).is_err() {
            return 0;
        }
        total = next;
        for name_len in entry_name_lens {
            let Some(next) = total.checked_add(ENTRY_FIXED_BYTES) else {
                return 0;
            };
            let Some(next) = add_wide_bytes(next, name_len) else {
                return 0;
            };
            total = next;
        }
    }
    total
}

struct SliceWriter<'a> {
    dst: &'a mut [u8],
    offset: usize,
}

impl<'a> SliceWriter<'a> {
    fn write_bytes(&mut self, src: &[u8]) -> bool {
        let Some(end) = self.offset.checked_add(src.len()) else {
            return false;
        };
        let Some(target) = self.dst.get_mut(self.offset..end) else {
            return false;
        };
        target.copy_from_slice(src);
        self.offset = end;
        true
    }

    fn write_u8(&mut self, val: u8) -> bool {
        self.write_bytes(&[val])
    }

    fn write_u32(&mut self, val: u32) -> bool {
        self.write_bytes(&val.to_le_bytes())
    }

    fn write_u64(&mut self, val: u64) -> bool {
        self.write_bytes(&val.to_le_bytes())
    }

    fn write_wide(&mut self, units: &[u16]) -> bool {
        let Ok(len) = u32::try_from(units.len()) else {
            return false;
        };
        if !self.write_u32(len) {
            return false;
        }
        for &u in units {
            if !self.write_bytes(&u.to_le_bytes()) {
                return false;
            }
        }
        true
    }
}

/// Computes the exact serialized byte size for an owning directory map.
/// Returns `0` on overflow/invalid input; a valid empty snapshot is `4` bytes.
#[must_use]
pub fn serialized_snapshot_size(directories: &BTreeMap<Vec<u16>, SnapshotDirectory>) -> usize {
    serialized_size_iter(
        directories.len(),
        directories.iter().map(|(path, dir)| {
            (
                path.as_slice(),
                dir.status,
                dir.entries.len(),
                Box::new(dir.entries.iter().map(|e| e.name.len()))
                    as Box<dyn Iterator<Item = usize> + '_>,
            )
        }),
    )
}

/// Computes the exact serialized byte size for a pooled directory map.
#[must_use]
pub fn serialized_pooled_snapshot_size(
    directories: &BTreeMap<Vec<u16>, PooledSnapshotDirectory>,
) -> usize {
    serialized_size_iter(
        directories.len(),
        directories.iter().map(|(path, dir)| {
            (
                path.as_slice(),
                dir.status,
                dir.entries.len(),
                Box::new(dir.entries.iter().map(|e| e.name_len as usize))
                    as Box<dyn Iterator<Item = usize> + '_>,
            )
        }),
    )
}

/// Computes the exact serialized byte size for a pre-ordered slice of `(path, PooledSnapshotDirectory)`.
#[must_use]
pub fn serialized_pooled_slice_size(directories: &[(&[u16], &PooledSnapshotDirectory)]) -> usize {
    serialized_size_iter(
        directories.len(),
        directories.iter().map(|(path, dir)| {
            (
                *path,
                dir.status,
                dir.entries.len(),
                Box::new(dir.entries.iter().map(|e| e.name_len as usize))
                    as Box<dyn Iterator<Item = usize> + '_>,
            )
        }),
    )
}

/// Two-pass direct serialization into caller-owned storage (owning directories).
#[must_use]
pub fn serialize_snapshot_to(
    directories: &BTreeMap<Vec<u16>, SnapshotDirectory>,
    destination: &mut [u8],
) -> bool {
    let Ok(dir_count) = u32::try_from(directories.len()) else {
        return false;
    };
    let mut w = SliceWriter {
        dst: destination,
        offset: 0,
    };
    if !w.write_u32(dir_count) {
        return false;
    }
    for (path, dir) in directories {
        let Ok(entry_count) = u32::try_from(dir.entries.len()) else {
            return false;
        };
        if !w.write_wide(path)
            || !w.write_u32(dir.status as u32)
            || !w.write_u64(dir.volume_row_id as u64)
            || !w.write_u64(dir.directory_id_low)
            || !w.write_u64(dir.directory_id_high)
            || !w.write_u64(dir.parent_id_low)
            || !w.write_u64(dir.parent_id_high)
            || !w.write_u32(entry_count)
        {
            return false;
        }
        for e in &dir.entries {
            let alloc_bytes = if e.allocated_size_known {
                e.allocated_size_bytes
            } else {
                0
            };
            if !w.write_u8(u8::from(e.is_directory))
                || !w.write_u64(e.size_bytes)
                || !w.write_u64(alloc_bytes)
                || !w.write_u8(u8::from(e.allocated_size_known))
                || !w.write_u32(e.attributes)
                || !w.write_u64(e.creation_time)
                || !w.write_u64(e.last_modified_time)
                || !w.write_u64(e.volume_row_id as u64)
                || !w.write_u64(e.file_id_low)
                || !w.write_u64(e.file_id_high)
                || !w.write_u64(e.parent_id_low)
                || !w.write_u64(e.parent_id_high)
                || !w.write_wide(&e.name)
            {
                return false;
            }
        }
    }
    true
}

/// Two-pass direct serialization into caller-owned storage (pooled directories).
#[must_use]
pub fn serialize_pooled_snapshot_to(
    directories: &BTreeMap<Vec<u16>, PooledSnapshotDirectory>,
    destination: &mut [u8],
) -> bool {
    let refs: Vec<(&[u16], &PooledSnapshotDirectory)> =
        directories.iter().map(|(k, v)| (k.as_slice(), v)).collect();
    serialize_pooled_slice_to(&refs, destination)
}

/// Two-pass direct serialization into caller-owned storage from a pre-ordered slice.
#[must_use]
pub fn serialize_pooled_slice_to(
    directories: &[(&[u16], &PooledSnapshotDirectory)],
    destination: &mut [u8],
) -> bool {
    let Ok(dir_count) = u32::try_from(directories.len()) else {
        return false;
    };
    let mut w = SliceWriter {
        dst: destination,
        offset: 0,
    };
    if !w.write_u32(dir_count) {
        return false;
    }
    for (path, dir) in directories {
        let Ok(entry_count) = u32::try_from(dir.entries.len()) else {
            return false;
        };
        if !w.write_wide(path)
            || !w.write_u32(dir.status as u32)
            || !w.write_u64(dir.volume_row_id as u64)
            || !w.write_u64(dir.directory_id_low)
            || !w.write_u64(dir.directory_id_high)
            || !w.write_u64(dir.parent_id_low)
            || !w.write_u64(dir.parent_id_high)
            || !w.write_u32(entry_count)
        {
            return false;
        }
        for (idx, e) in dir.entries.iter().enumerate() {
            let Some(name) = dir.entry_name(idx) else {
                return false;
            };
            let alloc_bytes = if e.allocated_size_known {
                e.allocated_size_bytes
            } else {
                0
            };
            if !w.write_u8(u8::from(e.is_directory))
                || !w.write_u64(e.size_bytes)
                || !w.write_u64(alloc_bytes)
                || !w.write_u8(u8::from(e.allocated_size_known))
                || !w.write_u32(e.attributes)
                || !w.write_u64(e.creation_time)
                || !w.write_u64(e.last_modified_time)
                || !w.write_u64(e.volume_row_id as u64)
                || !w.write_u64(e.file_id_low)
                || !w.write_u64(e.file_id_high)
                || !w.write_u64(e.parent_id_low)
                || !w.write_u64(e.parent_id_high)
                || !w.write_wide(name)
            {
                return false;
            }
        }
    }
    true
}

#[must_use]
pub fn serialize_snapshot(directories: &BTreeMap<Vec<u16>, SnapshotDirectory>) -> Option<Vec<u8>> {
    let size = serialized_snapshot_size(directories);
    if size == 0 {
        return None;
    }
    let mut buf = vec![0u8; size];
    if !serialize_snapshot_to(directories, &mut buf) {
        return None;
    }
    Some(buf)
}

#[must_use]
pub fn serialize_pooled_snapshot(
    directories: &BTreeMap<Vec<u16>, PooledSnapshotDirectory>,
) -> Option<Vec<u8>> {
    let size = serialized_pooled_snapshot_size(directories);
    if size == 0 {
        return None;
    }
    let mut buf = vec![0u8; size];
    if !serialize_pooled_snapshot_to(directories, &mut buf) {
        return None;
    }
    Some(buf)
}

struct SliceReader<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> SliceReader<'a> {
    fn remaining(&self) -> usize {
        self.data.len() - self.offset
    }

    fn read_u8(&mut self) -> Option<u8> {
        let &b = self.data.get(self.offset)?;
        self.offset += 1;
        Some(b)
    }

    fn read_u32(&mut self) -> Option<u32> {
        let end = self.offset.checked_add(4)?;
        let arr: [u8; 4] = self.data.get(self.offset..end)?.try_into().ok()?;
        self.offset = end;
        Some(u32::from_le_bytes(arr))
    }

    fn read_u64(&mut self) -> Option<u64> {
        let end = self.offset.checked_add(8)?;
        let arr: [u8; 8] = self.data.get(self.offset..end)?.try_into().ok()?;
        self.offset = end;
        Some(u64::from_le_bytes(arr))
    }

    fn read_wide(&mut self) -> Option<Vec<u16>> {
        let len_chars = self.read_u32()? as usize;
        if len_chars > self.remaining() / 2 {
            return None;
        }
        let byte_len = len_chars.checked_mul(2)?;
        let end = self.offset.checked_add(byte_len)?;
        let slice = self.data.get(self.offset..end)?;
        let mut out = Vec::with_capacity(len_chars);
        for &chunk in slice.as_chunks::<2>().0 {
            out.push(u16::from_le_bytes(chunk));
        }
        self.offset = end;
        Some(out)
    }
}

/// Fail-closed parser for serialized v3 snapshot payloads.
#[must_use]
pub fn parse_snapshot(data: &[u8]) -> Option<BTreeMap<Vec<u16>, SnapshotDirectory>> {
    let mut reader = SliceReader { data, offset: 0 };
    let dir_count = reader.read_u32()?;

    let mut result = BTreeMap::new();
    for _ in 0..dir_count {
        let path = reader.read_wide()?;
        let status_raw = reader.read_u32()?;
        let status = DirectoryEnumerationStatus::from_u32(status_raw)?;
        let volume_row_id = reader.read_u64()? as i64;
        let directory_id_low = reader.read_u64()?;
        let directory_id_high = reader.read_u64()?;
        let parent_id_low = reader.read_u64()?;
        let parent_id_high = reader.read_u64()?;
        let entry_count = reader.read_u32()?;

        // Every entry takes at least 78 fixed bytes + 4-byte name length prefix (82B).
        let min_bytes_per_entry = (ENTRY_FIXED_BYTES + 4) as u64;
        if (entry_count as u64).checked_mul(min_bytes_per_entry)? > reader.remaining() as u64 {
            return None;
        }

        let mut entries = Vec::new();
        entries.try_reserve_exact(entry_count as usize).ok()?;
        for _ in 0..entry_count {
            let is_dir_byte = reader.read_u8()?;
            let size_bytes = reader.read_u64()?;
            let allocated_size_bytes = reader.read_u64()?;
            let alloc_known_byte = reader.read_u8()?;
            let attributes = reader.read_u32()?;
            let creation_time = reader.read_u64()?;
            let last_modified_time = reader.read_u64()?;
            let entry_volume_row_id = reader.read_u64()? as i64;
            let file_id_low = reader.read_u64()?;
            let file_id_high = reader.read_u64()?;
            let entry_parent_id_low = reader.read_u64()?;
            let entry_parent_id_high = reader.read_u64()?;
            let name = reader.read_wide()?;

            if is_dir_byte > 1 || alloc_known_byte > 1 {
                return None;
            }
            if alloc_known_byte == 0 && allocated_size_bytes != 0 {
                return None;
            }

            entries.push(SnapshotDirectoryEntry {
                name,
                is_directory: is_dir_byte != 0,
                size_bytes,
                allocated_size_bytes,
                allocated_size_known: alloc_known_byte != 0,
                attributes,
                creation_time,
                last_modified_time,
                volume_row_id: entry_volume_row_id,
                file_id_low,
                file_id_high,
                parent_id_low: entry_parent_id_low,
                parent_id_high: entry_parent_id_high,
            });
        }

        let dir = SnapshotDirectory {
            status,
            entries,
            volume_row_id,
            directory_id_low,
            directory_id_high,
            parent_id_low,
            parent_id_high,
        };
        if result.insert(path, dir).is_some() {
            return None;
        }
    }

    if reader.offset != data.len() {
        return None;
    }

    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owning_and_pooled_byte_identical_and_two_pass() {
        assert_eq!(SnapshotSharedHeader::WIRE_SIZE, 24);
        assert_eq!(SnapshotSharedHeader::GENERATION_OFFSET, 8);
        assert!(is_snapshot_format_compatible(K_SNAPSHOT_FORMAT_VERSION));
        assert!(!is_snapshot_format_compatible(2));

        let path: Vec<u16> = r"C:\Proj".encode_utf16().collect();
        let e1_name: Vec<u16> = "readme.md".encode_utf16().collect();
        let e2_name: Vec<u16> = "sub".encode_utf16().collect();

        let mut owning = BTreeMap::new();
        owning.insert(
            path.clone(),
            SnapshotDirectory {
                status: DirectoryEnumerationStatus::Success,
                volume_row_id: 3,
                directory_id_low: 500,
                entries: vec![
                    SnapshotDirectoryEntry {
                        name: e1_name.clone(),
                        is_directory: false,
                        size_bytes: 1024,
                        allocated_size_bytes: 4096,
                        allocated_size_known: true,
                        attributes: 0x20,
                        volume_row_id: 3,
                        file_id_low: 501,
                        parent_id_low: 500,
                        ..Default::default()
                    },
                    SnapshotDirectoryEntry {
                        name: e2_name.clone(),
                        is_directory: true,
                        allocated_size_known: false,
                        volume_row_id: 3,
                        file_id_low: 502,
                        parent_id_low: 500,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
        );

        let mut builder = PooledSnapshotDirectoryBuilder::new();
        builder.set_status(DirectoryEnumerationStatus::Success);
        builder.set_identity(3, 500, 0, 0, 0);
        assert!(builder.add_entry(
            &e1_name, false, 1024, 4096, true, 0x20, 0, 0, 3, 501, 0, 500, 0,
        ));
        assert!(builder.add_entry(&e2_name, true, 0, 0, false, 0, 0, 0, 3, 502, 0, 500, 0,));
        let built = builder.build();
        let cloned = built.clone();
        assert_eq!(cloned.entry_name(0), Some(e1_name.as_slice()));
        assert_eq!(cloned.entry_name(1), Some(e2_name.as_slice()));

        let mut pooled = BTreeMap::new();
        pooled.insert(path.clone(), cloned);

        let owning_bytes = serialize_snapshot(&owning).unwrap();
        let pooled_bytes = serialize_pooled_snapshot(&pooled).unwrap();
        assert_eq!(owning_bytes, pooled_bytes);

        let exact = serialized_pooled_snapshot_size(&pooled);
        assert_eq!(exact, pooled_bytes.len());
        let mut dest = vec![0u8; exact];
        assert!(!serialize_pooled_snapshot_to(
            &pooled,
            &mut dest[..exact - 1]
        ));
        assert!(serialize_pooled_snapshot_to(&pooled, &mut dest));
        assert_eq!(dest, owning_bytes);

        let parsed = parse_snapshot(&dest).unwrap();
        assert_eq!(parsed.len(), 1);
        let dir = parsed.get(&path).unwrap();
        assert_eq!(dir.entries.len(), 2);
        assert_eq!(dir.entries[0].name, e1_name);
        assert!(dir.entries[0].allocated_size_known);
        assert_eq!(dir.entries[0].allocated_size_bytes, 4096);
        assert_eq!(dir.entries[1].name, e2_name);
        assert!(!dir.entries[1].allocated_size_known);

        assert!(parse_snapshot(&dest[..dest.len() - 1]).is_none());
        let mut trailing = dest.clone();
        trailing.push(0xFF);
        assert!(parse_snapshot(&trailing).is_none());

        let empty: BTreeMap<Vec<u16>, SnapshotDirectory> = BTreeMap::new();
        assert_eq!(serialized_snapshot_size(&empty), 4);
        let empty_bytes = serialize_snapshot(&empty).unwrap();
        assert!(parse_snapshot(&empty_bytes).unwrap().is_empty());
    }
}
