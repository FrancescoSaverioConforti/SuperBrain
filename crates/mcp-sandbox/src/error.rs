//! Typed, fail-closed errors for every way sandboxed spawn can refuse
//! to proceed. None of these variants represent "proceeded anyway, with
//! a weaker guarantee" — every variant means no process was spawned.

#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
    /// This platform has no `mcp-sandbox` enforcement backend at all.
    /// Never treated as "proceed unsandboxed" by any caller — the whole
    /// point of this variant existing is to make that mistake a type
    /// error rather than a silent runtime choice.
    #[error("this platform has no mcp-sandbox enforcement backend; execution refused rather than run unsandboxed")]
    UnsupportedPlatform,

    /// `SandboxRequest.network` requested a scope the current backend
    /// cannot realize. M8 v1 Windows backend only realizes
    /// `NetworkScope::None`. This is a capability-support decision, not
    /// an authorization denial — callers must audit it distinctly from
    /// a policy-layer `Denied` outcome.
    #[error("requested network scope {requested:?} is not realizable by the current sandbox backend; only NetworkScope::None is supported in M8 v1")]
    NetworkScopeUnsupported { requested: crate::NetworkScope },

    /// The executable or script file's identity verification failed:
    /// reparse point, hard link (`nNumberOfLinks != 1`), or containment
    /// mismatch.
    #[error("executable identity verification failed for {component}: {reason}")]
    ExecutableIdentityInvalid { component: &'static str, reason: String },

    /// The working directory's identity verification failed: reparse
    /// point/junction at the final component, or an OS call needed to
    /// verify it failed.
    #[error("working directory identity verification failed: {reason}")]
    WorkingDirectoryInvalid { reason: String },

    /// AppContainer profile creation/derivation failed.
    #[error("AppContainer profile setup failed for identity {identity:?}: {reason}")]
    AppContainerSetupFailed { identity: String, reason: String },

    /// Job Object creation or limit configuration failed.
    #[error("Job Object setup failed: {reason}")]
    JobSetupFailed { reason: String },

    /// The creation-time attribute list (security capabilities, job
    /// list, handle list) could not be constructed.
    #[error("process creation attribute list setup failed: {reason}")]
    AttributeListFailed { reason: String },

    /// `CreateProcessW` itself failed. No process was created.
    #[error("process creation failed: {reason}")]
    SpawnFailed { reason: String },

    /// A generic OS-level I/O failure not covered by a more specific
    /// variant above.
    #[error("sandbox I/O error: {0}")]
    Io(String),

    /// M8.4r5c: a required trusted search-surface authority (cwd,
    /// script directory, application directory, or a runtime
    /// dependency root) failed its exact-mode M8.3.1 spawn-eligibility
    /// check immediately before `CreateProcessW` — the authority was
    /// missing, revoked, or bound to the wrong access mode. No process
    /// was spawned.
    #[error("trusted execution authority denied: {reason}")]
    TrustedExecutionAuthorityDenied { reason: String },
}
