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

/// M8.4: the complete, immutable, trusted execution specification for
/// one invocation — executable/script/runtime-roots pinned and
/// verified, cwd/environment/filesystem-scopes/network bound together.
/// Constructed ONLY via [`TrustedInvocationSpecBuilder`].
#[cfg(windows)]
pub type TrustedInvocationSpec = crate::windows::trusted_execution::TrustedInvocationSpec;

#[cfg(not(windows))]
pub struct TrustedInvocationSpec {
    _private: (),
}

/// M8.4: the fallible builder that is the ONLY way to construct a
/// [`TrustedInvocationSpec`] — every pin/verification/policy check
/// happens inline during `build()`; there is no public way to assemble
/// a populated spec from raw, unverified strings.
#[cfg(windows)]
pub type TrustedInvocationSpecBuilder = crate::windows::trusted_execution::TrustedInvocationSpecBuilder;

#[cfg(not(windows))]
pub struct TrustedInvocationSpecBuilder {
    _private: (),
}

#[cfg(not(windows))]
impl TrustedInvocationSpecBuilder {
    pub fn new(_registration_identity: impl Into<String>, _executable_path: impl Into<std::path::PathBuf>, _executable_trust_boundary: impl Into<std::path::PathBuf>, _working_directory: impl Into<std::path::PathBuf>) -> Self {
        Self { _private: () }
    }
    pub fn build(self) -> Result<TrustedInvocationSpec, SandboxError> {
        Err(SandboxError::UnsupportedPlatform)
    }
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

/// M8.4 §19: the trusted, spec-driven spawn entry point. Performs the
/// full M8.4 sequence (revalidation, DLL-search hardening, M8.3.1
/// all-of filesystem-scope eligibility) before delegating to the same
/// underlying `CreateProcessW`/AppContainer/Job machinery
/// [`spawn_sandboxed`] uses — see
/// [`crate::windows::spawn::spawn_trusted`]'s own doc comment for the
/// exact ordering guarantee. `app_container_sid_identity` is the
/// registration identity whose AppContainer profile/filesystem-scope
/// grants this spawn depends on — ordinarily equal to
/// `spec.registration_identity()`; kept as an explicit parameter
/// (rather than silently reading it off the spec) so a future caller
/// cannot accidentally believe one registration's AppContainer
/// identity is implicitly whatever the spec's own string happens to
/// say without that being visible at the call site.
#[cfg(windows)]
pub fn spawn_trusted(spec: &TrustedInvocationSpec, app_container_sid_identity: &str) -> Result<SandboxedChild, SandboxError> {
    crate::windows::spawn::spawn_trusted(spec, app_container_sid_identity)
}

#[cfg(not(windows))]
pub fn spawn_trusted(_spec: &TrustedInvocationSpec, _app_container_sid_identity: &str) -> Result<SandboxedChild, SandboxError> {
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
///
/// **M8.3.1 breaking change**: `access_mode` is now required and must
/// match the object's CURRENTLY APPLIED authority exactly. A filesystem
/// object has exactly one active scope lifecycle slot at a time (M8.3.1
/// §1) — `ReadOnly` and `ReadWrite` are two different authorities over
/// that one slot, never two independent scopes — so a caller must state
/// which authority it means to revoke; a mismatched mode is rejected
/// before any journal append or ACL mutation, never silently reinterpreted
/// as "a different scope that doesn't exist."
#[cfg(windows)]
pub fn revoke_filesystem_scope(registration_identity: &str, scope_path: &std::path::Path, access_mode: crate::FilesystemAccessMode) -> Result<(), SandboxError> {
    let sid = crate::windows::appcontainer::ensure_profile(registration_identity)?;
    crate::windows::acl_lifecycle::remove_grant(registration_identity, &sid, scope_path, access_mode)
}

#[cfg(not(windows))]
pub fn revoke_filesystem_scope(_registration_identity: &str, _scope_path: &std::path::Path, _access_mode: crate::FilesystemAccessMode) -> Result<(), SandboxError> {
    Err(SandboxError::UnsupportedPlatform)
}

/// The five-layer spawn-eligibility gate (M8.3 design §20: "No
/// optimistic execution"). A composition layer MUST call this
/// immediately before spawning a process that depends on
/// `scope_path`'s grant and refuse to spawn on any `Ok(false)` or
/// `Err` — never caching an earlier "it was Applied" result.
///
/// **M8.3.1 breaking change**: `access_mode` is now required. A
/// filesystem object has exactly one active scope lifecycle slot
/// (M8.3.1 §1); eligibility is inherently mode-specific ("is this
/// object spawn-eligible for ReadWrite" is a different question from
/// "...for ReadOnly," and Layer 5's own `dacl_has_exact_grant_ace`
/// already treats the two as mutually exclusive exact-mask states) —
/// so asking "is this scope eligible" without stating which mode is
/// expected is ambiguous and strictly weaker than the semantic model
/// this gate is supposed to enforce. `ReadWrite` never implicitly
/// satisfies a `ReadOnly` request or vice versa.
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
pub fn filesystem_scope_is_spawn_eligible(registration_identity: &str, scope_path: &std::path::Path, access_mode: crate::FilesystemAccessMode) -> Result<bool, SandboxError> {
    let sid = crate::windows::appcontainer::ensure_profile(registration_identity)?;
    crate::windows::acl_lifecycle::scope_is_spawn_eligible(registration_identity, &sid, scope_path, access_mode)
}

#[cfg(not(windows))]
pub fn filesystem_scope_is_spawn_eligible(_registration_identity: &str, _scope_path: &std::path::Path, _access_mode: crate::FilesystemAccessMode) -> Result<bool, SandboxError> {
    Err(SandboxError::UnsupportedPlatform)
}

/// All-of multi-scope eligibility (M8.3.1 §8/§11): runs the global
/// Layers 1-4 verification ONCE, then checks every requested
/// `(scope_path, access_mode)` pair independently at Layer 5. Returns
/// `Ok(true)` only if EVERY requested pair is genuinely, currently
/// `Applied` under the exact requested mode — any single miss, or any
/// global Layer 1-4 failure, yields `Ok(false)`/`Err` for the WHOLE
/// request, never a partial result.
#[cfg(windows)]
pub fn filesystem_scopes_are_spawn_eligible(registration_identity: &str, requested: &[(&std::path::Path, crate::FilesystemAccessMode)]) -> Result<bool, SandboxError> {
    let sid = crate::windows::appcontainer::ensure_profile(registration_identity)?;
    crate::windows::acl_lifecycle::scopes_are_spawn_eligible(registration_identity, &sid, requested)
}

#[cfg(not(windows))]
pub fn filesystem_scopes_are_spawn_eligible(_registration_identity: &str, _requested: &[(&std::path::Path, crate::FilesystemAccessMode)]) -> Result<bool, SandboxError> {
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
