//! Synchronous and overlapped Win32 named-pipe frame I/O with bounded
//! cancellation quarantine.

#[cfg(feature = "ipc-testing")]
use std::cell::Cell;
use std::os::windows::io::{AsHandle, AsRawHandle};
use std::ptr;
use std::time::{Duration, Instant};

use ff_protocol::frame::{
    FRAME_HEADER_SIZE, FrameHeader, FrameValidation, K_CURRENT_STRUCT_VERSION, K_MAX_FRAME_SIZE,
    is_frame_length_valid,
};
use parking_lot::Mutex;
#[cfg(feature = "ipc-testing")]
use windows_sys::Win32::Foundation::ERROR_WRITE_FAULT;
use windows_sys::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_INVALID_DATA, ERROR_INVALID_PARAMETER, ERROR_IO_DEVICE,
    ERROR_IO_PENDING, ERROR_NOT_ENOUGH_MEMORY, ERROR_OPERATION_ABORTED, ERROR_PIPE_NOT_CONNECTED,
    ERROR_SUCCESS, ERROR_TIMEOUT, GetLastError, HANDLE, SetLastError, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Threading::{
    INFINITE, WaitForMultipleObjects, WaitForSingleObject,
};

use crate::handle::EventGuard;

const K_CANCELLATION_COLLECTION_GRACE: Duration = Duration::from_millis(250);
const K_MAXIMUM_QUARANTINED_OPERATIONS: usize = 32;

/// A fully-read frame whose header passed length and version (or seam validator)
/// checks before `payload` was allocated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceivedFrame {
    pub header: FrameHeader,
    pub payload: Vec<u8>,
}

/// Explicit per-frame overlapped/sync read classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameReadStatus {
    Ok,
    Timeout,
    Cancelled,
    Disconnected,
    InvalidFrame(FrameValidation),
    IoError(u32),
    ResourceFailure,
}

impl FrameReadStatus {
    /// Returns `true` iff the frame read succeeded.
    #[must_use]
    pub const fn is_ok(self) -> bool {
        matches!(self, Self::Ok)
    }
}

/// Namespace struct providing named-pipe framing operations alongside module functions.
pub struct PipeFraming;

impl PipeFraming {
    /// Reads one frame from a synchronous (non-overlapped) pipe handle.
    #[must_use]
    pub fn read_frame(pipe: &impl AsHandle) -> Option<ReceivedFrame> {
        read_frame(pipe)
    }

    /// Reads one frame from a synchronous pipe handle with detailed status.
    #[must_use]
    pub fn read_frame_detailed(pipe: &impl AsHandle) -> (FrameReadStatus, Option<ReceivedFrame>) {
        read_frame_detailed(pipe)
    }

    /// Reads one frame from a synchronous pipe handle, running `validator` before
    /// allocating `payload`.
    #[must_use]
    pub fn read_frame_detailed_with_validator<F>(
        pipe: &impl AsHandle,
        validator: F,
    ) -> (FrameReadStatus, Option<ReceivedFrame>)
    where
        F: Fn(&FrameHeader) -> FrameValidation,
    {
        read_frame_detailed_with_validator(pipe, validator)
    }

    /// Reads one frame from an overlapped pipe handle, returning `None` on any error,
    /// timeout, or cancellation.
    #[must_use]
    pub fn read_frame_overlapped(
        pipe: &impl AsHandle,
        shutdown_event: Option<&EventGuard>,
        deadline: Option<Instant>,
    ) -> Option<ReceivedFrame> {
        read_frame_overlapped(pipe, shutdown_event, deadline)
    }

    /// Reads one frame from an overlapped pipe handle with explicit status classification.
    #[must_use]
    pub fn read_frame_overlapped_detailed(
        pipe: &impl AsHandle,
        shutdown_event: Option<&EventGuard>,
        deadline: Option<Instant>,
    ) -> (FrameReadStatus, Option<ReceivedFrame>) {
        read_frame_overlapped_detailed(pipe, shutdown_event, deadline)
    }

    /// Reads one frame from an overlapped pipe handle, running `validator` on the
    /// decoded header before allocating `payload`.
    #[must_use]
    pub fn read_frame_overlapped_detailed_with_validator<F>(
        pipe: &impl AsHandle,
        shutdown_event: Option<&EventGuard>,
        deadline: Option<Instant>,
        validator: F,
    ) -> (FrameReadStatus, Option<ReceivedFrame>)
    where
        F: Fn(&FrameHeader) -> FrameValidation,
    {
        read_frame_overlapped_detailed_with_validator(pipe, shutdown_event, deadline, validator)
    }

    /// Writes a complete frame (header + payload) to a synchronous pipe handle.
    #[must_use]
    pub fn write_frame(pipe: &impl AsHandle, message_type: u16, payload: &[u8]) -> bool {
        write_frame(pipe, message_type, payload)
    }

    /// Writes an empty-payload frame to a synchronous pipe handle.
    #[must_use]
    pub fn write_frame_empty(pipe: &impl AsHandle, message_type: u16) -> bool {
        write_frame_empty(pipe, message_type)
    }

    /// Writes a complete frame (header + payload) to an overlapped pipe handle.
    #[must_use]
    pub fn write_frame_overlapped(
        pipe: &impl AsHandle,
        message_type: u16,
        payload: &[u8],
        shutdown_event: Option<&EventGuard>,
        deadline: Option<Instant>,
    ) -> bool {
        write_frame_overlapped(pipe, message_type, payload, shutdown_event, deadline)
    }

    /// Writes an empty-payload frame to an overlapped pipe handle.
    #[must_use]
    pub fn write_frame_overlapped_empty(
        pipe: &impl AsHandle,
        message_type: u16,
        shutdown_event: Option<&EventGuard>,
        deadline: Option<Instant>,
    ) -> bool {
        write_frame_overlapped_empty(pipe, message_type, shutdown_event, deadline)
    }
}

struct PendingIo {
    overlapped: OVERLAPPED,
    event: EventGuard,
    buffer: Vec<u8>,
}

struct QuarantinedOp {
    raw_op: *mut PendingIo,
    event_handle: HANDLE,
}

// SAFETY: `raw_op` points to a heap-allocated `PendingIo` that is exclusively owned
// by the quarantine until `event_handle` is signaled by the kernel, at which point
// it is reclaimed with `Box::from_raw` on the reaping thread.
unsafe impl Send for QuarantinedOp {}

static QUARANTINE: Mutex<Vec<QuarantinedOp>> = Mutex::new(Vec::new());

#[cfg(feature = "ipc-testing")]
thread_local! {
    static WRITE_FAILURE_AFTER_BYTES_FOR_TESTING: Cell<Option<u32>> = const { Cell::new(None) };
    static FORCE_QUARANTINE_NEXT_CANCEL_FOR_TESTING: Cell<bool> = const { Cell::new(false) };
}

fn reap_quarantined_locked(ops: &mut Vec<QuarantinedOp>) -> usize {
    let mut reaped = 0;
    let mut idx = 0;
    while idx < ops.len() {
        // SAFETY: `ops[idx].event_handle` remains open until `ops[idx].raw_op` is
        // reclaimed here.
        let signaled = unsafe { WaitForSingleObject(ops[idx].event_handle, 0) } == WAIT_OBJECT_0;
        if signaled {
            let entry = ops.swap_remove(idx);
            // SAFETY: The kernel signaled `entry.event_handle`, so it has ceased all
            // reads/writes to `PendingIo::overlapped` and `PendingIo::buffer`.
            unsafe {
                drop(Box::from_raw(entry.raw_op));
            }
            reaped += 1;
        } else {
            idx += 1;
        }
    }
    reaped
}

/// Reclaims any quarantined overlapped operations whose kernel I/O has finished.
pub fn reap_quarantined_operations() -> usize {
    let mut guard = QUARANTINE.lock();
    reap_quarantined_locked(&mut guard)
}

fn quarantine_operation(raw_op: *mut PendingIo, event_handle: HANDLE) -> bool {
    let mut guard = QUARANTINE.lock();
    reap_quarantined_locked(&mut guard);
    if guard.len() >= K_MAXIMUM_QUARANTINED_OPERATIONS {
        return false;
    }
    guard.push(QuarantinedOp {
        raw_op,
        event_handle,
    });
    true
}

fn wait_milliseconds(deadline: Option<Instant>) -> u32 {
    let Some(deadline) = deadline else {
        return INFINITE;
    };
    let now = Instant::now();
    if now >= deadline {
        return 0;
    }
    let remaining_ms = deadline.saturating_duration_since(now).as_millis();
    let max_finite = u128::from(INFINITE - 1);
    remaining_ms.min(max_finite) as u32
}

fn wait_for_operation(
    operation_event: HANDLE,
    shutdown_event: Option<&EventGuard>,
    timeout_ms: u32,
) -> u32 {
    match shutdown_event {
        None => {
            // SAFETY: `operation_event` is a valid Win32 event handle kept alive until wait ends.
            unsafe { WaitForSingleObject(operation_event, timeout_ms) }
        }
        Some(shutdown) => {
            let handles = [operation_event, shutdown.as_raw()];
            // SAFETY: Both handles are valid Win32 event handles for the duration of the wait.
            unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, timeout_ms) }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CancelOutcome {
    CleanCancel,
    ConsumedBytes,
    Quarantined,
}

fn collect_cancelled_operation(
    pipe: HANDLE,
    raw_op: *mut PendingIo,
    ov_ptr: *mut OVERLAPPED,
    event_handle: HANDLE,
) -> CancelOutcome {
    #[cfg(feature = "ipc-testing")]
    let force_quarantine = FORCE_QUARANTINE_NEXT_CANCEL_FOR_TESTING.replace(false);
    #[cfg(not(feature = "ipc-testing"))]
    let force_quarantine = false;

    let grace_ms = if force_quarantine {
        0
    } else {
        // SAFETY: `pipe` is a valid handle and `ov_ptr` points to the active heap `OVERLAPPED`.
        unsafe {
            let _ = CancelIoEx(pipe, ov_ptr);
        }
        K_CANCELLATION_COLLECTION_GRACE.as_millis() as u32
    };

    // SAFETY: `event_handle` belongs to `raw_op` and has not been closed.
    let wait_result = unsafe { WaitForSingleObject(event_handle, grace_ms) };
    if wait_result == WAIT_OBJECT_0 {
        let mut bytes_transferred: u32 = 0;
        // SAFETY: The kernel signaled `event_handle`, so `raw_op` is no longer accessed by
        // the kernel and can be reclaimed exclusively via `Box::from_raw`.
        let op = unsafe { Box::from_raw(raw_op) };
        // SAFETY: `pipe` is valid, `&raw const op.overlapped` is valid, `bwait = 0`.
        let completed_ok = unsafe {
            GetOverlappedResult(
                pipe,
                &raw const op.overlapped,
                &raw mut bytes_transferred,
                0,
            )
        };
        if completed_ok != 0 && bytes_transferred > 0 {
            return CancelOutcome::ConsumedBytes;
        }
        return CancelOutcome::CleanCancel;
    }

    if !quarantine_operation(raw_op, event_handle) {
        // Quarantine is full (cap = 32). Intentionally leak `raw_op` (both
        // `OVERLAPPED`, `EventGuard`, and buffer) rather than causing a
        // use-after-free if the provider completes later.
    }
    CancelOutcome::Quarantined
}

fn validate_header_generic(header: &FrameHeader) -> FrameValidation {
    if !is_frame_length_valid(header.total_length) {
        return FrameValidation::RejectedOversizedFrame;
    }
    if header.struct_version != K_CURRENT_STRUCT_VERSION {
        return FrameValidation::RejectedUnsupportedStructVersion;
    }
    FrameValidation::Valid
}

fn map_win32_read_error(error: u32) -> FrameReadStatus {
    match error {
        ERROR_OPERATION_ABORTED => FrameReadStatus::Cancelled,
        ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED => FrameReadStatus::Disconnected,
        other => FrameReadStatus::IoError(other),
    }
}

fn set_win32_last_error(code: u32) {
    // SAFETY: `SetLastError` writes only to the calling thread's TLS last-error slot.
    unsafe {
        SetLastError(code);
    }
}

fn read_exact_sync(pipe: HANDLE, dst: &mut [u8]) -> FrameReadStatus {
    let mut offset = 0usize;
    while offset < dst.len() {
        let remaining = dst.len() - offset;
        let chunk_len = remaining.min(u32::MAX as usize) as u32;
        let mut bytes_read: u32 = 0;
        // SAFETY: `pipe` is a valid synchronous handle and `dst[offset..]` has at least
        // `chunk_len` writable bytes.
        let ok = unsafe {
            ReadFile(
                pipe,
                dst[offset..].as_mut_ptr(),
                chunk_len,
                &raw mut bytes_read,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            // SAFETY: `GetLastError` reads the calling thread's last-error slot.
            let err = unsafe { GetLastError() };
            return map_win32_read_error(err);
        }
        if bytes_read == 0 {
            return FrameReadStatus::Disconnected;
        }
        offset += bytes_read as usize;
    }
    FrameReadStatus::Ok
}

fn read_exact_overlapped(
    pipe: HANDLE,
    dst: &mut [u8],
    shutdown_event: Option<&EventGuard>,
    deadline: Option<Instant>,
) -> FrameReadStatus {
    reap_quarantined_operations();
    let initial_size = dst.len();
    let mut offset = 0usize;

    while offset < initial_size {
        let remaining = initial_size - offset;
        let chunk_len = remaining.min(u32::MAX as usize) as u32;

        let event = match EventGuard::new_manual_reset(false) {
            Ok(ev) => ev,
            Err(err) => {
                set_win32_last_error(err);
                return FrameReadStatus::ResourceFailure;
            }
        };

        let mut buffer = Vec::new();
        if buffer.try_reserve_exact(chunk_len as usize).is_err() {
            set_win32_last_error(ERROR_NOT_ENOUGH_MEMORY);
            return FrameReadStatus::ResourceFailure;
        }
        buffer.resize(chunk_len as usize, 0);

        // SAFETY: `OVERLAPPED` is a plain C struct where all-zeroes is valid initial state.
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = event.as_raw();

        let mut op = Box::new(PendingIo {
            overlapped,
            event,
            buffer,
        });
        let event_handle = op.event.as_raw();
        let ov_ptr: *mut OVERLAPPED = &raw mut op.overlapped;
        let buf_ptr: *mut u8 = op.buffer.as_mut_ptr();
        let raw_op: *mut PendingIo = Box::into_raw(op);

        let mut bytes_read: u32 = 0;
        // SAFETY: `pipe` is a valid overlapped handle; `buf_ptr` points to `chunk_len`
        // valid heap bytes; `ov_ptr` points to heap `OVERLAPPED` inside `raw_op`.
        let completed = unsafe { ReadFile(pipe, buf_ptr, chunk_len, &raw mut bytes_read, ov_ptr) };

        if completed == 0 {
            // SAFETY: `GetLastError` reads the calling thread's last-error slot.
            let err = unsafe { GetLastError() };
            if err != ERROR_IO_PENDING {
                // SAFETY: `ReadFile` failed synchronously without queueing an IRP.
                unsafe {
                    drop(Box::from_raw(raw_op));
                }
                return map_win32_read_error(err);
            }

            let wait_result =
                wait_for_operation(event_handle, shutdown_event, wait_milliseconds(deadline));

            if wait_result == WAIT_OBJECT_0 {
                // SAFETY: The kernel signaled `event_handle`, so `raw_op` is exclusively ours.
                let op = unsafe { Box::from_raw(raw_op) };
                // SAFETY: `pipe` and `&raw const op.overlapped` are valid; `bwait = 0`.
                let gor_ok = unsafe {
                    GetOverlappedResult(pipe, &raw const op.overlapped, &raw mut bytes_read, 0)
                };
                if gor_ok == 0 {
                    // SAFETY: `GetLastError` reads the calling thread's last-error slot.
                    let gor_err = unsafe { GetLastError() };
                    return map_win32_read_error(gor_err);
                }
                if bytes_read == 0 {
                    set_win32_last_error(ERROR_BROKEN_PIPE);
                    return FrameReadStatus::Disconnected;
                }
                let count = (bytes_read as usize).min(remaining);
                dst[offset..offset + count].copy_from_slice(&op.buffer[..count]);
                offset += count;
                continue;
            }

            if wait_result == WAIT_OBJECT_0 + 1 {
                let _ = collect_cancelled_operation(pipe, raw_op, ov_ptr, event_handle);
                set_win32_last_error(ERROR_OPERATION_ABORTED);
                return FrameReadStatus::Cancelled;
            }

            if wait_result == WAIT_TIMEOUT {
                let cancel_outcome =
                    collect_cancelled_operation(pipe, raw_op, ov_ptr, event_handle);
                // Partial consumption before timeout, bytes transferred in the
                // timeout-vs-CancelIoEx race, or a quarantined IRP all compromise
                // byte-stream framing; report Disconnected rather than Timeout.
                let stream_compromised =
                    (offset != 0) || (cancel_outcome != CancelOutcome::CleanCancel);
                if stream_compromised {
                    set_win32_last_error(ERROR_OPERATION_ABORTED);
                    return FrameReadStatus::Disconnected;
                }
                set_win32_last_error(ERROR_TIMEOUT);
                return FrameReadStatus::Timeout;
            }

            let _ = collect_cancelled_operation(pipe, raw_op, ov_ptr, event_handle);
            set_win32_last_error(ERROR_IO_DEVICE);
            return FrameReadStatus::IoError(ERROR_IO_DEVICE);
        }

        // Synchronous completion on overlapped handle: no pending IRP in kernel.
        // SAFETY: `ReadFile` returned non-zero, so no IRP remains pending for `raw_op`.
        let op = unsafe { Box::from_raw(raw_op) };
        if bytes_read == 0 {
            set_win32_last_error(ERROR_BROKEN_PIPE);
            return FrameReadStatus::Disconnected;
        }
        let count = (bytes_read as usize).min(remaining);
        dst[offset..offset + count].copy_from_slice(&op.buffer[..count]);
        offset += count;
    }

    FrameReadStatus::Ok
}

fn write_exact_sync(pipe: HANDLE, src: &[u8]) -> bool {
    let mut offset = 0usize;
    while offset < src.len() {
        let remaining = src.len() - offset;
        let chunk_len = remaining.min(u32::MAX as usize) as u32;
        let mut bytes_written: u32 = 0;
        // SAFETY: `pipe` is valid and `src[offset..]` has at least `chunk_len` readable bytes.
        let ok = unsafe {
            WriteFile(
                pipe,
                src[offset..].as_ptr(),
                chunk_len,
                &raw mut bytes_written,
                ptr::null_mut(),
            )
        };
        if ok == 0 || bytes_written == 0 {
            return false;
        }
        offset += bytes_written as usize;
    }
    true
}

fn write_exact_overlapped(
    pipe: HANDLE,
    src: &[u8],
    shutdown_event: Option<&EventGuard>,
    deadline: Option<Instant>,
) -> Result<(), u32> {
    reap_quarantined_operations();
    let mut offset = 0usize;

    #[cfg(feature = "ipc-testing")]
    let failure_after_bytes = WRITE_FAILURE_AFTER_BYTES_FOR_TESTING.replace(None);
    #[cfg(feature = "ipc-testing")]
    let mut bytes_submitted: u32 = 0;

    while offset < src.len() {
        let remaining = src.len() - offset;
        #[cfg(feature = "ipc-testing")]
        let mut op_size = remaining.min(u32::MAX as usize) as u32;
        #[cfg(not(feature = "ipc-testing"))]
        let op_size = remaining.min(u32::MAX as usize) as u32;

        #[cfg(feature = "ipc-testing")]
        if let Some(limit) = failure_after_bytes {
            if bytes_submitted >= limit {
                set_win32_last_error(ERROR_WRITE_FAULT);
                return Err(ERROR_WRITE_FAULT);
            }
            op_size = op_size.min(limit - bytes_submitted);
        }

        let event = EventGuard::new_manual_reset(false)?;
        let mut buffer = Vec::new();
        if buffer.try_reserve_exact(op_size as usize).is_err() {
            set_win32_last_error(ERROR_NOT_ENOUGH_MEMORY);
            return Err(ERROR_NOT_ENOUGH_MEMORY);
        }
        buffer.extend_from_slice(&src[offset..offset + op_size as usize]);

        // SAFETY: All-zeroes is valid initial state for Win32 `OVERLAPPED`.
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = event.as_raw();

        let mut op = Box::new(PendingIo {
            overlapped,
            event,
            buffer,
        });
        let event_handle = op.event.as_raw();
        let ov_ptr: *mut OVERLAPPED = &raw mut op.overlapped;
        let buf_ptr: *const u8 = op.buffer.as_ptr();
        let raw_op: *mut PendingIo = Box::into_raw(op);

        let mut bytes_written: u32 = 0;
        // SAFETY: `pipe` is a valid overlapped handle; `buf_ptr` points to `op_size`
        // valid heap bytes; `ov_ptr` points to heap `OVERLAPPED` inside `raw_op`.
        let completed =
            unsafe { WriteFile(pipe, buf_ptr, op_size, &raw mut bytes_written, ov_ptr) };

        if completed == 0 {
            // SAFETY: `GetLastError` reads the calling thread's last-error slot.
            let err = unsafe { GetLastError() };
            if err != ERROR_IO_PENDING {
                // SAFETY: `WriteFile` failed synchronously without queueing an IRP.
                unsafe {
                    drop(Box::from_raw(raw_op));
                }
                return Err(err);
            }

            let wait_result =
                wait_for_operation(event_handle, shutdown_event, wait_milliseconds(deadline));

            if wait_result != WAIT_OBJECT_0 {
                let cancelled_by_shutdown = wait_result == WAIT_OBJECT_0 + 1;
                let timed_out = wait_result == WAIT_TIMEOUT;
                let _ = collect_cancelled_operation(pipe, raw_op, ov_ptr, event_handle);
                let out_err = if cancelled_by_shutdown {
                    ERROR_OPERATION_ABORTED
                } else if timed_out {
                    ERROR_TIMEOUT
                } else {
                    ERROR_IO_DEVICE
                };
                set_win32_last_error(out_err);
                return Err(out_err);
            }

            // SAFETY: The kernel signaled `event_handle`, so `raw_op` is exclusively ours.
            let op = unsafe { Box::from_raw(raw_op) };
            // SAFETY: `pipe` and `&raw const op.overlapped` are valid; `bwait = 0`.
            let gor_ok = unsafe {
                GetOverlappedResult(pipe, &raw const op.overlapped, &raw mut bytes_written, 0)
            };
            if gor_ok == 0 {
                // SAFETY: `GetLastError` reads the calling thread's last-error slot.
                return Err(unsafe { GetLastError() });
            }
            if bytes_written == 0 {
                set_win32_last_error(ERROR_BROKEN_PIPE);
                return Err(ERROR_BROKEN_PIPE);
            }
            offset += bytes_written as usize;
            #[cfg(feature = "ipc-testing")]
            {
                bytes_submitted = bytes_submitted.saturating_add(bytes_written);
            }
            continue;
        }

        // Synchronous completion on overlapped handle.
        // SAFETY: `WriteFile` returned non-zero, so no IRP remains pending for `raw_op`.
        let _op = unsafe { Box::from_raw(raw_op) };
        if bytes_written == 0 {
            set_win32_last_error(ERROR_BROKEN_PIPE);
            return Err(ERROR_BROKEN_PIPE);
        }
        offset += bytes_written as usize;
        #[cfg(feature = "ipc-testing")]
        {
            bytes_submitted = bytes_submitted.saturating_add(bytes_written);
        }
    }

    Ok(())
}

fn make_frame_header(message_type: u16, payload_len: usize) -> Option<FrameHeader> {
    let total_length_u64 = (FRAME_HEADER_SIZE as u64).checked_add(payload_len as u64)?;
    if total_length_u64 > u64::from(K_MAX_FRAME_SIZE) {
        return None;
    }
    Some(FrameHeader::new(
        total_length_u64 as u32,
        K_CURRENT_STRUCT_VERSION,
        message_type,
    ))
}

fn allocate_payload_buffer(header: &FrameHeader) -> Result<Vec<u8>, FrameReadStatus> {
    let Some(payload_len) = header.payload_len() else {
        set_win32_last_error(ERROR_INVALID_DATA);
        return Err(FrameReadStatus::InvalidFrame(
            FrameValidation::RejectedOversizedFrame,
        ));
    };
    let mut payload = Vec::new();
    if payload.try_reserve_exact(payload_len).is_err() {
        set_win32_last_error(ERROR_NOT_ENOUGH_MEMORY);
        return Err(FrameReadStatus::ResourceFailure);
    }
    payload.resize(payload_len, 0);
    Ok(payload)
}

/// Reads one frame from a synchronous (non-overlapped) pipe handle.
#[must_use]
pub fn read_frame(pipe: &impl AsHandle) -> Option<ReceivedFrame> {
    let (status, frame) = read_frame_detailed(pipe);
    if status.is_ok() { frame } else { None }
}

/// Reads one frame from a synchronous pipe handle with explicit [`FrameReadStatus`].
#[must_use]
pub fn read_frame_detailed(pipe: &impl AsHandle) -> (FrameReadStatus, Option<ReceivedFrame>) {
    read_frame_detailed_with_validator(pipe, validate_header_generic)
}

/// Reads one frame from a synchronous pipe handle, validating the header with
/// `validator` before allocating `payload`.
#[must_use]
pub fn read_frame_detailed_with_validator<F>(
    pipe: &impl AsHandle,
    validator: F,
) -> (FrameReadStatus, Option<ReceivedFrame>)
where
    F: Fn(&FrameHeader) -> FrameValidation,
{
    let pipe_raw = pipe.as_handle().as_raw_handle();
    let mut hdr_buf = [0u8; FRAME_HEADER_SIZE];
    let hdr_status = read_exact_sync(pipe_raw, &mut hdr_buf);
    if !hdr_status.is_ok() {
        return (hdr_status, None);
    }

    let header = FrameHeader::from_le_bytes(hdr_buf);
    if !is_frame_length_valid(header.total_length) {
        set_win32_last_error(ERROR_INVALID_DATA);
        return (
            FrameReadStatus::InvalidFrame(FrameValidation::RejectedOversizedFrame),
            None,
        );
    }
    let validation = validator(&header);
    if validation != FrameValidation::Valid {
        set_win32_last_error(ERROR_INVALID_DATA);
        return (FrameReadStatus::InvalidFrame(validation), None);
    }

    let mut payload = match allocate_payload_buffer(&header) {
        Ok(buf) => buf,
        Err(status) => return (status, None),
    };

    if !payload.is_empty() {
        let payload_status = read_exact_sync(pipe_raw, &mut payload);
        if !payload_status.is_ok() {
            return (payload_status, None);
        }
    }

    set_win32_last_error(ERROR_SUCCESS);
    (FrameReadStatus::Ok, Some(ReceivedFrame { header, payload }))
}

/// Reads one frame from an overlapped pipe handle, returning `None` on failure or timeout.
#[must_use]
pub fn read_frame_overlapped(
    pipe: &impl AsHandle,
    shutdown_event: Option<&EventGuard>,
    deadline: Option<Instant>,
) -> Option<ReceivedFrame> {
    let (status, frame) = read_frame_overlapped_detailed(pipe, shutdown_event, deadline);
    if status.is_ok() { frame } else { None }
}

/// Reads one frame from an overlapped pipe handle with explicit [`FrameReadStatus`].
#[must_use]
pub fn read_frame_overlapped_detailed(
    pipe: &impl AsHandle,
    shutdown_event: Option<&EventGuard>,
    deadline: Option<Instant>,
) -> (FrameReadStatus, Option<ReceivedFrame>) {
    read_frame_overlapped_detailed_with_validator(
        pipe,
        shutdown_event,
        deadline,
        validate_header_generic,
    )
}

/// Reads one frame from an overlapped pipe handle, checking `is_frame_length_valid`
/// and `validator` before allocating `payload`.
#[must_use]
pub fn read_frame_overlapped_detailed_with_validator<F>(
    pipe: &impl AsHandle,
    shutdown_event: Option<&EventGuard>,
    deadline: Option<Instant>,
    validator: F,
) -> (FrameReadStatus, Option<ReceivedFrame>)
where
    F: Fn(&FrameHeader) -> FrameValidation,
{
    let pipe_raw = pipe.as_handle().as_raw_handle();
    let mut hdr_buf = [0u8; FRAME_HEADER_SIZE];
    let hdr_status = read_exact_overlapped(pipe_raw, &mut hdr_buf, shutdown_event, deadline);
    if !hdr_status.is_ok() {
        match hdr_status {
            FrameReadStatus::Timeout => set_win32_last_error(ERROR_TIMEOUT),
            FrameReadStatus::Cancelled => set_win32_last_error(ERROR_OPERATION_ABORTED),
            FrameReadStatus::Disconnected => {
                // SAFETY: `GetLastError` reads the calling thread's last-error slot.
                let last = unsafe { GetLastError() };
                if last == ERROR_TIMEOUT {
                    set_win32_last_error(ERROR_OPERATION_ABORTED);
                } else if last == 0 {
                    set_win32_last_error(ERROR_BROKEN_PIPE);
                }
            }
            _ => {}
        }
        return (hdr_status, None);
    }

    let header = FrameHeader::from_le_bytes(hdr_buf);
    if !is_frame_length_valid(header.total_length) {
        set_win32_last_error(ERROR_INVALID_DATA);
        return (
            FrameReadStatus::InvalidFrame(FrameValidation::RejectedOversizedFrame),
            None,
        );
    }
    let validation = validator(&header);
    if validation != FrameValidation::Valid {
        set_win32_last_error(ERROR_INVALID_DATA);
        return (FrameReadStatus::InvalidFrame(validation), None);
    }

    let mut payload = match allocate_payload_buffer(&header) {
        Ok(buf) => buf,
        Err(status) => return (status, None),
    };

    if !payload.is_empty() {
        let payload_status =
            read_exact_overlapped(pipe_raw, &mut payload, shutdown_event, deadline);
        if !payload_status.is_ok() {
            if payload_status == FrameReadStatus::Timeout {
                // Post-header timeout compromises byte-stream framing; report Disconnected.
                set_win32_last_error(ERROR_OPERATION_ABORTED);
                return (FrameReadStatus::Disconnected, None);
            }
            if payload_status == FrameReadStatus::Cancelled {
                set_win32_last_error(ERROR_OPERATION_ABORTED);
            }
            return (payload_status, None);
        }
    }

    set_win32_last_error(ERROR_SUCCESS);
    (FrameReadStatus::Ok, Some(ReceivedFrame { header, payload }))
}

/// Writes a complete frame (header + payload) to a synchronous pipe handle.
#[must_use]
pub fn write_frame(pipe: &impl AsHandle, message_type: u16, payload: &[u8]) -> bool {
    let Some(header) = make_frame_header(message_type, payload.len()) else {
        set_win32_last_error(ERROR_INVALID_PARAMETER);
        return false;
    };
    let pipe_raw = pipe.as_handle().as_raw_handle();
    let hdr_bytes = header.to_le_bytes();
    if !write_exact_sync(pipe_raw, &hdr_bytes) {
        return false;
    }
    if !payload.is_empty() && !write_exact_sync(pipe_raw, payload) {
        return false;
    }
    true
}

/// Writes a zero-payload frame to a synchronous pipe handle.
#[must_use]
pub fn write_frame_empty(pipe: &impl AsHandle, message_type: u16) -> bool {
    write_frame(pipe, message_type, &[])
}

/// Writes a complete frame (header + payload) to an overlapped pipe handle,
/// returning the Win32 error code on failure.
pub fn write_frame_overlapped_result(
    pipe: &impl AsHandle,
    message_type: u16,
    payload: &[u8],
    shutdown_event: Option<&EventGuard>,
    deadline: Option<Instant>,
) -> Result<(), u32> {
    let Some(header) = make_frame_header(message_type, payload.len()) else {
        set_win32_last_error(ERROR_INVALID_PARAMETER);
        return Err(ERROR_INVALID_PARAMETER);
    };

    let mut frame = Vec::new();
    let total_len = FRAME_HEADER_SIZE + payload.len();
    if frame.try_reserve_exact(total_len).is_err() {
        set_win32_last_error(ERROR_NOT_ENOUGH_MEMORY);
        return Err(ERROR_NOT_ENOUGH_MEMORY);
    }
    frame.extend_from_slice(&header.to_le_bytes());
    frame.extend_from_slice(payload);

    let pipe_raw = pipe.as_handle().as_raw_handle();
    write_exact_overlapped(pipe_raw, &frame, shutdown_event, deadline)
}

/// Writes a complete frame (header + payload) to an overlapped pipe handle.
#[must_use]
pub fn write_frame_overlapped(
    pipe: &impl AsHandle,
    message_type: u16,
    payload: &[u8],
    shutdown_event: Option<&EventGuard>,
    deadline: Option<Instant>,
) -> bool {
    write_frame_overlapped_result(pipe, message_type, payload, shutdown_event, deadline).is_ok()
}

/// Writes a zero-payload frame to an overlapped pipe handle.
#[must_use]
pub fn write_frame_overlapped_empty(
    pipe: &impl AsHandle,
    message_type: u16,
    shutdown_event: Option<&EventGuard>,
    deadline: Option<Instant>,
) -> bool {
    write_frame_overlapped(pipe, message_type, &[], shutdown_event, deadline)
}

#[cfg(feature = "ipc-testing")]
pub mod testing {
    //! Deterministic fault-injection hooks for overlapped framing and quarantine tests.

    use super::{
        FORCE_QUARANTINE_NEXT_CANCEL_FOR_TESTING, QUARANTINE,
        WRITE_FAILURE_AFTER_BYTES_FOR_TESTING, reap_quarantined_locked,
    };

    /// Arms the next overlapped frame write on the current thread to emit at most
    /// `byte_count` bytes before failing with `ERROR_WRITE_FAULT`.
    pub fn fail_next_overlapped_frame_write_after_bytes(byte_count: u32) {
        WRITE_FAILURE_AFTER_BYTES_FOR_TESTING.set(Some(byte_count));
    }

    /// Forces the next overlapped cancellation on the current thread to skip `CancelIoEx`
    /// and time out its grace wait immediately, pushing the live IRP into the quarantine.
    pub fn force_next_overlapped_cancel_to_quarantine(enable: bool) {
        FORCE_QUARANTINE_NEXT_CANCEL_FOR_TESTING.set(enable);
    }

    /// Returns the number of overlapped operations currently held in the process-wide
    /// quarantine.
    #[must_use]
    pub fn quarantined_operation_count() -> usize {
        QUARANTINE.lock().len()
    }

    /// Attempts to reap completed operations from the quarantine and returns the number
    /// of reclaimed entries.
    pub fn reap_quarantined_operations() -> usize {
        let mut guard = QUARANTINE.lock();
        reap_quarantined_locked(&mut guard)
    }

    /// Clears all thread-local testing hooks on the current thread.
    pub fn reset_testing_hooks() {
        WRITE_FAILURE_AFTER_BYTES_FOR_TESTING.set(None);
        FORCE_QUARANTINE_NEXT_CANCEL_FOR_TESTING.set(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    use std::time::Duration;

    use ff_protocol::frame::validate_frame;
    use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED, OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
        PIPE_TYPE_BYTE, PIPE_WAIT,
    };

    use crate::handle::OwnedHandle;
    use crate::pipe_listener::PipeListener;

    static PIPE_SEQ: AtomicU64 = AtomicU64::new(1);

    fn unique_pipe_name(tag: &str) -> String {
        let seq = PIPE_SEQ.fetch_add(1, Ordering::Relaxed);
        format!(
            r"\\.\pipe\FastFiles.IpcTest.{tag}.{}.{seq}",
            std::process::id()
        )
    }

    fn encode_wide_nul(s: &str) -> Vec<u16> {
        let mut wide: Vec<u16> = OsStr::new(s).encode_wide().collect();
        wide.push(0);
        wide
    }

    fn connect_client(pipe_name: &str, overlapped: bool) -> OwnedHandle {
        let wide = encode_wide_nul(pipe_name);
        let flags = FILE_ATTRIBUTE_NORMAL | if overlapped { FILE_FLAG_OVERLAPPED } else { 0 };
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            // SAFETY: `wide` is NUL-terminated UTF-16 and all arguments follow Win32 `CreateFileW` ABI.
            let raw = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    ptr::null(),
                    OPEN_EXISTING,
                    flags,
                    ptr::null_mut(),
                )
            };
            // SAFETY: `CreateFileW` returned a newly opened client pipe handle or `INVALID_HANDLE_VALUE`.
            if let Some(handle) = unsafe { OwnedHandle::from_raw(raw) } {
                return handle;
            }
            assert!(
                Instant::now() < deadline,
                "CreateFileW timed out for test pipe {pipe_name}"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn create_sync_server_pipe(pipe_name: &str) -> OwnedHandle {
        let wide = encode_wide_nul(pipe_name);
        // SAFETY: `wide` is NUL-terminated UTF-16 and parameters match Win32 `CreateNamedPipeW`.
        let raw = unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                64 * 1024,
                64 * 1024,
                0,
                ptr::null(),
            )
        };
        // SAFETY: `CreateNamedPipeW` returned a newly created server pipe handle.
        unsafe { OwnedHandle::from_raw(raw) }.expect("CreateNamedPipeW failed for sync test pipe")
    }

    #[test]
    fn sync_round_trip_and_empty_frame() {
        let name = unique_pipe_name("sync");
        let server = create_sync_server_pipe(&name);
        let name_for_client = name.clone();
        let client_thread = thread::spawn(move || {
            let client = connect_client(&name_for_client, false);
            assert!(write_frame(&client, 12, &[1, 2, 3, 4]));
            assert!(write_frame_empty(&client, 13));
        });

        // SAFETY: `server` is a valid synchronous named pipe handle.
        let connected = unsafe { ConnectNamedPipe(server.as_raw(), ptr::null_mut()) };
        if connected == 0 {
            // SAFETY: `GetLastError` reads the calling thread's last-error slot.
            let err = unsafe { GetLastError() };
            assert_eq!(err, windows_sys::Win32::Foundation::ERROR_PIPE_CONNECTED);
        }

        let f1 = read_frame(&server).expect("expected first sync frame");
        assert_eq!(f1.header.message_type, 12);
        assert_eq!(f1.payload, vec![1, 2, 3, 4]);

        let (s2, f2) = read_frame_detailed(&server);
        assert_eq!(s2, FrameReadStatus::Ok);
        let f2 = f2.expect("expected second sync frame");
        assert_eq!(f2.header.message_type, 13);
        assert!(f2.payload.is_empty());

        client_thread.join().expect("client thread panicked");
    }

    #[test]
    fn overlapped_round_trip_and_pre_allocation_header_rejection() {
        let name = unique_pipe_name("ov_bounds");
        let listener = PipeListener::new();
        listener
            .start_with_shutdown(&name, None, 4, |pipe, shutdown| {
                let deadline = Some(Instant::now() + Duration::from_secs(5));
                loop {
                    let (status, frame) = read_frame_overlapped_detailed_with_validator(
                        &pipe,
                        Some(&shutdown),
                        deadline,
                        validate_frame,
                    );
                    if status == FrameReadStatus::Ok {
                        let frame = frame.expect("Ok status must yield frame");
                        let _ = write_frame_overlapped(
                            &pipe,
                            frame.header.message_type,
                            &frame.payload,
                            Some(&shutdown),
                            deadline,
                        );
                    } else {
                        break;
                    }
                }
            })
            .expect("listener failed to start");

        // 1) Valid round-trip
        {
            let client = connect_client(&name, true);
            let deadline = Some(Instant::now() + Duration::from_secs(5));
            assert!(write_frame_overlapped(
                &client,
                12,
                &[0xAA, 0xBB, 0xCC],
                None,
                deadline
            ));
            let reply = read_frame_overlapped(&client, None, deadline).expect("expected reply");
            assert_eq!(reply.header.message_type, 12);
            assert_eq!(reply.payload, vec![0xAA, 0xBB, 0xCC]);
        }

        // 2) Oversized header (u32::MAX) rejected without allocating payload
        {
            let client = connect_client(&name, true);
            let bad = FrameHeader::new(u32::MAX, K_CURRENT_STRUCT_VERSION, 12).to_le_bytes();
            assert_eq!(
                write_exact_overlapped(client.as_raw(), &bad, None, None),
                Ok(())
            );
            let (status, frame) = read_frame_overlapped_detailed(
                &client,
                None,
                Some(Instant::now() + Duration::from_secs(2)),
            );
            assert_ne!(status, FrameReadStatus::Ok);
            assert!(frame.is_none());
        }

        // 3) Bad struct version rejected
        {
            let client = connect_client(&name, true);
            let bad = FrameHeader::new(FRAME_HEADER_SIZE as u32, 99, 12).to_le_bytes();
            assert_eq!(
                write_exact_overlapped(client.as_raw(), &bad, None, None),
                Ok(())
            );
            let (status, _) = read_frame_overlapped_detailed(
                &client,
                None,
                Some(Instant::now() + Duration::from_secs(2)),
            );
            assert_ne!(status, FrameReadStatus::Ok);
        }

        listener.stop();
    }

    #[test]
    fn overlapped_idle_timeout_vs_post_header_timeout() {
        let name = unique_pipe_name("timeouts");
        let listener = PipeListener::new();
        listener
            .start_with_shutdown(&name, None, 4, |pipe, shutdown| {
                let deadline = Some(Instant::now() + Duration::from_secs(5));
                let _ = read_frame_overlapped_detailed(&pipe, Some(&shutdown), deadline);
            })
            .expect("listener failed to start");

        // Idle timeout -> FrameReadStatus::Timeout
        {
            let client = connect_client(&name, true);
            let (status, frame) = read_frame_overlapped_detailed(
                &client,
                None,
                Some(Instant::now() + Duration::from_millis(40)),
            );
            assert_eq!(status, FrameReadStatus::Timeout);
            assert!(frame.is_none());
        }

        listener.stop();

        // Post-header timeout -> FrameReadStatus::Disconnected (never Timeout)
        let name2 = unique_pipe_name("post_hdr");
        let (hdr_sent_tx, hdr_sent_rx) = std::sync::mpsc::channel();
        let listener2 = PipeListener::new();
        listener2
            .start_with_shutdown(&name2, None, 2, move |pipe, shutdown| {
                let hdr = FrameHeader::new(
                    (FRAME_HEADER_SIZE + 64) as u32,
                    K_CURRENT_STRUCT_VERSION,
                    12,
                )
                .to_le_bytes();
                let _ = write_exact_overlapped(pipe.as_raw(), &hdr, Some(&shutdown), None);
                let _ = hdr_sent_tx.send(());
                // Hold the pipe open without sending the 64-byte payload.
                let _ = shutdown.wait(5000);
            })
            .expect("listener2 failed to start");

        let client = connect_client(&name2, true);
        hdr_sent_rx.recv().expect("server sent header");
        let (status, frame) = read_frame_overlapped_detailed(
            &client,
            None,
            Some(Instant::now() + Duration::from_millis(60)),
        );
        assert_eq!(
            status,
            FrameReadStatus::Disconnected,
            "post-header timeout must return Disconnected"
        );
        assert!(frame.is_none());
        listener2.stop();
    }

    #[cfg(feature = "ipc-testing")]
    #[test]
    fn fault_injection_partial_write_and_quarantine_cap() {
        static QUARANTINE_TEST_LOCK: Mutex<()> = Mutex::new(());
        let _guard = QUARANTINE_TEST_LOCK.lock();
        testing::reset_testing_hooks();

        // 1) Partial-header write fault -> reader gets Disconnected
        let name = unique_pipe_name("partial_hdr");
        let partial_written =
            std::sync::Arc::new(EventGuard::new_manual_reset(false).expect("partial event"));
        let partial_wait = std::sync::Arc::clone(&partial_written);
        let (status_tx, status_rx) = std::sync::mpsc::channel();
        let listener = PipeListener::new();
        listener
            .start_with_shutdown(&name, None, 2, move |pipe, shutdown| {
                assert_eq!(partial_wait.wait(2000), WAIT_OBJECT_0);
                let (status, _) = read_frame_overlapped_detailed(
                    &pipe,
                    Some(&shutdown),
                    Some(Instant::now() + Duration::from_millis(60)),
                );
                let _ = status_tx.send(status);
            })
            .expect("listener failed");

        let client = connect_client(&name, true);
        testing::fail_next_overlapped_frame_write_after_bytes(4);
        assert!(!write_frame_overlapped(
            &client,
            12,
            &[1, 2, 3, 4],
            None,
            Some(Instant::now() + Duration::from_secs(2))
        ));
        partial_written.set().expect("signal partial write");
        let status = status_rx.recv().expect("reader status");
        assert_eq!(status, FrameReadStatus::Disconnected);
        drop(client);
        listener.stop();

        // 2) Quarantine push + reap + bounded 32-entry cap
        let _ = testing::reap_quarantined_operations();
        let mut listeners = Vec::new();
        let mut clients = Vec::new();
        for idx in 0..34 {
            let qname = unique_pipe_name(&format!("q_{idx}"));
            let qlistener = PipeListener::new();
            qlistener
                .start_with_shutdown(&qname, None, 1, |_pipe, shutdown| {
                    let _ = shutdown.wait(5000);
                })
                .expect("qlistener start");
            let qclient = connect_client(&qname, true);
            testing::force_next_overlapped_cancel_to_quarantine(true);
            let (qstatus, _) = read_frame_overlapped_detailed(
                &qclient,
                None,
                Some(Instant::now() + Duration::from_millis(5)),
            );
            assert_eq!(qstatus, FrameReadStatus::Disconnected);
            listeners.push(qlistener);
            clients.push(qclient);
        }
        assert!(testing::quarantined_operation_count() <= K_MAXIMUM_QUARANTINED_OPERATIONS);
        assert_eq!(
            testing::quarantined_operation_count(),
            K_MAXIMUM_QUARANTINED_OPERATIONS
        );

        drop(clients);
        for l in listeners {
            l.stop();
        }
        let _ = testing::reap_quarantined_operations();
        assert_eq!(testing::quarantined_operation_count(), 0);
        testing::reset_testing_hooks();
    }
}
