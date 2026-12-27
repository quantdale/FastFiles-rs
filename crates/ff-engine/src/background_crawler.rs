//! Unprivileged background NTFS volume crawler (priority `%USERPROFILE%`,
//! shallow top-3 / 4096-dir quick pass, and 2-drive parallel deep BFS) that
//! seamlessly yields when the privileged service is active or indexing is paused.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ff_indexstore::identity::{VolumeKey, VolumeRowId};
use ff_protocol::records::{MftRecordFixedV2, MftRecordV2};
use ff_protocol::settings::{VolumeSetting, is_path_included, load_settings};
use parking_lot::{Condvar, Mutex};
use windows_sys::Win32::Foundation::{FILETIME, INVALID_HANDLE_VALUE, MAX_PATH};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_NO_RECALL,
    FILE_ID_BOTH_DIR_INFO, FILE_LIST_DIRECTORY, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FileIdBothDirectoryInfo, GetDriveTypeW, GetFileInformationByHandle,
    GetFileInformationByHandleEx, GetLogicalDrives, OPEN_EXISTING,
};
use windows_sys::Win32::System::Environment::GetEnvironmentVariableW;
use windows_sys::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
};

use crate::index_pipeline::IndexPipeline;
use crate::volume_identity::resolve_volume_key_for_drive_letter;
use crate::volume_session_manager::VolumeSessionManager;
use crate::win32_util::{RawHandleGuard, extended_api_path_u16, to_wide_nul, wide_to_string};

const DRIVE_FIXED: u32 = 3;
const K_SHALLOW_PASS_MAX_DEPTH: usize = 3;
const K_SHALLOW_PASS_MAX_DIRS: usize = 4096;
const K_MAX_PARALLEL_DRIVES: usize = 2;
const K_BATCH_RECORD_LIMIT: usize = 1024;
const K_DIR_INFO_BUFFER_BYTES: usize = 64 * 1024;
const K_PUBLISH_CADENCE: Duration = Duration::from_millis(1500);
const K_PAUSE_POLL_INTERVAL: Duration = Duration::from_secs(2);
const K_COMPLETED_DRIVE_REFRESH_INTERVAL: Duration = Duration::from_secs(30 * 60);
const K_SYNTHETIC_PARENT_BASE: u64 = 0x4000_0000_0000_0000;
const K_NTFS_DEFAULT_ROOT_FRN: u64 = 5;

pub type SnapshotPublishCallback = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct CrawlerState {
    running: bool,
    paused_drives: HashSet<u16>,
    settings_generation: u64,
    completed_drives: HashMap<u16, Instant>,
    last_publish: Option<Instant>,
}

struct DriveWork {
    drive_letter: u16,
    volume_row_id: VolumeRowId,
    root_frn: u64,
    setting: VolumeSetting,
}

/// Unprivileged `FileIdBothDirectoryInfo` background volume crawler.
pub struct BackgroundVolumeCrawler {
    pipeline: Arc<IndexPipeline>,
    volume_manager: Arc<VolumeSessionManager>,
    on_publish: Mutex<Option<SnapshotPublishCallback>>,
    state: Mutex<CrawlerState>,
    wake_cv: Condvar,
    stopping: AtomicBool,
    worker_thread: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for BackgroundVolumeCrawler {
    fn drop(&mut self) {
        self.stop();
    }
}

impl BackgroundVolumeCrawler {
    #[must_use]
    pub fn new(pipeline: Arc<IndexPipeline>, volume_manager: Arc<VolumeSessionManager>) -> Self {
        Self {
            pipeline,
            volume_manager,
            on_publish: Mutex::new(None),
            state: Mutex::new(CrawlerState::default()),
            wake_cv: Condvar::new(),
            stopping: AtomicBool::new(false),
            worker_thread: Mutex::new(None),
        }
    }

    pub fn set_snapshot_publish_callback(&self, cb: Option<SnapshotPublishCallback>) {
        *self.on_publish.lock() = cb;
    }

    pub fn start(self: &Arc<Self>) {
        {
            let mut guard = self.state.lock();
            if guard.running {
                return;
            }
            guard.running = true;
            guard.last_publish = Some(Instant::now());
        }
        self.stopping.store(false, Ordering::Release);

        let crawler = Arc::clone(self);
        let handle = thread::Builder::new()
            .name("ff-bg-crawler".to_owned())
            .spawn(move || crawler.coordinator_loop())
            .ok();
        *self.worker_thread.lock() = handle;
    }

    pub fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
        {
            let mut guard = self.state.lock();
            if !guard.running {
                return;
            }
            guard.running = false;
            self.wake_cv.notify_all();
        }
        if let Some(handle) = self.worker_thread.lock().take() {
            let _ = handle.join();
        }
    }

    pub fn notify_settings_changed(&self) {
        {
            let mut guard = self.state.lock();
            guard.settings_generation = guard.settings_generation.wrapping_add(1);
            guard.completed_drives.clear();
        }
        self.wake_cv.notify_all();
    }

    pub fn set_volume_paused(&self, drive_letter: u16, paused: bool) {
        let upper = ascii_upper_u16(drive_letter);
        {
            let mut guard = self.state.lock();
            if paused {
                guard.paused_drives.insert(upper);
            } else {
                guard.paused_drives.remove(&upper);
            }
        }
        self.wake_cv.notify_all();
    }

    fn should_yield(&self, drive_letter: u16, start_settings_gen: u64) -> bool {
        if self.stopping.load(Ordering::Acquire) {
            return true;
        }
        if self.volume_manager.is_paused() || self.volume_manager.is_privileged_active() {
            return true;
        }
        let guard = self.state.lock();
        !guard.running
            || guard.settings_generation != start_settings_gen
            || (drive_letter != 0 && guard.paused_drives.contains(&ascii_upper_u16(drive_letter)))
    }

    fn coordinator_loop(self: &Arc<Self>) {
        // SAFETY: Sets current background worker thread priority to below normal.
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
        }

        while !self.stopping.load(Ordering::Acquire) {
            let settings_gen = {
                let guard = self.state.lock();
                if !guard.running {
                    break;
                }
                guard.settings_generation
            };

            if self.should_yield(0, settings_gen) {
                let mut guard = self.state.lock();
                if !guard.running {
                    break;
                }
                let _ = self.wake_cv.wait_for(&mut guard, K_PAUSE_POLL_INTERVAL);
                continue;
            }

            let loaded = load_settings(false);
            let drives = self.discover_eligible_drives(&loaded.indexing);

            if drives.is_empty() {
                let mut guard = self.state.lock();
                if !guard.running {
                    break;
                }
                let _ = self.wake_cv.wait_for(&mut guard, K_PAUSE_POLL_INTERVAL);
                continue;
            }

            // Track Phase 1 shallow-visited FRNs (to skip redundant file upserts in Phase 2)
            // separately from Phase 2 deep-visited FRNs (cycle/re-visit guard) so Phase 2
            // never aborts before descending from depth 1..3 into depth 4+.
            let shallow_visited: Arc<Mutex<HashMap<VolumeRowId, HashSet<u64>>>> =
                Arc::new(Mutex::new(HashMap::new()));
            let deep_visited: Arc<Mutex<HashMap<VolumeRowId, HashSet<u64>>>> =
                Arc::new(Mutex::new(HashMap::new()));

            // Phase 1a: Seed real volume root records + priority %USERPROFILE% ancestor chain.
            if let Some(user_profile) = query_user_profile_u16() {
                let user_drive = user_profile
                    .first()
                    .copied()
                    .map(ascii_upper_u16)
                    .unwrap_or(0);
                if let Some(work) = drives.iter().find(|d| d.drive_letter == user_drive)
                    && !self.should_yield(work.drive_letter, settings_gen)
                    && let Some((seed_records, target_frn)) = build_root_and_ancestor_chain(
                        work.drive_letter,
                        work.root_frn,
                        &user_profile,
                    )
                {
                    if !seed_records.is_empty() {
                        let _ = self
                            .pipeline
                            .apply_mft_batch_v2(work.volume_row_id, &seed_records);
                        self.trigger_publish(false);
                    }
                    let mut seed_queue = VecDeque::new();
                    seed_queue.push_back((user_profile, 0usize, target_frn));
                    self.crawl_bfs(
                        work,
                        seed_queue,
                        K_SHALLOW_PASS_MAX_DEPTH,
                        K_SHALLOW_PASS_MAX_DIRS,
                        settings_gen,
                        &shallow_visited,
                        &deep_visited,
                        false,
                    );
                }
            }

            // Phase 1b: Shallow top-3 quick pass on each eligible drive.
            for work in &drives {
                if self.should_yield(work.drive_letter, settings_gen) {
                    continue;
                }
                let root_record = make_dir_record_v2(
                    work.root_frn,
                    work.root_frn,
                    &[work.drive_letter, b':' as u16],
                );
                let _ = self
                    .pipeline
                    .apply_mft_batch_v2(work.volume_row_id, &[root_record]);

                let root = vec![work.drive_letter, b':' as u16, b'\\' as u16];
                let mut queue = VecDeque::new();
                queue.push_back((root, 0usize, work.root_frn));
                self.crawl_bfs(
                    work,
                    queue,
                    K_SHALLOW_PASS_MAX_DEPTH,
                    K_SHALLOW_PASS_MAX_DIRS,
                    settings_gen,
                    &shallow_visited,
                    &deep_visited,
                    false,
                );
            }

            // Phase 2: Bounded 2-drive parallel deep BFS across eligible drives.
            for chunk in drives.chunks(K_MAX_PARALLEL_DRIVES) {
                if self.stopping.load(Ordering::Acquire) {
                    break;
                }
                let mut handles = Vec::with_capacity(chunk.len());
                for work in chunk {
                    if self.should_yield(work.drive_letter, settings_gen) {
                        continue;
                    }
                    let crawler = Arc::clone(self);
                    let shallow_ref = Arc::clone(&shallow_visited);
                    let deep_ref = Arc::clone(&deep_visited);
                    let w = DriveWork {
                        drive_letter: work.drive_letter,
                        volume_row_id: work.volume_row_id,
                        root_frn: work.root_frn,
                        setting: work.setting.clone(),
                    };
                    handles.push(
                        thread::Builder::new()
                            .name(format!(
                                "ff-bg-crawl-{}",
                                char::from_u32(u32::from(w.drive_letter)).unwrap_or('X')
                            ))
                            .spawn(move || {
                                // SAFETY: Lower worker priority so interactive shell/UI stay responsive.
                                unsafe {
                                    let _ = SetThreadPriority(
                                        GetCurrentThread(),
                                        THREAD_PRIORITY_BELOW_NORMAL,
                                    );
                                }
                                let root_record = make_dir_record_v2(
                                    w.root_frn,
                                    w.root_frn,
                                    &[w.drive_letter, b':' as u16],
                                );
                                let _ = crawler
                                    .pipeline
                                    .apply_mft_batch_v2(w.volume_row_id, &[root_record]);

                                let root = vec![w.drive_letter, b':' as u16, b'\\' as u16];
                                let mut queue = VecDeque::new();
                                queue.push_back((root, 0usize, w.root_frn));
                                let completed = crawler.crawl_bfs(
                                    &w,
                                    queue,
                                    usize::MAX,
                                    usize::MAX,
                                    settings_gen,
                                    &shallow_ref,
                                    &deep_ref,
                                    true,
                                );
                                if completed {
                                    let _ = crawler.pipeline.mark_scan_complete(w.volume_row_id);
                                    crawler
                                        .state
                                        .lock()
                                        .completed_drives
                                        .insert(w.drive_letter, Instant::now());
                                    crawler.trigger_publish(true);
                                }
                            }),
                    );
                }
                for h in handles.into_iter().flatten() {
                    let _ = h.join();
                }
            }

            let mut guard = self.state.lock();
            if !guard.running {
                break;
            }
            let _ = self.wake_cv.wait_for(&mut guard, K_PAUSE_POLL_INTERVAL);
        }
    }

    fn discover_eligible_drives(&self, settings: &[VolumeSetting]) -> Vec<DriveWork> {
        // Snapshot pause/completion tables and release `state` lock before any I/O or pipeline calls.
        let (paused_drives, completed_drives) = {
            let guard = self.state.lock();
            (guard.paused_drives.clone(), guard.completed_drives.clone())
        };

        let mut out = Vec::new();
        // SAFETY: `GetLogicalDrives` takes no pointers and returns a 26-bit drive mask.
        let mask = unsafe { GetLogicalDrives() };
        let now = Instant::now();

        for idx in 0..26u32 {
            if self.stopping.load(Ordering::Acquire) {
                break;
            }
            if (mask & (1u32 << idx)) == 0 {
                continue;
            }
            let drive = b'A' as u16 + idx as u16;
            if paused_drives.contains(&drive) {
                continue;
            }
            if let Some(done_at) = completed_drives.get(&drive)
                && now.duration_since(*done_at) < K_COMPLETED_DRIVE_REFRESH_INTERVAL
            {
                continue;
            }

            let root_w = [drive, b':' as u16, b'\\' as u16, 0];
            // SAFETY: `root_w` is a valid NUL-terminated UTF-16 drive root path.
            if unsafe { GetDriveTypeW(root_w.as_ptr()) } != DRIVE_FIXED {
                continue;
            }
            let Some(key) = resolve_volume_key_for_drive_letter(drive) else {
                continue;
            };
            let setting = find_setting(settings, drive, &key);
            if !setting.enabled {
                continue;
            }
            let row_id = self.pipeline.resolve_volume(&key);
            if row_id.0 <= 0 {
                continue;
            }
            let root_frn = query_directory_file_id_u64(&[drive, b':' as u16, b'\\' as u16])
                .unwrap_or(K_NTFS_DEFAULT_ROOT_FRN);

            let now_ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            self.pipeline.set_volume_available(row_id, true, now_ts);
            self.pipeline.set_volume_rules(row_id, setting.clone());
            self.volume_manager.observe_drive_letter(drive);

            out.push(DriveWork {
                drive_letter: drive,
                volume_row_id: row_id,
                root_frn,
                setting,
            });
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn crawl_bfs(
        &self,
        work: &DriveWork,
        mut queue: VecDeque<(Vec<u16>, usize, u64)>,
        max_depth: usize,
        max_dirs: usize,
        settings_gen: u64,
        shallow_visited: &Arc<Mutex<HashMap<VolumeRowId, HashSet<u64>>>>,
        deep_visited: &Arc<Mutex<HashMap<VolumeRowId, HashSet<u64>>>>,
        is_deep_phase: bool,
    ) -> bool {
        let mut visited_dirs = 0usize;
        let mut batch = Vec::with_capacity(K_BATCH_RECORD_LIMIT);
        let mut synthetic_id_counter = 1u64;
        let mut dir_buffer = vec![0u8; K_DIR_INFO_BUFFER_BYTES];

        while let Some((dir_path, depth, parent_ref)) = queue.pop_front() {
            if self.should_yield(work.drive_letter, settings_gen) {
                if !batch.is_empty() {
                    let _ = self.pipeline.apply_mft_batch_v2(work.volume_row_id, &batch);
                    batch.clear();
                    self.trigger_publish(false);
                }
                return false;
            }
            if visited_dirs >= max_dirs {
                break;
            }
            let dir_utf8 = wide_to_string(&dir_path);
            if !is_path_included(&work.setting, &dir_utf8) {
                continue;
            }

            let mut ext_path = extended_api_path_u16(&dir_path);
            ext_path.push(0);

            // SAFETY: `ext_path` is NUL-terminated; opens directory metadata-only with no recall.
            let raw_handle = unsafe {
                CreateFileW(
                    ext_path.as_ptr(),
                    FILE_LIST_DIRECTORY,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    ptr::null(),
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_NO_RECALL,
                    ptr::null_mut(),
                )
            };
            if raw_handle == INVALID_HANDLE_VALUE {
                continue;
            }
            let Some(dir_handle) = RawHandleGuard::from_raw(raw_handle) else {
                continue;
            };

            let dir_frn = query_handle_file_id_u64(dir_handle.as_raw()).unwrap_or(parent_ref);
            let skip_duplicate_files = if is_deep_phase {
                let mut dmap = deep_visited.lock();
                if !dmap.entry(work.volume_row_id).or_default().insert(dir_frn) {
                    continue;
                }
                drop(dmap);
                let smap = shallow_visited.lock();
                smap.get(&work.volume_row_id)
                    .is_some_and(|set| set.contains(&dir_frn))
            } else {
                let mut smap = shallow_visited.lock();
                if !smap.entry(work.volume_row_id).or_default().insert(dir_frn) {
                    continue;
                }
                false
            };
            visited_dirs += 1;

            loop {
                if self.should_yield(work.drive_letter, settings_gen) {
                    if !batch.is_empty() {
                        let _ = self.pipeline.apply_mft_batch_v2(work.volume_row_id, &batch);
                        batch.clear();
                    }
                    return false;
                }

                // SAFETY: `dir_buffer` is valid writable memory of `dir_buffer.len()` bytes.
                let ok = unsafe {
                    GetFileInformationByHandleEx(
                        dir_handle.as_raw(),
                        FileIdBothDirectoryInfo,
                        dir_buffer.as_mut_ptr().cast::<c_void>(),
                        dir_buffer.len() as u32,
                    )
                };
                if ok == 0 {
                    break;
                }

                let mut offset = 0usize;
                loop {
                    if offset + size_of::<FILE_ID_BOTH_DIR_INFO>() > dir_buffer.len() {
                        break;
                    }
                    // SAFETY: `dir_buffer.as_ptr().add(offset)` is within `dir_buffer` and
                    // read unaligned to avoid alignment assumptions inside packed Win32 buffers.
                    let info: FILE_ID_BOTH_DIR_INFO = unsafe {
                        ptr::read_unaligned(
                            dir_buffer
                                .as_ptr()
                                .add(offset)
                                .cast::<FILE_ID_BOTH_DIR_INFO>(),
                        )
                    };
                    let name_bytes = info.FileNameLength as usize;
                    let name_offset = offset + offset_of_file_id_both_dir_name();
                    if name_bytes > 0 && name_offset + name_bytes <= dir_buffer.len() {
                        let name_u16_len = name_bytes / 2;
                        let mut name_u16 = Vec::with_capacity(name_u16_len);
                        for i in 0..name_u16_len {
                            let lo = dir_buffer[name_offset + i * 2];
                            let hi = dir_buffer[name_offset + i * 2 + 1];
                            name_u16.push(u16::from_le_bytes([lo, hi]));
                        }

                        if !is_dot_or_dotdot(&name_u16) {
                            let raw_id = info.FileId as u64;
                            let file_ref = if raw_id != 0 {
                                raw_id
                            } else {
                                synthetic_id_counter += 1;
                                K_SYNTHETIC_PARENT_BASE | synthetic_id_counter
                            };
                            let attrs = info.FileAttributes;
                            let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0;
                            let is_reparse = (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0;

                            if !skip_duplicate_files {
                                let name_len = u16::try_from(name_u16.len()).unwrap_or(u16::MAX);
                                batch.push(MftRecordV2 {
                                    fixed: MftRecordFixedV2 {
                                        file_reference_number: file_ref,
                                        parent_file_reference_number: parent_ref,
                                        creation_time: filetime_to_u64(FILETIME {
                                            dwLowDateTime: info.CreationTime as u32,
                                            dwHighDateTime: (info.CreationTime >> 32) as u32,
                                        }),
                                        last_modified_time: filetime_to_u64(FILETIME {
                                            dwLowDateTime: info.LastWriteTime as u32,
                                            dwHighDateTime: (info.LastWriteTime >> 32) as u32,
                                        }),
                                        last_access_time: filetime_to_u64(FILETIME {
                                            dwLowDateTime: info.LastAccessTime as u32,
                                            dwHighDateTime: (info.LastAccessTime >> 32) as u32,
                                        }),
                                        size_bytes: if info.EndOfFile > 0 {
                                            info.EndOfFile as u64
                                        } else {
                                            0
                                        },
                                        allocated_size_bytes: if info.AllocationSize > 0 {
                                            info.AllocationSize as u64
                                        } else {
                                            0
                                        },
                                        file_attributes: attrs,
                                        file_name_length_chars: name_len,
                                    },
                                    file_name: name_u16.clone(),
                                });
                            }

                            if is_dir && !is_reparse && depth < max_depth {
                                let visited_target = if is_deep_phase {
                                    deep_visited
                                        .lock()
                                        .get(&work.volume_row_id)
                                        .is_some_and(|set| set.contains(&file_ref))
                                } else {
                                    shallow_visited
                                        .lock()
                                        .get(&work.volume_row_id)
                                        .is_some_and(|set| set.contains(&file_ref))
                                };
                                if !visited_target {
                                    let mut child_path =
                                        Vec::with_capacity(dir_path.len() + 1 + name_u16.len());
                                    child_path.extend_from_slice(&dir_path);
                                    if !child_path.ends_with(&[b'\\' as u16]) {
                                        child_path.push(b'\\' as u16);
                                    }
                                    child_path.extend_from_slice(&name_u16);
                                    queue.push_back((child_path, depth + 1, file_ref));
                                }
                            }

                            if batch.len() >= K_BATCH_RECORD_LIMIT {
                                let _ =
                                    self.pipeline.apply_mft_batch_v2(work.volume_row_id, &batch);
                                batch.clear();
                                self.trigger_publish(false);
                            }
                        }
                    }

                    if info.NextEntryOffset == 0 {
                        break;
                    }
                    offset += info.NextEntryOffset as usize;
                }
            }
        }

        if !batch.is_empty() {
            let _ = self.pipeline.apply_mft_batch_v2(work.volume_row_id, &batch);
            self.trigger_publish(true);
        }
        true
    }

    fn trigger_publish(&self, force: bool) {
        let should_publish = {
            let mut guard = self.state.lock();
            let now = Instant::now();
            if force
                || guard
                    .last_publish
                    .is_none_or(|t| now.duration_since(t) >= K_PUBLISH_CADENCE)
            {
                guard.last_publish = Some(now);
                true
            } else {
                false
            }
        };
        if should_publish {
            let cb = self.on_publish.lock().clone();
            if let Some(cb) = cb {
                cb();
            }
        }
    }
}

fn make_dir_record_v2(frn: u64, parent_frn: u64, name: &[u16]) -> MftRecordV2 {
    let name_len = u16::try_from(name.len()).unwrap_or(u16::MAX);
    MftRecordV2 {
        fixed: MftRecordFixedV2 {
            file_reference_number: frn,
            parent_file_reference_number: parent_frn,
            file_attributes: FILE_ATTRIBUTE_DIRECTORY,
            file_name_length_chars: name_len,
            ..Default::default()
        },
        file_name: name.to_vec(),
    }
}

fn build_root_and_ancestor_chain(
    drive_letter: u16,
    root_frn: u64,
    target_dir: &[u16],
) -> Option<(Vec<MftRecordV2>, u64)> {
    if target_dir.len() < 2 || target_dir[1] != b':' as u16 {
        return None;
    }
    let mut records = Vec::new();
    records.push(make_dir_record_v2(
        root_frn,
        root_frn,
        &[drive_letter, b':' as u16],
    ));

    let mut current_path = vec![drive_letter, b':' as u16];
    let mut current_parent_frn = root_frn;
    let mut tail = &target_dir[2..];
    while tail.first() == Some(&(b'\\' as u16)) || tail.first() == Some(&(b'/' as u16)) {
        tail = &tail[1..];
    }

    for seg in tail.split(|&ch| ch == b'\\' as u16 || ch == b'/' as u16) {
        if seg.is_empty() {
            continue;
        }
        current_path.push(b'\\' as u16);
        current_path.extend_from_slice(seg);
        let seg_frn = query_directory_file_id_u64(&current_path)?;
        records.push(make_dir_record_v2(seg_frn, current_parent_frn, seg));
        current_parent_frn = seg_frn;
    }

    Some((records, current_parent_frn))
}

fn query_directory_file_id_u64(dir_path: &[u16]) -> Option<u64> {
    let mut ext = extended_api_path_u16(dir_path);
    ext.push(0);
    // SAFETY: `ext` is NUL-terminated; opens metadata-only directory handle with `OPEN_EXISTING`.
    let raw = unsafe {
        CreateFileW(
            ext.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_NO_RECALL,
            ptr::null_mut(),
        )
    };
    let guard = RawHandleGuard::from_raw(raw)?;
    query_handle_file_id_u64(guard.as_raw())
}

fn query_handle_file_id_u64(handle: windows_sys::Win32::Foundation::HANDLE) -> Option<u64> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `handle` is an open file/directory handle and `info` is stack-allocated.
    let ok = unsafe { GetFileInformationByHandle(handle, &raw mut info) };
    if ok == 0 {
        return None;
    }
    let id = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    if id == 0 { None } else { Some(id) }
}

const fn offset_of_file_id_both_dir_name() -> usize {
    std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileName)
}

fn filetime_to_u64(ft: FILETIME) -> u64 {
    (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
}

fn is_dot_or_dotdot(name: &[u16]) -> bool {
    (name.len() == 1 && name[0] == b'.' as u16)
        || (name.len() == 2 && name[0] == b'.' as u16 && name[1] == b'.' as u16)
}

fn ascii_upper_u16(ch: u16) -> u16 {
    if (b'a' as u16..=b'z' as u16).contains(&ch) {
        ch - 32
    } else {
        ch
    }
}

fn find_setting(settings: &[VolumeSetting], drive_letter: u16, _key: &VolumeKey) -> VolumeSetting {
    let prefix = format!(
        "{}:",
        char::from_u32(u32::from(drive_letter)).unwrap_or('C')
    );
    for s in settings {
        if s.key.eq_ignore_ascii_case(&prefix) {
            return s.clone();
        }
    }
    VolumeSetting {
        key: prefix,
        enabled: true,
        rules: Vec::new(),
    }
}

fn query_user_profile_u16() -> Option<Vec<u16>> {
    let var = to_wide_nul("USERPROFILE");
    let mut buf = vec![0u16; MAX_PATH as usize * 2];
    // SAFETY: `var` is NUL-terminated and `buf` holds at least `buf.len()` `u16`s.
    let len = unsafe { GetEnvironmentVariableW(var.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    if len == 0 || (len as usize) >= buf.len() {
        return None;
    }
    buf.truncate(len as usize);
    Some(buf)
}

#[cfg(test)]
mod tests {
    use ff_protocol::ui_protocol::{IndexedSearchRequest, IndexedSearchStatus};

    use super::*;
    use crate::privileged_connection::PrivilegedConnection;

    #[test]
    fn deep_phase_traverses_depth_4_past_shallow_visited_ancestors() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let base = std::env::temp_dir().join(format!("ff_bg_deep_{}_{nanos}", std::process::id()));
        let deep_dir = base.join("d1").join("d2").join("d3").join("d4");
        std::fs::create_dir_all(&deep_dir).unwrap();
        std::fs::write(deep_dir.join("depth4_target.txt"), b"ok").unwrap();

        let db_path = base.join("crawl.db");
        let pipeline = Arc::new(IndexPipeline::new());
        assert!(pipeline.open(&db_path.to_string_lossy(), None));

        let base_u16: Vec<u16> = base.to_string_lossy().encode_utf16().collect();
        let drive = ascii_upper_u16(base_u16[0]);
        let key = VolumeKey::new([0x44u8; 16], 0x1122_3344);
        let vol_id = pipeline.resolve_volume(&key);
        let root_frn = query_directory_file_id_u64(&[drive, b':' as u16, b'\\' as u16])
            .unwrap_or(K_NTFS_DEFAULT_ROOT_FRN);

        let prefix = format!("{}:", char::from_u32(u32::from(drive)).unwrap_or('C'));
        pipeline.set_volume_rules(
            vol_id,
            VolumeSetting {
                key: prefix,
                enabled: true,
                rules: Vec::new(),
            },
        );
        let (seed_records, seed_frn) =
            build_root_and_ancestor_chain(drive, root_frn, &base_u16).unwrap();
        assert!(pipeline.apply_mft_batch_v2(vol_id, &seed_records));

        let conn = Arc::new(PrivilegedConnection::new());
        let vm = Arc::new(VolumeSessionManager::new(conn, Arc::clone(&pipeline)));
        let crawler = BackgroundVolumeCrawler::new(Arc::clone(&pipeline), vm);
        crawler.state.lock().running = true;

        let work = DriveWork {
            drive_letter: drive,
            volume_row_id: vol_id,
            root_frn,
            setting: VolumeSetting {
                key: format!("{}:", char::from_u32(u32::from(drive)).unwrap_or('C')),
                enabled: true,
                rules: Vec::new(),
            },
        };

        let shallow_visited = Arc::new(Mutex::new(HashMap::new()));
        let deep_visited = Arc::new(Mutex::new(HashMap::new()));

        // Phase 1 shallow crawl stops at depth 3 (d1/d2/d3), so d4/depth4_target.txt is not visited yet.
        let mut q1 = VecDeque::new();
        q1.push_back((base_u16.clone(), 0usize, seed_frn));
        assert!(crawler.crawl_bfs(
            &work,
            q1,
            K_SHALLOW_PASS_MAX_DEPTH,
            K_SHALLOW_PASS_MAX_DIRS,
            0,
            &shallow_visited,
            &deep_visited,
            false,
        ));

        let req = IndexedSearchRequest {
            request_id: 1,
            query: "depth4_target".encode_utf16().collect(),
            scope_path: Vec::new(),
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 8,
        };
        let after_phase1 = pipeline.search_indexed(&req, None, None);
        assert_eq!(after_phase1.candidates.len(), 0);

        // Phase 2 deep crawl must descend past shallow-visited depth 0..3 ancestors to depth 4.
        let mut q2 = VecDeque::new();
        q2.push_back((base_u16, 0usize, seed_frn));
        assert!(crawler.crawl_bfs(
            &work,
            q2,
            usize::MAX,
            usize::MAX,
            0,
            &shallow_visited,
            &deep_visited,
            true,
        ));

        let after_phase2 = pipeline.search_indexed(&req, None, None);
        assert_eq!(after_phase2.status, IndexedSearchStatus::Completed);
        assert_eq!(after_phase2.candidates.len(), 1);

        pipeline.close();
        let _ = std::fs::remove_dir_all(&base);
    }
}
