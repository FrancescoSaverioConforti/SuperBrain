//! M8.5: the mandatory durable pre-dispatch gate.
//!
//! **Trusted-boundary statement.** This trait is this crate's entire
//! interface to "durability" — `mcp-client` has no dependency on
//! `mcp-client-audit-worker` and never will (preserving the existing
//! `tests/separation.rs` isolation unchanged); it cannot itself verify
//! that an implementation is honest, fsync'd, or tamper-evident. This
//! trait's contract is a PROMISE the composition root (today, only
//! `mcp-client-cli`) makes, not a proof this library can check.
//! `mcp-client` enforces only the STRUCTURAL property that
//! `register_attempt` is called, awaited, and must resolve to a
//! CONFIRMED `Ok` before `tools/call` is ever reached — see
//! `invoke::invoke_external_tool_with_gate`'s own body, where
//! `dispatch_call_tool` (private, unreachable from outside this crate)
//! has no caller except the line immediately after a confirmed-`Ok`
//! gate call. It cannot enforce that an implementation genuinely,
//! durably persisted anything; that honesty lives in the implementor
//! (`mcp-client-cli`'s own real `AuditWorkerHandle::record_durable`
//! adapter), is reviewed there, and is out of this crate's power to
//! verify from the inside.
use std::fmt;

/// A bounded, caller-facing category for why durable pre-dispatch
/// registration could not be CONFIRMED to have failed or succeeded —
/// never a raw, unbounded message sourced from an underlying worker's
/// own error text verbatim (which could carry sensitive diagnostic
/// content this crate must not forward). Named, by category only,
/// after the real shape `mcp_client_audit_worker::DurableRecordError`
/// documents for its own variants — defined independently here, never
/// importing that crate's type, preserving this crate's own isolation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateError {
    /// The durable registration capability is not currently reachable
    /// (e.g. the underlying worker task is gone).
    WorkerUnavailable,
    /// The durable registration capability's own submission queue is
    /// full right now.
    QueueFull,
    /// The durable registration capability's own writer refuses every
    /// further write (poisoned by an earlier ambiguous I/O failure).
    WriterPoisoned,
    /// A plain I/O failure durably registering this attempt.
    Io,
}

impl fmt::Display for GateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WorkerUnavailable => f.write_str("durable registration worker is unavailable"),
            Self::QueueFull => f.write_str("durable registration queue is full"),
            Self::WriterPoisoned => f.write_str("durable registration writer is poisoned"),
            Self::Io => f.write_str("durable registration I/O failure"),
        }
    }
}

impl std::error::Error for GateError {}

/// The trusted contract a caller must implement to durably register an
/// invocation attempt BEFORE this crate ever dispatches `tools/call`.
/// See this module's own doc comment for the trusted-boundary
/// statement this trait's contract rests on.
#[async_trait::async_trait]
pub trait PreDispatchGate: Send {
    /// Called exactly once per invocation attempt, after authorization,
    /// live re-fetch, hash verification, and argument validation have
    /// ALL already succeeded, and strictly before `tools/call` is sent.
    /// Returning `Err` aborts the invocation — `tools/call` is never
    /// reached on this path. `server`/`tool_name` are the only data
    /// passed: never the arguments, never the schema, matching the
    /// content-free discipline every other audit-adjacent type in this
    /// crate already follows.
    async fn register_attempt(&mut self, server: &str, tool_name: &str) -> Result<(), GateError>;
}

/// A gate that always fails closed — this crate's own default when a
/// caller supplies none. NOT a no-op success: using this gate makes
/// every invocation attempt fail before dispatch, deterministically,
/// which is the correct behavior for "no durable capability was wired
/// up" rather than silently proceeding as though durability were
/// satisfied.
#[derive(Debug, Default)]
pub struct NoDurableCapability;

#[async_trait::async_trait]
impl PreDispatchGate for NoDurableCapability {
    async fn register_attempt(&mut self, _server: &str, _tool_name: &str) -> Result<(), GateError> {
        Err(GateError::WorkerUnavailable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn no_durable_capability_always_fails_closed() {
        let mut gate = NoDurableCapability;
        let result = gate.register_attempt("server-a", "some-tool").await;
        assert_eq!(result, Err(GateError::WorkerUnavailable));
    }

    #[test]
    fn gate_error_display_messages_are_distinct_and_nonempty() {
        let variants = [GateError::WorkerUnavailable, GateError::QueueFull, GateError::WriterPoisoned, GateError::Io];
        let messages: Vec<String> = variants.iter().map(|e| e.to_string()).collect();
        for m in &messages {
            assert!(!m.is_empty());
        }
        let unique: std::collections::HashSet<&String> = messages.iter().collect();
        assert_eq!(messages.len(), unique.len());
    }
}
