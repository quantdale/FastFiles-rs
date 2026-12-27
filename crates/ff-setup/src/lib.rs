//! Security descriptors, ACLs, Authenticode pinning, package trust, and setup helpers.

pub mod authenticode {}
pub mod group_setup {}
pub mod hardened_directory {}
pub mod identifiers {}
pub mod install_dir_acl {}
pub mod package_trust {}
pub mod peer_image_match {}
pub mod pinned_signatures {
    include!(concat!(env!("OUT_DIR"), "/pinned_signatures.rs"));
}
pub mod scheduled_task {}
pub mod security_descriptors {}
pub mod service_registration {}

/// True when built with `ff-setup/release-test` for unsigned test artifacts.
pub const IS_RELEASE_TEST_BUILD: bool = cfg!(feature = "release-test");

/// Returns `true` iff both `FastFilesEngine` and `FastFilesIndexSvc` Authenticode
/// SHA-1 leaf thumbprints are configured to non-zero values.
pub fn are_pinned_signatures_configured() -> bool {
    pinned_signatures::ENGINE_SIGNATURE_THUMBPRINT
        .iter()
        .any(|&b| b != 0)
        && pinned_signatures::INDEX_SVC_SIGNATURE_THUMBPRINT
            .iter()
            .any(|&b| b != 0)
}
