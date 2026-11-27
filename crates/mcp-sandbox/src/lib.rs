//! SuperBrain M8.2: `mcp-sandbox` — concrete Windows OS enforcement for
//! external MCP server child processes.
//!
//! **Dependency boundary (frozen, per M8 architecture decision)**: this
//! crate never depends on `brain-api`, `storage`, `mcp-server`, or
//! `mcp-client`. It knows nothing about MCP's protocol, authorization
//! policy, or proposal/write model — only how to confine an already-
//! authorized process launch at the Windows OS level. `mcp-client-cli`
//! (and any future composition root) depends on this crate AND
//! `mcp-client` separately, translating `mcp-client`'s policy decisions
//! (`ApprovalPolicy`/`ScopeLimits`) into this crate's own
//! [`SandboxRequest`] explicitly — no shared type between the two.
//!
//! **M8 v1 Windows backend decision**: raw AppContainer + creation-time
//! Job Object + explicit trusted ACL realization. `Experimental_
//! CreateProcessInSandbox` (the "SandboxEngine" explored in M8.1d) was
//! evaluated and deferred — experimental API, `internetClient` capability
//! did not yield working outbound connectivity in that spike, and its
//! own engine-managed Job Object leaves no creation-time-safe way to
//! layer in this crate's own resource ceilings. See the M8.1d report
//! (continuity decision d353p0) for the full evaluation.
//!
//! **Network decision — M8 v1**: [`NetworkScope::None`] is the only
//! executable variant on the Windows backend. Any other requested scope
//! is refused BEFORE any process is spawned (`SandboxError::
//! NetworkScopeUnsupported`) — never degraded to a weaker backend,
//! never silently run unsandboxed, never ignored.
//!
//! **Unsupported-platform rule**: a non-Windows build of this crate's
//! public API must fail closed (`SandboxError::UnsupportedPlatform`),
//! never silently proceed unsandboxed. See `platform.rs`.

mod error;
mod platform;

#[cfg(windows)]
mod windows;

pub use error::SandboxError;
pub use platform::{
    TrustedInvocationSpec, TrustedInvocationSpecBuilder, filesystem_scope_is_spawn_eligible, filesystem_scopes_are_spawn_eligible, grant_filesystem_scope, reactivate_retired_identity, retire_registration,
    revoke_filesystem_scope, spawn_sandboxed, spawn_trusted,
};

#[cfg(windows)]
pub use windows::acl_lifecycle::ApplyOutcome;
#[cfg(windows)]
pub use windows::journal::{ExcludedDescendant, ExclusionReason};

use std::path::PathBuf;

/// Whether a granted filesystem scope permits reads only, or reads and
/// writes. Never derived automatically from `ToolClassification` or any
/// other MCP-level concept — this crate has no such concept — the
/// composition layer decides this explicitly for each grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum FilesystemAccessMode {
    ReadOnly,
    ReadWrite,
}

/// One filesystem path a sandboxed process is granted access to, and
/// the mode that access is granted in. `path` must already be a
/// canonical, caller-verified path — this type does not itself perform
/// verification (see [`TrustedWorkingDirectory`] and
/// [`TrustedExecutable`] for the verification primitives); it is the
/// typed record of a decision already made by trusted local
/// configuration.
#[derive(Debug, Clone)]
pub struct FilesystemScope {
    pub path: PathBuf,
    pub access_mode: FilesystemAccessMode,
}

/// The network capability a sandboxed process is granted. Only
/// [`NetworkScope::None`] is executable on the current Windows backend
/// (M8 v1) — every other variant exists in the type model for forward
/// compatibility (so a future backend/decision does not require a
/// breaking type change) but is refused by [`platform::spawn_sandboxed`]
/// before any process is spawned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkScope {
    /// No network capability granted. The only variant the Windows
    /// backend can currently realize; empirically proven (M8.1c, M8.1d)
    /// to deny both DNS resolution and direct-IP outbound connection
    /// attempts.
    None,
    /// Not supported by the current Windows backend. Exists in the type
    /// model only; `spawn_sandboxed` refuses this with
    /// [`SandboxError::NetworkScopeUnsupported`] before any spawn.
    InternetClient,
    /// Not supported by the current Windows backend. See `InternetClient`.
    PrivateNetwork,
    /// Not supported by the current Windows backend. See `InternetClient`.
    InternetAndPrivate,
}

/// Resource ceilings for a sandboxed process. M8.2 implements only what
/// is necessary to preserve the existing `KILL_ON_JOB_CLOSE` guarantee
/// (process-tree lifetime containment); memory/CPU/process-count fields
/// exist in the type now so the request shape is stable, but are not
/// yet wired to a real Job Object limit — that is M8.6's job. The
/// authority for any future concrete value is local trusted
/// configuration only; nothing here is ever derived from remote/MCP-
/// server-supplied metadata.
#[derive(Debug, Clone, Default)]
pub struct ResourceCeilings {
    /// Reserved for M8.6. Not yet enforced.
    pub max_memory_bytes: Option<u64>,
    /// Reserved for M8.6. Not yet enforced.
    pub max_active_processes: Option<u32>,
    /// Reserved for M8.6. Not yet enforced.
    pub max_cpu_rate_percent: Option<u8>,
}

/// A complete, trusted request to spawn one external MCP server process
/// under Windows OS enforcement. Every field must already have been
/// verified/decided by trusted local configuration before constructing
/// this type — `mcp-sandbox` performs OS-level verification of
/// executable/working-directory identity (see `windows::identity`), but
/// the DECISION of what to grant (which paths, which mode, which
/// network scope) belongs entirely to the composition layer, never to
/// this crate and never to remote MCP metadata.
#[derive(Debug, Clone)]
pub struct SandboxRequest {
    /// A stable identity string for this registration (becomes the
    /// AppContainer profile name) — must be derived from local trusted
    /// configuration only (e.g. the registration's own configured
    /// `name`), never from remote/server-supplied metadata. See the
    /// M8.1b design: stable AppContainer identity per trusted
    /// registration, never a single shared identity across
    /// registrations.
    pub identity: String,
    pub executable: TrustedExecutable,
    pub working_directory: TrustedWorkingDirectory,
    pub filesystem_scopes: Vec<FilesystemScope>,
    pub network: NetworkScope,
    pub resource_ceilings: ResourceCeilings,
    /// The child process's complete environment. Never the parent's own
    /// environment — the composition layer supplies exactly the
    /// allowlisted pairs it wants the child to see, matching the
    /// existing `mcp-client::registration` env-isolation discipline.
    pub environment: Vec<(String, String)>,
    pub args: Vec<String>,
}

/// A verified executable (interpreter or native binary) and, optionally,
/// a verified script it runs. Each component is independently
/// content-hash-pinned and identity-verified by the composition layer
/// BEFORE this type is constructed — `mcp-sandbox` trusts the paths it
/// is given here were already through that verification (hash/ACL
/// checks live in `mcp-client-cli`'s existing `identity.rs`/
/// `windows_acl.rs`, unchanged by M8.2), but independently re-verifies
/// file identity (reparse-point/hard-link rejection) itself at spawn
/// time via `windows::identity`, since that check is cheap, OS-level,
/// and belongs next to the spawn call that depends on it.
///
/// This hard-link rejection is intentional and absolute: a multi-hard-
/// linked `command`/`script` is always rejected, including Windows
/// system binaries that are themselves multi-hard-linked on a real
/// filesystem (e.g. `cmd.exe` via the WinSxS component store). There is
/// no exception list for "known good" executables — a composition
/// layer that needs to run such a binary must materialize a trusted,
/// single-link copy of it before constructing this type. That
/// materialization is explicitly out of scope for M8.2.
#[derive(Debug, Clone)]
pub struct TrustedExecutable {
    pub command: PathBuf,
    pub script: Option<PathBuf>,
}

/// A directory verified to be: canonical, not a symlink/junction/
/// reparse point at the final component, and (where the composition
/// layer requires it) ACL-clean per the existing `windows_acl`
/// discipline. Deliberately NOT a hashable value — a directory has no
/// content to hash; its trust rests on handle-based identity
/// verification (open without following reparse points, inspect via
/// `GetFileInformationByHandle`), never on a content digest. See
/// `windows::identity::verify_working_directory`.
#[derive(Debug, Clone)]
pub struct TrustedWorkingDirectory {
    pub path: PathBuf,
}
