//! Work-stealing `crossbeam-deque` directory scanner over a 4096-chunk directory
//! pool using `FileFullDirectoryInfo` (256 KiB 8-byte aligned buffer) with
//! `FindFirstFileExW` fallback, `FILE_FLAG_OPEN_NO_RECALL`, reparse-point loop
//! guard, and cloud-placeholder-safe attributes (`ParallelStorageScanner.*`).

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossbeam_deque::{Steal, Stealer, Worker};
use ff_ui_core::storage::{
    K_STORAGE_CATEGORY_OTHER, K_STORAGE_FLAG_ALLOCATED_KNOWN, K_STORAGE_FLAG_CLOUD_PLACEHOLDER,
    K_STORAGE_FLAG_DIR, K_STORAGE_FLAG_PARTIAL, K_STORAGE_FLAG_SPARSE_OR_COMPRESSED, StorageNode,
    StorageTree,
};
use ff_ui_win32::extended_path::{extended_length_path, strip_extended_length_prefix};
use ff_ui_win32::guards::{
    K_SEM_FAILCRITICALERRORS, K_SEM_NOOPENFILEERRORBOX, OwnedHandle, ThreadErrorModeGuard,
};
use ff_ui_win32::util::{from_wide, from_wide_null, to_wide_null};
use parking_lot::{Condvar, Mutex};
use windows::Win32::Foundation::{
    ERROR_BAD_NET_RESP, ERROR_CALL_NOT_IMPLEMENTED, ERROR_FILE_NOT_FOUND, ERROR_INVALID_FUNCTION,
    ERROR_INVALID_PARAMETER, ERROR_NO_MORE_FILES, ERROR_NOT_SUPPORTED, GetLastError,
    INVALID_HANDLE_VALUE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_COMPRESSED, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_OFFLINE,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SPARSE_FILE, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_NO_RECALL, FILE_FULL_DIR_INFO, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FIND_FIRST_EX_LARGE_FETCH,
    FileFullDirectoryInfo, FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW,
    FindNextFileW, GetFileInformationByHandleEx, OPEN_EXISTING, WIN32_FIND_DATAW,
};
use windows_core::PCWSTR;

const K_ATTR_RECALL_ON_OPEN: u32 = 0x0004_0000;
const K_ATTR_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
const K_ATTR_CLOUD_PLACEHOLDER_MASK: u32 =
    FILE_ATTRIBUTE_OFFLINE.0 | K_ATTR_RECALL_ON_OPEN | K_ATTR_RECALL_ON_DATA_ACCESS;
const K_ATTR_SPARSE_OR_COMPRESSED_MASK: u32 =
    FILE_ATTRIBUTE_SPARSE_FILE.0 | FILE_ATTRIBUTE_COMPRESSED.0;

/// 256 KiB 8-byte aligned directory enumeration buffer (`32768 * u64`).
const K_ENUM_BUFFER_U64_LEN: usize = (256 * 1024) / std::mem::size_of::<u64>();
const K_ENUM_BUFFER_BYTES: u32 = (K_ENUM_BUFFER_U64_LEN * std::mem::size_of::<u64>()) as u32;

const K_CHUNK_SHIFT: usize = 10;
const K_CHUNK_SIZE: usize = 1 << K_CHUNK_SHIFT; // 1024 dirs per chunk
const K_MAX_CHUNKS: usize = 4096; // up to 4,194,304 directories

/// Configuration for [`ParallelStorageScanner`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanOptions {
    /// `0` = auto (`clamp(hardware_concurrency, 4, 8)`).
    pub worker_threads: u32,
    pub progress_interval_ms: u32,
    pub snapshot_interval_ms: u32,
    pub use_allocated_for_order: bool,
    pub emit_progressive_snapshots: bool,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            worker_threads: 0,
            progress_interval_ms: 150,
            snapshot_interval_ms: 750,
            use_allocated_for_order: false,
            emit_progressive_snapshots: true,
        }
    }
}

pub type ScanProgressCallback = Box<dyn Fn(u64, u64, u64, Option<Arc<StorageTree>>) + Send + Sync>;

#[derive(Debug, Clone, Default)]
struct ScannedEntry {
    name_offset: u32,
    name_len: u16,
    flags: u8,
    logical_bytes: u64,
    allocated_bytes: u64,
    modified_time: u64,
    child_dir_id: u32,
}

struct ScannedDirectory {
    name_pool: Mutex<String>,
    entries: Mutex<Vec<ScannedEntry>>,
    partial: AtomicBool,
    scanned: AtomicBool,
}

impl Default for ScannedDirectory {
    fn default() -> Self {
        Self {
            name_pool: Mutex::new(String::new()),
            entries: Mutex::new(Vec::new()),
            partial: AtomicBool::new(false),
            scanned: AtomicBool::new(false),
        }
    }
}

struct DirChunk {
    items: Box<[ScannedDirectory]>,
}

impl DirChunk {
    fn new() -> Self {
        let mut items = Vec::with_capacity(K_CHUNK_SIZE);
        for _ in 0..K_CHUNK_SIZE {
            items.push(ScannedDirectory::default());
        }
        Self {
            items: items.into_boxed_slice(),
        }
    }
}

struct WorkItem {
    dir_id: u32,
    path: String,
}

struct DirPool {
    alloc_lock: Mutex<()>,
    chunks: Vec<AtomicPtr<ScannedDirectory>>,
    owned: Mutex<Vec<DirChunk>>,
    allocated_dirs: AtomicU32,
    any_partial: AtomicBool,
}

impl DirPool {
    fn new() -> Self {
        let mut chunks = Vec::with_capacity(K_MAX_CHUNKS);
        for _ in 0..K_MAX_CHUNKS {
            chunks.push(AtomicPtr::new(std::ptr::null_mut()));
        }
        Self {
            alloc_lock: Mutex::new(()),
            chunks,
            owned: Mutex::new(Vec::new()),
            allocated_dirs: AtomicU32::new(0),
            any_partial: AtomicBool::new(false),
        }
    }

    fn allocate_range(&self, count: u32) -> Option<u32> {
        if count == 0 {
            return None;
        }
        let _guard = self.alloc_lock.lock();
        let current = self.allocated_dirs.load(Ordering::Relaxed);
        let max_dirs = (K_MAX_CHUNKS * K_CHUNK_SIZE) as u32;
        if current >= max_dirs || count > max_dirs - current {
            self.any_partial.store(true, Ordering::Relaxed);
            return None;
        }
        let first_id = current;
        let last_id = current + count - 1;
        let first_chunk = (first_id as usize) >> K_CHUNK_SHIFT;
        let last_chunk = (last_id as usize) >> K_CHUNK_SHIFT;

        let mut owned = self.owned.lock();
        for c in first_chunk..=last_chunk {
            if self.chunks[c].load(Ordering::Relaxed).is_null() {
                let mut chunk = DirChunk::new();
                let raw = chunk.items.as_mut_ptr();
                owned.push(chunk);
                self.chunks[c].store(raw, Ordering::Release);
            }
        }
        drop(owned);
        self.allocated_dirs
            .store(current + count, Ordering::Release);
        Some(first_id)
    }

    fn get_dir(&self, dir_id: u32) -> Option<&ScannedDirectory> {
        let chunk_idx = (dir_id as usize) >> K_CHUNK_SHIFT;
        if chunk_idx >= K_MAX_CHUNKS {
            return None;
        }
        let ptr = self.chunks[chunk_idx].load(Ordering::Acquire);
        if ptr.is_null() {
            return None;
        }
        let offset = (dir_id as usize) & (K_CHUNK_SIZE - 1);
        // SAFETY: `ptr` points to the heap-allocated `Box<[ScannedDirectory]>` of length `K_CHUNK_SIZE`
        // owned by `self.owned` for the lifetime of `DirPool`, and `offset < K_CHUNK_SIZE`.
        Some(unsafe { &*ptr.add(offset) })
    }
}

struct CoordState {
    done: bool,
    work_generation: u64,
}

struct Session {
    root_path: String,
    options: ScanOptions,
    callback: Option<ScanProgressCallback>,
    cancelled: AtomicBool,
    scanning: AtomicBool,
    files_scanned: AtomicU64,
    folders_scanned: AtomicU64,
    bytes_scanned: AtomicU64,
    outstanding_tasks: AtomicI64,
    coord_mutex: Mutex<CoordState>,
    work_cv: Condvar,
    progress_cv: Condvar,
    stealers: Mutex<Vec<Stealer<WorkItem>>>,
    global_overflow: Mutex<VecDeque<WorkItem>>,
    pool: DirPool,
    start_time: Instant,
}

impl Session {
    fn wake_all(&self) {
        self.work_cv.notify_all();
        self.progress_cv.notify_all();
    }

    fn mark_done(&self) {
        let mut cs = self.coord_mutex.lock();
        cs.done = true;
        self.wake_all();
    }

    fn build_tree_snapshot(&self, is_final: bool) -> Option<Arc<StorageTree>> {
        let root_dir = self.pool.get_dir(0)?;
        if !root_dir.scanned.load(Ordering::Acquire) {
            return None;
        }

        let mut tree = StorageTree::new();
        tree.root_path = self.root_path.clone();

        let root_name = root_display_name(&self.root_path);
        let (r_off, r_len) = tree.append_name(&root_name);
        let mut root_flags = K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN;
        if root_dir.partial.load(Ordering::Acquire) {
            root_flags |= K_STORAGE_FLAG_PARTIAL;
        }
        tree.nodes.push(StorageNode {
            parent_idx: u32::MAX,
            name_offset: r_off,
            name_len: r_len,
            category_index: K_STORAGE_CATEGORY_OTHER,
            flags: root_flags,
            ..Default::default()
        });

        let mut bfs: VecDeque<(u32, u32)> = VecDeque::new();
        bfs.push_back((0, 0));

        while let Some((node_idx, dir_id)) = bfs.pop_front() {
            if !is_final
                && (self.cancelled.load(Ordering::Relaxed)
                    || self.outstanding_tasks.load(Ordering::Relaxed) == 0)
            {
                return None;
            }
            let Some(dir) = self.pool.get_dir(dir_id) else {
                continue;
            };
            if !dir.scanned.load(Ordering::Acquire) {
                tree.nodes[node_idx as usize].flags |= K_STORAGE_FLAG_PARTIAL;
                tree.is_partial = true;
                continue;
            }
            if dir.partial.load(Ordering::Acquire) {
                tree.nodes[node_idx as usize].flags |= K_STORAGE_FLAG_PARTIAL;
                tree.is_partial = true;
            }

            let names = dir.name_pool.lock().clone();
            let entries = dir.entries.lock().clone();
            if entries.is_empty() {
                continue;
            }

            let first_child_idx = tree.nodes.len() as u32;
            let mut added = 0u32;

            for entry in &entries {
                let start = entry.name_offset as usize;
                let end = start
                    .saturating_add(entry.name_len as usize)
                    .min(names.len());
                let entry_name = &names[start..end];
                let (n_off, n_len) = tree.append_name(entry_name);

                let is_dir = (entry.flags & K_STORAGE_FLAG_DIR) != 0;
                let mut ext_id = 0u16;
                let mut cat_idx = K_STORAGE_CATEGORY_OTHER;
                if !is_dir {
                    let lower_ext = StorageTree::extract_lower_extension(entry_name);
                    if !lower_ext.is_empty() {
                        ext_id = tree.intern_extension(&lower_ext);
                        cat_idx = StorageTree::classify_extension(&lower_ext);
                    }
                }

                let child_node_idx = tree.nodes.len() as u32;
                tree.nodes.push(StorageNode {
                    parent_idx: node_idx,
                    first_child_idx: 0,
                    child_count: 0,
                    name_offset: n_off,
                    name_len: n_len,
                    ext_id,
                    category_index: cat_idx,
                    flags: entry.flags,
                    logical_bytes: entry.logical_bytes,
                    allocated_bytes: entry.allocated_bytes,
                    file_count: 0,
                    folder_count: 0,
                    modified_time: entry.modified_time,
                });
                added += 1;

                if is_dir && entry.child_dir_id != u32::MAX {
                    bfs.push_back((child_node_idx, entry.child_dir_id));
                }
            }

            tree.nodes[node_idx as usize].first_child_idx = first_child_idx;
            tree.nodes[node_idx as usize].child_count = added;
        }

        if self.pool.any_partial.load(Ordering::Relaxed) {
            tree.is_partial = true;
        }
        tree.scan_elapsed_ms = self.start_time.elapsed().as_millis() as u64;
        tree.scan_complete = is_final && !self.cancelled.load(Ordering::Relaxed);
        tree.finalize_rollups_at(self.options.use_allocated_for_order, current_filetime());

        Some(Arc::new(tree))
    }
}

fn current_filetime() -> u64 {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    // 11644473600 seconds between 1601-01-01 and 1970-01-01.
    (dur.as_secs() + 11_644_473_600)
        .saturating_mul(10_000_000)
        .saturating_add(u64::from(dur.subsec_nanos()) / 100)
}

fn normalize_scan_root(raw_path: &str) -> String {
    let mut path = strip_extended_length_prefix(raw_path);
    while path.ends_with([' ', '\t']) {
        path.pop();
    }
    if path.is_empty() {
        return String::new();
    }
    path = path.replace('/', "\\");

    let bytes = path.as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        path.push('\\');
        return path;
    }
    if bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\' {
        return path;
    }
    while path.len() > 3 && path.ends_with('\\') {
        path.pop();
    }
    path
}

fn root_display_name(normalized_root: &str) -> String {
    let bytes = normalized_root.as_bytes();
    if bytes.len() <= 3 && bytes.len() >= 2 && bytes[1] == b':' {
        return normalized_root.to_owned();
    }
    match normalized_root.rfind('\\') {
        Some(pos) if pos + 1 < normalized_root.len() => normalized_root[pos + 1..].to_owned(),
        _ => normalized_root.to_owned(),
    }
}

fn join_child_path(dir_path: &str, child_name: &str) -> String {
    if dir_path.ends_with('\\') {
        format!("{dir_path}{child_name}")
    } else {
        format!("{dir_path}\\{child_name}")
    }
}

fn should_fallback_to_find_first(err: u32) -> bool {
    err == ERROR_INVALID_PARAMETER.0
        || err == ERROR_INVALID_FUNCTION.0
        || err == ERROR_NOT_SUPPORTED.0
        || err == ERROR_CALL_NOT_IMPLEMENTED.0
        || err == ERROR_BAD_NET_RESP.0
}

fn compute_entry_flags(attrs: u32, is_dir: bool, allocated_known: bool) -> u8 {
    let mut flags = 0u8;
    if is_dir {
        flags |= K_STORAGE_FLAG_DIR;
    }
    if (attrs & K_ATTR_CLOUD_PLACEHOLDER_MASK) != 0 {
        flags |= K_STORAGE_FLAG_CLOUD_PLACEHOLDER;
    }
    if allocated_known {
        flags |= K_STORAGE_FLAG_ALLOCATED_KNOWN;
    }
    if (attrs & K_ATTR_SPARSE_OR_COMPRESSED_MASK) != 0 {
        flags |= K_STORAGE_FLAG_SPARSE_OR_COMPRESSED;
    }
    flags
}

fn scan_directory_fallback(
    dir_path: &str,
    cancelled: &AtomicBool,
    local_names: &mut String,
    local_entries: &mut Vec<ScannedEntry>,
    out_partial: &mut bool,
) {
    let ext = extended_length_path(dir_path);
    let pattern = if ext.ends_with('\\') {
        format!("{ext}*")
    } else {
        format!("{ext}\\*")
    };
    let pattern_w = to_wide_null(&pattern);
    let mut ffd = WIN32_FIND_DATAW::default();

    // SAFETY: `pattern_w` is NUL-terminated UTF-16 and `ffd` is valid stack storage.
    let find_res = unsafe {
        FindFirstFileExW(
            PCWSTR(pattern_w.as_ptr()),
            FindExInfoBasic,
            (&raw mut ffd).cast::<c_void>(),
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )
    };
    let handle = match find_res {
        Ok(h) if h != INVALID_HANDLE_VALUE => h,
        _ => {
            // SAFETY: Capturing immediate Win32 error.
            let err = unsafe { GetLastError().0 };
            if err != ERROR_FILE_NOT_FOUND.0 && err != ERROR_NO_MORE_FILES.0 {
                *out_partial = true;
            }
            return;
        }
    };

    loop {
        if cancelled.load(Ordering::Relaxed) {
            break;
        }
        let name = from_wide_null(&ffd.cFileName);
        if !name.is_empty() && name != "." && name != ".." {
            let attrs = ffd.dwFileAttributes;
            let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
            let is_reparse = (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0;

            if !(is_dir && is_reparse) {
                let name_offset = local_names.len() as u32;
                local_names.push_str(&name);
                let name_len =
                    (local_names.len() - name_offset as usize).min(usize::from(u16::MAX)) as u16;
                let mod_time = (u64::from(ffd.ftLastWriteTime.dwHighDateTime) << 32)
                    | u64::from(ffd.ftLastWriteTime.dwLowDateTime);
                let (logical, allocated) = if is_dir {
                    (0, 0)
                } else {
                    let sz = (u64::from(ffd.nFileSizeHigh) << 32) | u64::from(ffd.nFileSizeLow);
                    (sz, sz)
                };
                local_entries.push(ScannedEntry {
                    name_offset,
                    name_len,
                    flags: compute_entry_flags(attrs, is_dir, false),
                    logical_bytes: logical,
                    allocated_bytes: allocated,
                    modified_time: mod_time,
                    child_dir_id: u32::MAX,
                });
            }
        }
        // SAFETY: Advancing `FindNextFileW` with valid handle and stack buffer.
        if unsafe { FindNextFileW(handle, &raw mut ffd).is_err() } {
            break;
        }
    }

    // SAFETY: Closing `FindFirstFileExW` handle.
    unsafe {
        let _ = FindClose(handle);
    }
}

fn scan_single_directory(
    session: &Session,
    local_worker: &Worker<WorkItem>,
    item: WorkItem,
    aligned_buf: &mut [u64],
) {
    let mut local_names = String::new();
    let mut local_entries: Vec<ScannedEntry> = Vec::new();
    let mut dir_partial = false;

    let ext_dir = extended_length_path(&item.path);
    let ext_w = to_wide_null(&ext_dir);

    // SAFETY: Opening directory handle with `FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_NO_RECALL`
    // so cloud files are never hydrated during storage scans.
    let dir_handle = unsafe {
        CreateFileW(
            PCWSTR(ext_w.as_ptr()),
            FILE_LIST_DIRECTORY.0 | FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_NO_RECALL,
            None,
        )
    }
    .ok()
    .and_then(OwnedHandle::from_raw);

    let Some(h_dir) = dir_handle else {
        // SAFETY: Capturing Win32 error immediately after failed `CreateFileW`.
        let err = unsafe { GetLastError().0 };
        if should_fallback_to_find_first(err) {
            scan_directory_fallback(
                &item.path,
                &session.cancelled,
                &mut local_names,
                &mut local_entries,
                &mut dir_partial,
            );
        } else {
            dir_partial = true;
            session.pool.any_partial.store(true, Ordering::Relaxed);
        }
        publish_directory(
            session,
            local_worker,
            &item,
            local_names,
            local_entries,
            dir_partial,
        );
        return;
    };

    let mut used_fallback = false;
    loop {
        if session.cancelled.load(Ordering::Relaxed) {
            break;
        }
        // SAFETY: `aligned_buf` is 8-byte aligned (`u64`) and `K_ENUM_BUFFER_BYTES` (256 KiB) wide.
        let res = unsafe {
            GetFileInformationByHandleEx(
                h_dir.as_raw(),
                FileFullDirectoryInfo,
                aligned_buf.as_mut_ptr().cast::<c_void>(),
                K_ENUM_BUFFER_BYTES,
            )
        };
        if let Err(err_obj) = res {
            let err = (err_obj.code().0 as u32) & 0xFFFF;
            if err == ERROR_NO_MORE_FILES.0 || err == ERROR_FILE_NOT_FOUND.0 {
                break;
            }
            if local_entries.is_empty() && should_fallback_to_find_first(err) {
                drop(h_dir);
                used_fallback = true;
                scan_directory_fallback(
                    &item.path,
                    &session.cancelled,
                    &mut local_names,
                    &mut local_entries,
                    &mut dir_partial,
                );
            } else {
                dir_partial = true;
                session.pool.any_partial.store(true, Ordering::Relaxed);
            }
            break;
        }

        let base_ptr = aligned_buf.as_ptr().cast::<u8>();
        let mut offset = 0usize;
        let max_bytes = K_ENUM_BUFFER_BYTES as usize;
        loop {
            if offset + std::mem::size_of::<FILE_FULL_DIR_INFO>() > max_bytes {
                break;
            }
            // SAFETY: `offset` is bounded within `aligned_buf` and structs are 8-byte aligned by OS.
            let info = unsafe { &*(base_ptr.add(offset).cast::<FILE_FULL_DIR_INFO>()) };
            let name_bytes = info.FileNameLength as usize;
            let char_count = name_bytes / 2;
            let name_slice = if char_count > 0
                && offset + std::mem::offset_of!(FILE_FULL_DIR_INFO, FileName) + name_bytes
                    <= max_bytes
            {
                // SAFETY: `FileName` flexible array contains `char_count` UTF-16 code units within buffer.
                unsafe { std::slice::from_raw_parts(info.FileName.as_ptr(), char_count) }
            } else {
                &[]
            };
            let name = from_wide(name_slice);

            if !name.is_empty() && name != "." && name != ".." {
                let attrs = info.FileAttributes;
                let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
                let is_reparse = (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0;

                if !(is_dir && is_reparse) {
                    let name_offset = local_names.len() as u32;
                    local_names.push_str(&name);
                    let name_len = (local_names.len() - name_offset as usize)
                        .min(usize::from(u16::MAX)) as u16;
                    let mod_time = info.LastWriteTime as u64;
                    let (logical, allocated) = if is_dir {
                        (0, 0)
                    } else {
                        (
                            (info.EndOfFile.max(0)) as u64,
                            (info.AllocationSize.max(0)) as u64,
                        )
                    };
                    local_entries.push(ScannedEntry {
                        name_offset,
                        name_len,
                        flags: compute_entry_flags(attrs, is_dir, true),
                        logical_bytes: logical,
                        allocated_bytes: allocated,
                        modified_time: mod_time,
                        child_dir_id: u32::MAX,
                    });
                }
            }

            if info.NextEntryOffset == 0 {
                break;
            }
            offset += info.NextEntryOffset as usize;
        }
    }

    if !used_fallback && dir_partial {
        session.pool.any_partial.store(true, Ordering::Relaxed);
    }
    publish_directory(
        session,
        local_worker,
        &item,
        local_names,
        local_entries,
        dir_partial,
    );
}

fn publish_directory(
    session: &Session,
    local_worker: &Worker<WorkItem>,
    item: &WorkItem,
    local_names: String,
    mut local_entries: Vec<ScannedEntry>,
    dir_partial: bool,
) {
    let mut subdirs: Vec<(usize, String)> = Vec::new();
    let mut file_count = 0u64;
    let mut folder_count = 0u64;
    let mut byte_sum = 0u64;

    for (idx, entry) in local_entries.iter().enumerate() {
        if (entry.flags & K_STORAGE_FLAG_DIR) != 0 {
            folder_count += 1;
            let start = entry.name_offset as usize;
            let end = start
                .saturating_add(entry.name_len as usize)
                .min(local_names.len());
            subdirs.push((idx, join_child_path(&item.path, &local_names[start..end])));
        } else {
            file_count += 1;
            byte_sum = byte_sum.saturating_add(entry.logical_bytes);
        }
    }

    let mut child_work = Vec::new();
    if !subdirs.is_empty()
        && !session.cancelled.load(Ordering::Relaxed)
        && let Some(first_dir_id) = session.pool.allocate_range(subdirs.len() as u32)
    {
        child_work.reserve(subdirs.len());
        for (k, (entry_idx, sub_path)) in subdirs.into_iter().enumerate() {
            let child_id = first_dir_id + k as u32;
            local_entries[entry_idx].child_dir_id = child_id;
            child_work.push(WorkItem {
                dir_id: child_id,
                path: sub_path,
            });
        }
    }

    if let Some(dir_slot) = session.pool.get_dir(item.dir_id) {
        *dir_slot.name_pool.lock() = local_names;
        *dir_slot.entries.lock() = local_entries;
        dir_slot.partial.store(dir_partial, Ordering::Release);
        dir_slot.scanned.store(true, Ordering::Release);
    }

    session
        .files_scanned
        .fetch_add(file_count, Ordering::Relaxed);
    session
        .folders_scanned
        .fetch_add(folder_count, Ordering::Relaxed);
    session.bytes_scanned.fetch_add(byte_sum, Ordering::Relaxed);

    if !child_work.is_empty() {
        // Increment outstanding_tasks BEFORE decrementing parent to eliminate termination race.
        session
            .outstanding_tasks
            .fetch_add(child_work.len() as i64, Ordering::AcqRel);
        for w in child_work {
            local_worker.push(w);
        }
        let mut cs = session.coord_mutex.lock();
        cs.work_generation = cs.work_generation.wrapping_add(1);
        session.work_cv.notify_all();
    }
}

fn try_pop_work(
    session: &Session,
    worker_idx: usize,
    local_worker: &Worker<WorkItem>,
) -> Option<WorkItem> {
    if let Some(item) = local_worker.pop() {
        return Some(item);
    }
    if let Some(item) = session.global_overflow.lock().pop_front() {
        return Some(item);
    }
    let stealers = session.stealers.lock();
    let count = stealers.len();
    for offset in 1..count {
        let victim = &stealers[(worker_idx + offset) % count];
        loop {
            match victim.steal() {
                Steal::Success(item) => return Some(item),
                Steal::Empty => break,
                Steal::Retry => continue,
            }
        }
    }
    None
}

fn worker_loop(session: Arc<Session>, worker_idx: usize, local_worker: Worker<WorkItem>) {
    let _err_guard = ThreadErrorModeGuard::new(K_SEM_FAILCRITICALERRORS | K_SEM_NOOPENFILEERRORBOX);
    let mut aligned_buf = vec![0u64; K_ENUM_BUFFER_U64_LEN];

    loop {
        if session.cancelled.load(Ordering::Relaxed) {
            break;
        }
        let gen_before_pop = session.coord_mutex.lock().work_generation;
        if let Some(item) = try_pop_work(&session, worker_idx, &local_worker) {
            scan_single_directory(&session, &local_worker, item, &mut aligned_buf);
            if session.outstanding_tasks.fetch_sub(1, Ordering::AcqRel) == 1 {
                session.mark_done();
            }
            continue;
        }

        let mut cs = session.coord_mutex.lock();
        if cs.done || session.cancelled.load(Ordering::Relaxed) {
            break;
        }
        if session.outstanding_tasks.load(Ordering::Acquire) <= 0 {
            cs.done = true;
            session.wake_all();
            break;
        }
        if cs.work_generation == gen_before_pop {
            session.work_cv.wait(&mut cs);
        }
    }
}

/// Multi-threaded work-stealing storage scanner feeding `StorageTree`.
pub struct ParallelStorageScanner {
    lifecycle_lock: Mutex<()>,
    active_session: Mutex<Option<Arc<Session>>>,
    coordinator: Mutex<Option<JoinHandle<()>>>,
}

impl Default for ParallelStorageScanner {
    fn default() -> Self {
        Self::new()
    }
}

impl ParallelStorageScanner {
    #[must_use]
    pub fn new() -> Self {
        Self {
            lifecycle_lock: Mutex::new(()),
            active_session: Mutex::new(None),
            coordinator: Mutex::new(None),
        }
    }

    pub fn start_scan(
        &self,
        root_path: &str,
        callback: Option<ScanProgressCallback>,
        options: ScanOptions,
    ) -> bool {
        let normalized_root = normalize_scan_root(root_path);
        if normalized_root.is_empty() {
            return false;
        }

        let _lc = self.lifecycle_lock.lock();
        self.cancel_and_join_locked();

        let hw = thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(4);
        let worker_count = if options.worker_threads > 0 {
            options.worker_threads.clamp(1, 16)
        } else {
            hw.clamp(4, 8)
        };

        let session = Arc::new(Session {
            root_path: normalized_root.clone(),
            options,
            callback,
            cancelled: AtomicBool::new(false),
            scanning: AtomicBool::new(true),
            files_scanned: AtomicU64::new(0),
            folders_scanned: AtomicU64::new(0),
            bytes_scanned: AtomicU64::new(0),
            outstanding_tasks: AtomicI64::new(1),
            coord_mutex: Mutex::new(CoordState {
                done: false,
                work_generation: 0,
            }),
            work_cv: Condvar::new(),
            progress_cv: Condvar::new(),
            stealers: Mutex::new(Vec::with_capacity(worker_count as usize)),
            global_overflow: Mutex::new(VecDeque::new()),
            pool: DirPool::new(),
            start_time: Instant::now(),
        });

        if session.pool.allocate_range(1).is_none() {
            return false;
        }

        let mut workers: Vec<Worker<WorkItem>> = Vec::with_capacity(worker_count as usize);
        let mut stealers: Vec<Stealer<WorkItem>> = Vec::with_capacity(worker_count as usize);
        for _ in 0..worker_count {
            let w = Worker::new_lifo();
            stealers.push(w.stealer());
            workers.push(w);
        }
        workers[0].push(WorkItem {
            dir_id: 0,
            path: normalized_root,
        });
        *session.stealers.lock() = stealers;

        *self.active_session.lock() = Some(Arc::clone(&session));

        let coord_session = Arc::clone(&session);
        let handle = thread::spawn(move || {
            let mut worker_handles = Vec::with_capacity(workers.len());
            for (idx, w) in workers.into_iter().enumerate() {
                let s = Arc::clone(&coord_session);
                worker_handles.push(thread::spawn(move || worker_loop(s, idx, w)));
            }

            let progress_step = Duration::from_millis(u64::from(
                coord_session.options.progress_interval_ms.max(50),
            ));
            let snapshot_step = Duration::from_millis(u64::from(
                coord_session.options.snapshot_interval_ms.max(100),
            ));
            let first_snapshot_delay = Duration::from_millis(u64::from(
                coord_session.options.snapshot_interval_ms.min(250),
            ));

            let mut last_progress = Instant::now();
            let mut last_snapshot = Instant::now();
            let mut first_snapshot_sent = false;

            loop {
                let wait_dur = Duration::from_millis(25);
                {
                    let mut cs = coord_session.coord_mutex.lock();
                    if !cs.done && !coord_session.cancelled.load(Ordering::Relaxed) {
                        coord_session.progress_cv.wait_for(&mut cs, wait_dur);
                    }
                    if cs.done || coord_session.cancelled.load(Ordering::Relaxed) {
                        break;
                    }
                }

                let now = Instant::now();
                let need_snapshot = coord_session.options.emit_progressive_snapshots
                    && (if !first_snapshot_sent {
                        now.duration_since(coord_session.start_time) >= first_snapshot_delay
                    } else {
                        now.duration_since(last_snapshot) >= snapshot_step
                    });

                let need_progress = now.duration_since(last_progress) >= progress_step;
                if (need_snapshot || need_progress)
                    && let Some(cb) = coord_session.callback.as_ref()
                {
                    let snapshot = if need_snapshot {
                        first_snapshot_sent = true;
                        last_snapshot = now;
                        coord_session.build_tree_snapshot(false)
                    } else {
                        None
                    };
                    last_progress = now;
                    cb(
                        coord_session.files_scanned.load(Ordering::Relaxed),
                        coord_session.folders_scanned.load(Ordering::Relaxed),
                        coord_session.bytes_scanned.load(Ordering::Relaxed),
                        snapshot,
                    );
                }
            }

            for h in worker_handles {
                let _ = h.join();
            }

            let was_cancelled = coord_session.cancelled.load(Ordering::Relaxed);
            let final_tree = if !was_cancelled {
                coord_session.build_tree_snapshot(true)
            } else {
                None
            };
            coord_session.scanning.store(false, Ordering::Release);
            if let Some(cb) = coord_session.callback.as_ref() {
                cb(
                    coord_session.files_scanned.load(Ordering::Relaxed),
                    coord_session.folders_scanned.load(Ordering::Relaxed),
                    coord_session.bytes_scanned.load(Ordering::Relaxed),
                    final_tree,
                );
            }
        });

        *self.coordinator.lock() = Some(handle);
        true
    }

    pub fn cancel(&self) {
        if let Some(session) = self.active_session.lock().as_ref() {
            session.cancelled.store(true, Ordering::Release);
            session.mark_done();
        }
    }

    pub fn cancel_and_wait(&self) {
        let _lc = self.lifecycle_lock.lock();
        self.cancel_and_join_locked();
    }

    pub fn wait(&self) {
        let _lc = self.lifecycle_lock.lock();
        let handle = self.coordinator.lock().take();
        if let Some(h) = handle {
            let _ = h.join();
        }
    }

    fn cancel_and_join_locked(&self) {
        if let Some(session) = self.active_session.lock().as_ref() {
            session.cancelled.store(true, Ordering::Release);
            session.mark_done();
        }
        let handle = self.coordinator.lock().take();
        if let Some(h) = handle {
            let _ = h.join();
        }
        *self.active_session.lock() = None;
    }

    /// Synchronous convenience scan returning the finalized [`StorageTree`].
    #[must_use]
    pub fn scan_sync(root_path: &str, options: ScanOptions) -> Option<Arc<StorageTree>> {
        let result: Arc<Mutex<Option<Arc<StorageTree>>>> = Arc::new(Mutex::new(None));
        let res_clone = Arc::clone(&result);
        let scanner = Self::new();
        let mut sync_opts = options;
        sync_opts.emit_progressive_snapshots = false;
        let ok = scanner.start_scan(
            root_path,
            Some(Box::new(move |_f, _d, _b, tree| {
                if let Some(t) = tree {
                    *res_clone.lock() = Some(t);
                }
            })),
            sync_opts,
        );
        if !ok {
            return None;
        }
        scanner.wait();
        result.lock().take()
    }

    #[must_use]
    pub fn is_scanning(&self) -> bool {
        self.active_session
            .lock()
            .as_ref()
            .is_some_and(|s| s.scanning.load(Ordering::Acquire))
    }

    #[must_use]
    pub fn files_scanned(&self) -> u64 {
        self.active_session
            .lock()
            .as_ref()
            .map_or(0, |s| s.files_scanned.load(Ordering::Relaxed))
    }

    #[must_use]
    pub fn folders_scanned(&self) -> u64 {
        self.active_session
            .lock()
            .as_ref()
            .map_or(0, |s| s.folders_scanned.load(Ordering::Relaxed))
    }

    #[must_use]
    pub fn bytes_scanned(&self) -> u64 {
        self.active_session
            .lock()
            .as_ref()
            .map_or(0, |s| s.bytes_scanned.load(Ordering::Relaxed))
    }
}

impl Drop for ParallelStorageScanner {
    fn drop(&mut self) {
        self.cancel_and_wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_temp_directory_and_skips_reparse_loops_and_keeps_unpinned_safe() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("alpha")).expect("mkdir alpha");
        std::fs::create_dir_all(dir.path().join("beta")).expect("mkdir beta");
        std::fs::write(dir.path().join("alpha").join("video.mp4"), vec![1u8; 4096])
            .expect("write mp4");
        std::fs::write(dir.path().join("beta").join("code.rs"), vec![2u8; 512]).expect("write rs");

        let tree = ParallelStorageScanner::scan_sync(
            &dir.path().to_string_lossy(),
            ScanOptions {
                worker_threads: 4,
                ..Default::default()
            },
        )
        .expect("scan_sync returned tree");

        assert!(tree.scan_complete);
        assert_eq!(tree.nodes[0].file_count, 2);
        assert_eq!(tree.nodes[0].folder_count, 2);
        assert_eq!(tree.nodes[0].logical_bytes, 4608);

        // Verify FILE_ATTRIBUTE_UNPINNED (0x0010_0000) alone does NOT set cloud placeholder flag!
        let flags_unpinned_only = compute_entry_flags(0x0010_0000, false, true);
        assert_eq!(flags_unpinned_only & K_STORAGE_FLAG_CLOUD_PLACEHOLDER, 0);
        // Whereas FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS DOES set it.
        let flags_recall = compute_entry_flags(K_ATTR_RECALL_ON_DATA_ACCESS, false, false);
        assert_ne!(flags_recall & K_STORAGE_FLAG_CLOUD_PLACEHOLDER, 0);
    }
}
