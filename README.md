> [!WARNING]
> **Deprecated & Archived:** This `FastFiles-rs` repository is no longer maintained.
> Active development has moved to **[FastFiles+](https://github.com/quantdale/FastFilesPlus)**, which builds on this stack with the ported C++ algorithmic, SIMD, low-RSS, and UX improvements.

# FastFiles (Rust)

A Windows-native, Rust-first reimplementation of **FastFiles** — a high-speed persistent NTFS file manager built around a strict three-process privilege split, generation-versioned memory-mapped directory snapshots, and hardware-accelerated Direct2D/DirectComposition rendering.

## Architecture & Tech Stack

FastFiles is built **directly on native Windows APIs in Rust** (no Electron, no WebView, no `egui`, no `Fyne`):

- **UI & Graphics (`ff-ui`, `ff-ui-win32`, `ff-ui-core`)**:
  - Native Win32 (`HWND`) shell with **Direct3D 11 + Direct2D 1.1 + DirectWrite + DirectComposition** and **DWM Mica Alt** backdrop via Microsoft's official `windows` and `windows-sys` crates.
  - Pure-safe Rust (`#![forbid(unsafe_code)]`) headless state, layout, theme tokens, and interaction core in `ff-ui-core`.
  - Reads immutable generation-named memory-mapped directory snapshots in-process (zero IPC per keystroke) and **never** links `ff-indexstore`.
- **Index Engine (`ff-engine`, `ff-indexstore`, `ff-search`)**:
  - Unprivileged per-logon-session owner of the durable SQLite WAL + FTS5 trigram index (`rusqlite` bundled), in-memory projection, degraded-mode directory enumeration/watching (`FindFirstFileExW` / `ReadDirectoryChangesW`), background volume crawler, and memory-mapped snapshot publisher.
  - Lock-free, multi-core UFFS-inspired `CompactSearchIndex` (flat 72-byte records with direct `parent_idx` links, CSR trigram/extension/children arrays, lazy `DirCache` path resolution, and an atomic checksummed `fastfiles.ffidx` binary cache for sub-200ms cold-start readiness and sub-millisecond to low-single-digit-millisecond search across 700k+ files).
- **Privileged NTFS Broker (`ff-indexsvc`, `ff-ntfs-parser`)**:
  - Constrained stateless `LocalSystem` Windows service relaying raw NTFS MFT/USN bytes over an authenticated named pipe.
  - `#![forbid(unsafe_code)]` untrusted NTFS record parser (`ff-ntfs-parser`) forwarding only `$STANDARD_INFORMATION` and `$FILE_NAME` metadata (never `$DATA`).
- **IPC, Protocol, & Setup (`ff-protocol`, `ff-ipc`, `ff-setup`, `ff-installer`, `ff-probe`)**:
  - Closed fixed command protocol (`kMaxFrameSize` bounds enforced before allocation), symmetric peer image-path + pinned Authenticode verification, fail-closed production release pins, and DLL search-order hardening (`SetDefaultDllDirectories`).
  - Pure-Rust archive inspection/extraction (`zip`, `tar`, `flate2`).

### Workspace Crates (13)

| Crate | Role |
|---|---|
| `ff-protocol` | Wire frames, closed command enums, snapshot format, settings, diagnostics |
| `ff-ntfs-parser` | `#![forbid(unsafe_code)]` NTFS MFT & USN parser |
| `ff-ipc` | Hardened overlapped named-pipe framing, ACLs, peer & Authenticode verification |
| `ff-setup` | SCM / ACL / scheduled task setup helpers and build-time signature pin enforcement |
| `ff-indexstore` | Durable SQLite WAL + FTS5 trigram store and in-memory projection |
| `ff-search` | Query parser, filters (`size:`, `ext:`, `type:`, `modified:`, regex, fuzzy), ranking |
| `ff-indexsvc` | Privileged `FastFilesIndexSvc` Windows service binary |
| `ff-engine` | Unprivileged `FastFilesEngine` per-session engine binary |
| `ff-installer` | `FastFilesSetup` installer driver binary |
| `ff-probe` | Diagnostic probe binary (`fftest`) |
| `ff-ui-core` | `#![forbid(unsafe_code)]` Fluent theme tokens, layout, state, and controllers |
| `ff-ui-win32` | Safe wrappers over D3D11/D2D1/DirectWrite/DirectComposition, DWM Mica Alt, UIA, Shell |
| `ff-ui` | `FastFiles` desktop shell binary (Home, Column/Details/Icons, Gallery, Search, Storage Analysis, Disk Map, Settings) |

## Operating Modes

1. **Degraded / Folder-Watch Mode (default without privileged service)**:
   - Works out of the box with no elevation or certificate installation.
   - Uses unprivileged directory enumeration, `ReadDirectoryChangesW` live watching, background volume crawling into SQLite, and instant/fallback search.
2. **Privileged NTFS Service Mode (`FastFilesIndexSvc`)**:
   - Production `release` builds fail closed unless Authenticode signing thumbprints are provisioned at build time (`FASTFILES_ENGINE_SIGNATURE_THUMBPRINT` / `FASTFILES_INDEX_SVC_SIGNATURE_THUMBPRINT`).
   - Unsigned `release-test` builds are strictly for local development and testing (`--profile release-test --features ff-setup/release-test`).

## Building & Verification

Requires Windows 10/11 (x64) and Rust 1.98+ (Edition 2024).

```powershell
# Policy checks (UI/store isolation, forbid(unsafe_code), rustfmt, clippy -D warnings, git diff --check)
.\dev.ps1 check

# Full workspace test suite (including IPC pipe tests)
cargo test --workspace --features ff-ipc/ipc-testing

# Local unsigned release-test binaries (target\release-test\FastFiles.exe + FastFilesEngine.exe)
.\dev.ps1 build -Profile release-test
```

To run locally, keep `FastFiles.exe` and `FastFilesEngine.exe` in the same directory so the UI can launch its companion session engine.
