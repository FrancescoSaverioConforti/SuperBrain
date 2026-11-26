//! Platform dispatch. The only public entry point for spawning a
//! sandboxed process. A non-Windows build has no enforcement backend at
//! all — it must refuse, never silently spawn an unsandboxed process
//! under the same name.

use crate::{SandboxError, SandboxRequest};

/// A spawned, sandboxed child process handle. Dropping it terminates
/// the whole contained process tree (via `KILL_ON_JOB_CLOSE` on
/// Windows) — see the platform-specific implementation for the exact
/// guarantee.
#[cfg(windows)]
pub type SandboxedChild = crate::windows::spawn::SandboxedChild;

#[cfg(not(windows))]
pub struct SandboxedChild {
    _private: (),
}

/// Spawns `request` under the current platform's sandbox enforcement
/// backend. Refuses before any process is created if:
/// - `request.network != NetworkScope::None` (M8 v1 Windows backend has
///   no other realizable scope) — [`SandboxError::NetworkScopeUnsupported`];
/// - executable/script/working-directory identity verification fails;
/// - any OS-level setup step (AppContainer profile, Job Object,
///   attribute list) fails.
///
/// On a platform with no enforcement backend at all, always returns
/// [`SandboxError::UnsupportedPlatform`] — never spawns an unsandboxed
/// process under the same name. This is a deliberate type-level
/// barrier: there is no code path through this function that can
/// return `Ok` on an unsupported platform.
#[cfg(windows)]
pub fn spawn_sandboxed(request: &SandboxRequest) -> Result<SandboxedChild, SandboxError> {
    crate::windows::spawn::spawn_sandboxed(request)
}

#[cfg(not(windows))]
pub fn spawn_sandboxed(_request: &SandboxRequest) -> Result<SandboxedChild, SandboxError> {
    Err(SandboxError::UnsupportedPlatform)
}

/// Realizes (applies) `scope` as a real OS-enforced filesystem grant
/// for `registration_identity` — M8.3's crash-safe ACL lifecycle. Never
/// a no-op on an unsupported platform (`SandboxError::UnsupportedPlatform`).
/// On success, returns whether the scope was FULLY realized
/// (`Applied`) or left `Incomplete` (M8.3 design §G: a scope containing
/// an excluded reparse-point or multi-hard-link descendant is never
/// silently offered as partially usable — the composition layer must
/// treat `Incomplete` as "this scope is not yet usable," never as a
/// soft-successful grant).
#[cfg(windows)]
pub fn grant_filesystem_scope(registration_identity: &str, scope: &crate::FilesystemScope) -> Result<crate::windows::acl_lifecycle::ApplyOutcome, SandboxError> {
    let sid = crate::windows::appcontainer::ensure_profile(registration_identity)?;
    crate::windows::acl_lifecycle::apply_grant(registration_identity, &sid, scope)
}

#[cfg(not(windows))]
pub fn grant_filesystem_scope(_registration_identity: &str, _scope: &crate::FilesystemScope) -> Result<(), SandboxError> {
    Err(SandboxError::UnsupportedPlatform)
}

/// Revokes a previously-applied filesystem grant at `scope_path` for
/// `registration_identity`, under the same crash-safe lock/verify/
/// durable-journal discipline as [`grant_filesystem_scope`].
#[cfg(windows)]
pub fn revoke_filesystem_scope(registration_identity: &str, scope_path: &std::path::Path) -> Result<(), SandboxError> {
    let sid = crate::windows::appcontainer::ensure_profile(registration_identity)?;
    crate::windows::acl_lifecycle::remove_grant(registration_identity, &sid, scope_path)
}

#[cfg(not(windows))]
pub fn revoke_filesystem_scope(_registration_identity: &str, _scope_path: &std::path::Path) -> Result<(), SandboxError> {
    Err(SandboxError::UnsupportedPlatform)
}

/// The five-layer spawn-eligibility gate (M8.3 design §20: "No
/// optimistic execution"). A composition layer MUST call this
/// immediately before spawning a process that depends on
/// `scope_path`'s grant and refuse to spawn on any `Ok(false)` or
/// `Err` — never caching an earlier "it was Applied" result.
///
/// **Architectural note (M8.3):** this is a security gate *primitive*.
/// [`spawn_sandboxed`] does NOT call this automatically — it has no
/// knowledge of filesystem scopes at all. The caller is responsible
/// for invoking this gate itself before every `spawn_sandboxed` call
/// that depends on a filesystem grant. Automatic, non-bypassable
/// composition-level wiring (so a production caller cannot forget this
/// step) is a later M8 integration milestone's job, not M8.3's — do
/// not treat filesystem-scoped execution as already non-bypassable
/// end-to-end until that wiring exists.
#[cfg(windows)]
pub fn filesystem_scope_is_spawn_eligible(registration_identity: &str, scope_path: &std::path::Path) -> Result<bool, SandboxError> {
    let sid = crate::windows::appcontainer::ensure_profile(registration_identity)?;
    crate::windows::acl_lifecycle::scope_is_spawn_eligible(registration_identity, &sid, scope_path)
}

#[cfg(not(windows))]
pub fn filesystem_scope_is_spawn_eligible(_registration_identity: &str, _scope_path: &std::path::Path) -> Result<bool, SandboxError> {
    Err(SandboxError::UnsupportedPlatform)
}

/// Deletes `registration_identity`'s AppContainer profile, but ONLY if
/// every known filesystem grant for it has reached durable `Removed`
/// authority (M8.3 design §19: profile deletion never substitutes ACL
/// revocation). This is the ONE path a composition layer may use to
/// retire a registration's AppContainer identity — there is no public
/// "just delete the profile" escape hatch.
#[cfg(windows)]
pub fn retire_registration(registration_identity: &str) -> Result<(), SandboxError> {
    crate::windows::acl_lifecycle::delete_profile_if_authority_resolved(registration_identity)
}

#[cfg(not(windows))]
pub fn retire_registration(_registration_identity: &str) -> Result<(), SandboxError> {
    Err(SandboxError::UnsupportedPlatform)
}

/// Explicitly reactivates a `Retired` registration identity (M8.3b §E:
/// never an accidental side effect of a missing file — always a
/// deliberate, named operation). Refuses unless the identity's
/// registry state is genuinely `Retired`.
#[cfg(windows)]
pub fn reactivate_retired_identity(registration_identity: &str) -> Result<(), SandboxError> {
    crate::windows::acl_lifecycle::reactivate_retired_identity(registration_identity)
}

#[cfg(not(windows))]
pub fn reactivate_retired_identity(_registration_identity: &str) -> Result<(), SandboxError> {
    Err(SandboxError::UnsupportedPlatform)
}
