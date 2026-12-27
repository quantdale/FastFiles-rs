//! Atomic binary disk cache (`fastfiles.ffidx`) for [`CompactSearchIndex`].
//!
//! Enables ~30–80 ms cold-start search readiness across 1M+ entries without waiting for
//! SQLite `PRAGMA quick_check` or row-by-row projection rebuilds. Every load validates
//! magic, format version, bounds, and a 64-bit FNV-1a integrity checksum over the payload.

use std::fs;
use std::io::{self, Write};
use std::path::Path;

use crate::compact_index::{
    CompactRecord, CompactSearchIndex, CompactVolumeInfo, CsrExtensionIndex, CsrTrigramIndex,
};
use crate::identity::{VolumeKey, VolumeRowId};

const K_CACHE_MAGIC: &[u8; 8] = b"FFIDX002";
const K_CACHE_VERSION: u32 = 2;
const K_HEADER_BYTES: usize = 64;
const K_RECORD_WIRE_BYTES: usize = 72;

/// Fast 64-bit word-at-a-time integrity hash (~8x faster than byte-at-a-time FNV-1a).
#[inline]
fn fast_checksum_64(bytes: &[u8]) -> u64 {
    let mut h1 = 0x9e37_79b9_7f4a_7c15u64 ^ (bytes.len() as u64);
    let mut h2 = 0xcbf2_9ce4_8422_2325u64;
    let (chunks, rem) = bytes.as_chunks::<8>();
    for &c in chunks {
        let w = u64::from_le_bytes(c);
        h1 = (h1 ^ w).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h2 = h2.rotate_left(27).wrapping_add(w);
    }
    for &b in rem {
        h1 = (h1 ^ u64::from(b)).wrapping_mul(0x94d0_49bb_1331_11eb);
    }
    h1 ^ h2.rotate_right(19)
}

/// Atomically writes `index` to `path` via sibling `.tmp` file + rename.
pub fn save_compact_cache(path: &Path, index: &CompactSearchIndex) -> io::Result<()> {
    let estimated_bytes = K_HEADER_BYTES
        + index.volumes.len() * 48
        + index.records.len() * K_RECORD_WIRE_BYTES
        + index.names_utf8.len()
        + index.names_folded.len()
        + (index.child_offsets.len() + index.child_values.len()) * 4
        + index.trigrams.keys.len() * 8
        + (index.trigrams.offsets.len() + index.trigrams.values.len()) * 4
        + index.trigrams.pruned_keys.len() * 8
        + index.trigrams.exceptional.len() * 4
        + index.extensions.ext_names.len() * 12
        + (index.extensions.offsets.len() + index.extensions.values.len()) * 4;

    let mut payload = Vec::with_capacity(estimated_bytes.saturating_sub(K_HEADER_BYTES));

    // Section 1: Volumes
    push_u32(&mut payload, index.volumes.len() as u32);
    for v in &index.volumes {
        push_i64(&mut payload, v.row_id.0);
        payload.extend_from_slice(&v.key.volume_guid);
        push_u32(&mut payload, v.key.serial_number);
        push_u32(&mut payload, v.root_idx);
        payload.push(u8::from(v.available));
        let p_bytes = v.prefix.as_bytes();
        push_u16(&mut payload, p_bytes.len().min(u16::MAX as usize) as u16);
        payload.extend_from_slice(&p_bytes[..p_bytes.len().min(u16::MAX as usize)]);
    }

    // Section 2: CompactRecords (72 bytes each)
    push_u32(&mut payload, index.records.len() as u32);
    for r in &index.records {
        push_u16(&mut payload, r.volume_idx);
        push_u16(&mut payload, r.ext_id);
        push_u16(&mut payload, r.name_len);
        push_u16(&mut payload, r.flags);
        push_u32(&mut payload, r.name_offset);
        push_u32(&mut payload, r.parent_idx);
        push_u64(&mut payload, r.frn_low);
        push_u64(&mut payload, r.frn_high);
        push_u64(&mut payload, r.size_bytes);
        push_u64(&mut payload, r.allocated_size_bytes);
        push_u64(&mut payload, r.modified_time);
        push_u64(&mut payload, r.created_time);
        push_u64(&mut payload, r.char_mask);
    }

    // Section 3: Name arena (original UTF-8 only; `names_folded` is reconstructed in ~8ms on load)
    push_u64(&mut payload, index.names_utf8.len() as u64);
    payload.extend_from_slice(&index.names_utf8);

    // Section 4: CSR Children
    push_u32_slice(&mut payload, &index.child_offsets);
    push_u32_slice(&mut payload, &index.child_values);

    // Section 5: CSR Trigrams
    push_u64_slice(&mut payload, &index.trigrams.keys);
    push_u32_slice(&mut payload, &index.trigrams.offsets);
    push_u32_slice(&mut payload, &index.trigrams.values);
    push_u64_slice(&mut payload, &index.trigrams.pruned_keys);
    push_u32_slice(&mut payload, &index.trigrams.exceptional);

    // Section 6: CSR Extensions
    push_u32(&mut payload, index.extensions.ext_names.len() as u32);
    for ext in &index.extensions.ext_names {
        let b = ext.as_bytes();
        push_u16(&mut payload, b.len().min(u16::MAX as usize) as u16);
        payload.extend_from_slice(&b[..b.len().min(u16::MAX as usize)]);
    }
    push_u32_slice(&mut payload, &index.extensions.offsets);
    push_u32_slice(&mut payload, &index.extensions.values);

    let checksum = fast_checksum_64(&payload);

    let mut header = [0u8; K_HEADER_BYTES];
    header[0..8].copy_from_slice(K_CACHE_MAGIC);
    header[8..12].copy_from_slice(&K_CACHE_VERSION.to_le_bytes());
    header[12..16].copy_from_slice(&(index.records.len() as u32).to_le_bytes());
    header[16..24].copy_from_slice(&index.source_db_size.to_le_bytes());
    header[24..32].copy_from_slice(&(payload.len() as u64).to_le_bytes());
    header[32..40].copy_from_slice(&checksum.to_le_bytes());

    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp_path = path.with_extension(format!("ffidx.tmp.{}", std::process::id()));
    {
        let mut file = fs::File::create(&tmp_path)?;
        file.write_all(&header)?;
        file.write_all(&payload)?;
        file.flush()?;
    }
    // Atomic replace on Windows (remove target first if rename fails due to existing file).
    if fs::rename(&tmp_path, path).is_err() {
        let _ = fs::remove_file(path);
        fs::rename(&tmp_path, path)?;
    }
    Ok(())
}

/// Loads and validates a [`CompactSearchIndex`] from `path`.
/// Returns `None` on missing, truncated, incompatible, or checksum-mismatched cache files.
pub fn load_compact_cache(path: &Path) -> Option<CompactSearchIndex> {
    let data = fs::read(path).ok()?;
    if data.len() < K_HEADER_BYTES {
        return None;
    }
    if &data[0..8] != K_CACHE_MAGIC {
        return None;
    }
    let version = u32::from_le_bytes(data[8..12].try_into().ok()?);
    if version != K_CACHE_VERSION {
        return None;
    }
    let source_db_size = u64::from_le_bytes(data[16..24].try_into().ok()?);
    let payload_len = usize::try_from(u64::from_le_bytes(data[24..32].try_into().ok()?)).ok()?;
    let expected_checksum = u64::from_le_bytes(data[32..40].try_into().ok()?);
    if data.len() != K_HEADER_BYTES.checked_add(payload_len)? {
        return None;
    }
    let payload = &data[K_HEADER_BYTES..];
    if fast_checksum_64(payload) != expected_checksum {
        return None;
    }

    let mut cur = Reader::new(payload);

    // Section 1: Volumes
    let vol_count = cur.read_u32()? as usize;
    if vol_count > 1024 {
        return None;
    }
    let mut volumes = Vec::with_capacity(vol_count);
    for _ in 0..vol_count {
        let row_id = VolumeRowId(cur.read_i64()?);
        let guid_slice = cur.read_bytes(16)?;
        let mut guid = [0u8; 16];
        guid.copy_from_slice(guid_slice);
        let serial = cur.read_u32()?;
        let root_idx = cur.read_u32()?;
        let available = cur.read_u8()? != 0;
        let plen = cur.read_u16()? as usize;
        let pbytes = cur.read_bytes(plen)?;
        let prefix = std::str::from_utf8(pbytes).ok()?.to_owned();
        volumes.push(CompactVolumeInfo {
            row_id,
            key: VolumeKey::new(guid, serial),
            prefix,
            root_idx,
            available,
        });
    }

    // Section 2: CompactRecords
    let rec_count = cur.read_u32()? as usize;
    let rec_bytes_needed = rec_count.checked_mul(K_RECORD_WIRE_BYTES)?;
    if cur.remaining() < rec_bytes_needed {
        return None;
    }
    let mut records = Vec::with_capacity(rec_count);
    for _ in 0..rec_count {
        records.push(CompactRecord {
            volume_idx: cur.read_u16()?,
            ext_id: cur.read_u16()?,
            name_len: cur.read_u16()?,
            flags: cur.read_u16()?,
            name_offset: cur.read_u32()?,
            parent_idx: cur.read_u32()?,
            frn_low: cur.read_u64()?,
            frn_high: cur.read_u64()?,
            size_bytes: cur.read_u64()?,
            allocated_size_bytes: cur.read_u64()?,
            modified_time: cur.read_u64()?,
            created_time: cur.read_u64()?,
            char_mask: cur.read_u64()?,
        });
    }

    // Section 3: Name arena (`names_folded` rebuilt in a single cache-linear pass)
    let names_utf8_len = usize::try_from(cur.read_u64()?).ok()?;
    let names_utf8 = cur.read_bytes(names_utf8_len)?.to_vec();
    let names_folded: Vec<u8> = names_utf8
        .iter()
        .map(|&b| if b.is_ascii_uppercase() { b + 0x20 } else { b })
        .collect();

    // Section 4: CSR Children
    let child_offsets = cur.read_u32_vec()?;
    let child_values = cur.read_u32_vec()?;
    if child_offsets.len() != rec_count + 1 {
        return None;
    }

    // Section 5: CSR Trigrams
    let tri_keys = cur.read_u64_vec()?;
    let tri_offsets = cur.read_u32_vec()?;
    let tri_values = cur.read_u32_vec()?;
    let pruned_keys = cur.read_u64_vec()?;
    let exceptional = cur.read_u32_vec()?;
    if tri_offsets.len() != tri_keys.len() + 1 {
        return None;
    }

    // Section 6: CSR Extensions
    let ext_count = cur.read_u32()? as usize;
    if ext_count > u16::MAX as usize {
        return None;
    }
    let mut ext_names = Vec::with_capacity(ext_count);
    for _ in 0..ext_count {
        let len = cur.read_u16()? as usize;
        let b = cur.read_bytes(len)?;
        ext_names.push(std::str::from_utf8(b).ok()?.to_owned());
    }
    let ext_offsets = cur.read_u32_vec()?;
    let ext_values = cur.read_u32_vec()?;
    if ext_offsets.len() != ext_names.len() + 1 {
        return None;
    }

    if cur.remaining() != 0 {
        return None;
    }

    Some(CompactSearchIndex {
        source_db_size,
        built_epoch: 0,
        volumes,
        records,
        names_utf8,
        names_folded,
        child_offsets,
        child_values,
        trigrams: CsrTrigramIndex {
            keys: tri_keys,
            offsets: tri_offsets,
            values: tri_values,
            pruned_keys,
            exceptional,
        },
        extensions: CsrExtensionIndex {
            ext_names,
            offsets: ext_offsets,
            values: ext_values,
        },
    })
}

#[inline]
fn push_u16(buf: &mut Vec<u8>, v: u16) {
    buf.extend_from_slice(&v.to_le_bytes());
}

#[inline]
fn push_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

#[inline]
fn push_u64(buf: &mut Vec<u8>, v: u64) {
    buf.extend_from_slice(&v.to_le_bytes());
}

#[inline]
fn push_i64(buf: &mut Vec<u8>, v: i64) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn push_u32_slice(buf: &mut Vec<u8>, slice: &[u32]) {
    push_u32(buf, slice.len() as u32);
    buf.reserve(slice.len().saturating_mul(4));
    for &v in slice {
        buf.extend_from_slice(&v.to_le_bytes());
    }
}

fn push_u64_slice(buf: &mut Vec<u8>, slice: &[u64]) {
    push_u32(buf, slice.len() as u32);
    buf.reserve(slice.len().saturating_mul(8));
    for &v in slice {
        buf.extend_from_slice(&v.to_le_bytes());
    }
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    #[inline]
    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    #[inline]
    fn read_bytes(&mut self, len: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(len)?;
        let slice = self.data.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }

    #[inline]
    fn read_u8(&mut self) -> Option<u8> {
        Some(self.read_bytes(1)?[0])
    }

    #[inline]
    fn read_u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.read_bytes(2)?.try_into().ok()?))
    }

    #[inline]
    fn read_u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.read_bytes(4)?.try_into().ok()?))
    }

    #[inline]
    fn read_u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.read_bytes(8)?.try_into().ok()?))
    }

    #[inline]
    fn read_i64(&mut self) -> Option<i64> {
        Some(i64::from_le_bytes(self.read_bytes(8)?.try_into().ok()?))
    }

    fn read_u32_vec(&mut self) -> Option<Vec<u32>> {
        let len = self.read_u32()? as usize;
        let bytes = self.read_bytes(len.checked_mul(4)?)?;
        let mut out = Vec::with_capacity(len);
        for &chunk in bytes.as_chunks::<4>().0 {
            out.push(u32::from_le_bytes(chunk));
        }
        Some(out)
    }

    fn read_u64_vec(&mut self) -> Option<Vec<u64>> {
        let len = self.read_u32()? as usize;
        let bytes = self.read_bytes(len.checked_mul(8)?)?;
        let mut out = Vec::with_capacity(len);
        for &chunk in bytes.as_chunks::<8>().0 {
            out.push(u64::from_le_bytes(chunk));
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entry_record::EntryRecord;
    use crate::projection::Projection;
    use tempfile::TempDir;

    #[test]
    fn compact_cache_round_trip_and_corruption_rejection() {
        let tmp = TempDir::new().expect("tempdir");
        let cache_path = tmp.path().join("fastfiles.ffidx");

        let mut proj = Projection::new();
        let vol = VolumeRowId(1);
        let key = VolumeKey::new([3u8; 16], 99);
        proj.upsert(
            vol,
            &EntryRecord {
                id: crate::identity::FileId::from_ntfs(5),
                parent_id: crate::identity::FileId::from_ntfs(5),
                name: "C:".encode_utf16().collect(),
                attributes: 0x10,
                ..Default::default()
            },
        );
        proj.upsert(
            vol,
            &EntryRecord {
                id: crate::identity::FileId::from_ntfs(10),
                parent_id: crate::identity::FileId::from_ntfs(5),
                name: "FastFiles.exe".encode_utf16().collect(),
                size_bytes: 4_000_000,
                allocated_size_bytes: 4_001_792,
                allocated_size_known: true,
                attributes: 0x20,
                ..Default::default()
            },
        );

        let idx = CompactSearchIndex::build_from_projection(
            &proj,
            &[(vol, key, "C:".to_owned(), true)],
            232_000_000,
            1,
        );
        save_compact_cache(&cache_path, &idx).expect("save cache");

        let loaded = load_compact_cache(&cache_path).expect("load cache");
        assert_eq!(loaded.record_count(), 2);
        assert_eq!(loaded.source_db_size, 232_000_000);
        assert_eq!(loaded.records, idx.records);
        assert_eq!(loaded.names_utf8, idx.names_utf8);
        assert_eq!(loaded.trigrams.keys, idx.trigrams.keys);
        assert_eq!(loaded.extensions.ext_names, idx.extensions.ext_names);

        // Flip 1 byte in payload -> checksum must reject cleanly.
        let mut raw = fs::read(&cache_path).expect("read raw");
        let last = raw.len() - 1;
        raw[last] ^= 0xFF;
        fs::write(&cache_path, &raw).expect("write corrupted");
        assert!(load_compact_cache(&cache_path).is_none());
    }
}
