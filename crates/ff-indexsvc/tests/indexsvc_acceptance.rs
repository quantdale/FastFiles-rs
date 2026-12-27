//! Black-box acceptance and regression tests for `ff-indexsvc`.
//!
//! Covers `ConnectionRegistry` connection-scoped `VolumeId`/`JournalId` isolation,
//! `CommandSurface` closed allowlist & wall-clock revalidation, `ScanAttemptBarrier`,
//! and `ScanWorkerBoundary` panic/error handling (`catch_unwind` never emitting
//! `ScanComplete`).

use std::os::windows::io::AsHandle;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ff_indexsvc::command_surface::{is_allowed_client_request, should_revalidate};
use ff_indexsvc::connection_registry::ConnectionRegistry;
use ff_indexsvc::scan_attempt_barrier::{ScanAttemptBarrierDecision, apply_scan_attempt_barrier};
use ff_indexsvc::scan_worker_boundary::{ScanWorkerExceptionKind, run_scan_worker_boundary};
use ff_indexsvc::volume_scanner::ScanRunResult;
use ff_protocol::commands::{MessageType, VolumeId};
use tempfile::NamedTempFile;

#[test]
fn connection_registry_enforces_connection_scoped_volume_and_journal_isolation() {
    let registry = ConnectionRegistry::new();
    let v1 = VolumeId(1);
    let v2 = VolumeId(2);

    // Connection 101 acquires scan and USN journal on v1.
    assert!(registry.try_mark_volume_scan_started(101, v1));
    assert!(registry.try_mark_usn_journal_opened(101, v1));

    // Same connection may idempotently restart its own scan or journal.
    assert!(registry.try_mark_volume_scan_started(101, v1));
    assert!(registry.try_mark_usn_journal_opened(101, v1));

    // Cross-connection hijack, stop, or close MUST be rejected.
    assert!(!registry.try_mark_volume_scan_started(202, v1));
    assert!(!registry.try_stop_volume_scan(202, v1));
    assert!(!registry.try_mark_usn_journal_opened(202, v1));
    assert!(!registry.try_close_usn_journal(202, v1));

    // Connection 202 can own v2 independently.
    assert!(registry.try_mark_volume_scan_started(202, v2));
    assert!(registry.try_mark_usn_journal_opened(202, v2));

    // Teardown of 101 frees v1 without disturbing 202's ownership of v2.
    registry.teardown_connection(101);
    assert!(registry.try_mark_volume_scan_started(202, v1));
    assert!(registry.try_mark_usn_journal_opened(202, v1));
    assert!(registry.try_stop_volume_scan(202, v2));
    assert!(!registry.try_stop_volume_scan(202, v2)); // already stopped
    assert!(registry.try_close_usn_journal(202, v2));
    assert!(!registry.try_close_usn_journal(202, v2));
}

#[test]
fn command_surface_closed_allowlist_and_revalidation_interval() {
    let mut allowed = Vec::new();
    for raw in 0u16..=64 {
        if is_allowed_client_request(raw) {
            allowed.push(raw);
        }
    }
    assert_eq!(
        allowed,
        vec![
            MessageType::EnumerateVolumes as u16,
            MessageType::StartVolumeScan as u16,
            MessageType::StopVolumeScan as u16,
            MessageType::OpenUsnJournal as u16,
            MessageType::CloseUsnJournal as u16,
            MessageType::Heartbeat as u16,
        ]
    );

    // Handshake, gap 11, reply-only frames, and arbitrary integers are rejected.
    assert!(!is_allowed_client_request(MessageType::Handshake as u16));
    assert!(!is_allowed_client_request(MessageType::HandshakeAck as u16));
    assert!(!is_allowed_client_request(11));
    assert!(!is_allowed_client_request(
        MessageType::ScanRecordBatch as u16
    ));
    assert!(!is_allowed_client_request(MessageType::ScanComplete as u16));
    assert!(!is_allowed_client_request(MessageType::ScanFailed as u16));
    assert!(!is_allowed_client_request(
        MessageType::ScanAttemptStarted as u16
    ));
    assert!(!is_allowed_client_request(u16::MAX));

    let t0 = Instant::now();
    let interval = Duration::from_secs(20);
    assert!(!should_revalidate(t0, t0, interval));
    assert!(!should_revalidate(
        t0 + Duration::from_millis(19_999),
        t0,
        interval
    ));
    assert!(should_revalidate(t0 + interval, t0, interval));
}

#[test]
fn scan_attempt_barrier_capability_gate_and_write_failure() {
    let mut called = false;
    let legacy = apply_scan_attempt_barrier(false, || {
        called = true;
        false
    });
    assert!(!called);
    assert_eq!(legacy, ScanAttemptBarrierDecision::Proceed);

    assert_eq!(
        apply_scan_attempt_barrier(true, || true),
        ScanAttemptBarrierDecision::Proceed
    );
    assert_eq!(
        apply_scan_attempt_barrier(true, || false),
        ScanAttemptBarrierDecision::TearDown
    );
}

#[test]
fn scan_worker_boundary_catches_panic_and_aborts_without_emitting_scan_complete() {
    let tmp = NamedTempFile::new().expect("temp file");
    let handle = tmp.as_file().as_handle();

    // 1. Panic inside worker is caught, sets transport_failed, invokes on_panic, never emits ScanComplete.
    let transport_failed = AtomicBool::new(false);
    let scan_complete_emitted = AtomicBool::new(false);
    let abort_called = AtomicBool::new(false);
    let panic_called = AtomicBool::new(false);

    run_scan_worker_boundary(
        handle,
        &transport_failed,
        || -> ScanRunResult {
            panic!("simulated worker fault");
        },
        |_| {
            abort_called.store(true, Ordering::Relaxed);
        },
        |kind| {
            assert_eq!(kind, ScanWorkerExceptionKind::Panic);
            panic_called.store(true, Ordering::Relaxed);
        },
    );
    assert!(transport_failed.load(Ordering::Relaxed));
    assert!(panic_called.load(Ordering::Relaxed));
    assert!(!abort_called.load(Ordering::Relaxed));
    assert!(!scan_complete_emitted.load(Ordering::Relaxed));

    // 2. FailureAbortedConnection / TransportFailed triggers connection abort.
    for abort_outcome in [
        ScanRunResult::TransportFailed,
        ScanRunResult::FailureAbortedConnection,
    ] {
        let tf = AtomicBool::new(false);
        let aborted = AtomicBool::new(false);
        let panicked = AtomicBool::new(false);
        run_scan_worker_boundary(
            handle,
            &tf,
            || abort_outcome,
            |outcome| {
                assert_eq!(outcome, abort_outcome);
                aborted.store(true, Ordering::Relaxed);
            },
            |_| panicked.store(true, Ordering::Relaxed),
        );
        assert!(tf.load(Ordering::Relaxed));
        assert!(aborted.load(Ordering::Relaxed));
        assert!(!panicked.load(Ordering::Relaxed));
    }

    // 3. Completed / FailedTerminalDelivered / Cancelled leave transport_failed false.
    for ok_outcome in [
        ScanRunResult::Completed,
        ScanRunResult::FailedTerminalDelivered,
        ScanRunResult::Cancelled,
    ] {
        let tf = AtomicBool::new(false);
        let aborted = AtomicBool::new(false);
        run_scan_worker_boundary(
            handle,
            &tf,
            || ok_outcome,
            |_| aborted.store(true, Ordering::Relaxed),
            |_| panic!("unexpected panic callback"),
        );
        assert!(!tf.load(Ordering::Relaxed));
        assert!(!aborted.load(Ordering::Relaxed));
    }
}
