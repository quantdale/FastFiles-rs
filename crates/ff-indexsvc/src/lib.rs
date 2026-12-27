//! Privileged stateless NTFS MFT/USN relay service (`FastFilesIndexSvc`).

pub mod client_authentication {}
pub mod connection_registry {}
pub mod privilege_verification {}
pub mod service_connection {}
pub mod staleness_monitor {}
pub mod usn_journal_reader {}
pub mod volume_enumeration {}
pub mod volume_scanner {}
