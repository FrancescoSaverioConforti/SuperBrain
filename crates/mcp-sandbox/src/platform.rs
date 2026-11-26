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
