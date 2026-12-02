//! `McpClientError`: the error vocabulary for `mcp-client`'s own
//! operations (connecting to, then later invoking, an external MCP
//! server) — distinct from `brain_api::BrainApiError` (which covers
//! SuperBrain's own 12 capabilities) and from whatever error type the
//! external server itself returns over the wire. No variant carries a
//! filesystem path, raw process spawn detail, or the external server's own
//! internal error text verbatim — only a caller-facing category.

/// The frozen `mcp-client` error vocabulary. Task 26 defined connection
/// lifecycle's own two variants; Task 27 added `MalformedResponse`
/// (rejecting an external server's untrustworthy `tools/list` reply,
/// matching the exact name the plan's own Task 29 text already uses for
/// the same category of failure); Task 28 (this one) adds
/// `PermissionDenied`, exactly the variant this module's own prior doc
/// comment already anticipated needing for `authorize`'s denial outcome —
/// not a new invention either.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpClientError {
    /// The global client kill-switch (`global_client_enabled`) is off, or
    /// this specific registration has `enabled: false`. Checked before any
    /// connection attempt — never a value a connection attempt itself
    /// discovers partway through.
    Disabled,
    /// The connection attempt did not complete within its timeout —
    /// returned instead of hanging forever, never silently retried.
    Timeout,
    /// Spawning the external server's transport (e.g. the child process)
    /// or completing the MCP `initialize` handshake failed. Carries a
    /// caller-facing reason, never the raw `std::io::Error`/`rmcp` error
    /// text verbatim (which may contain a filesystem path or command
    /// line).
    ConnectionFailed(String),
    /// The external server answered, but its response cannot be trusted
    /// as-is: a malformed `tools/list` reply (Task 27 — an empty tool
    /// name, a tool name repeated within the same list, or a name
    /// containing a path-traversal-shaped character), and later (Task 29)
    /// a malformed `tools/call` result or an envelope that claims to be
    /// from a different tool than the one invoked. The response is
    /// rejected outright, never partially trusted or passed through —
    /// carries a caller-facing reason, never the raw untrusted payload
    /// verbatim.
    MalformedResponse(String),
    /// `authorize` (B5.9, Task 28) denied this tool under the given
    /// `ApprovalPolicy` — deny-by-default is the only path that ever
    /// produces this: an unregistered/unclassified tool, a policy that
    /// does not cover the tool's real classification, or
    /// `AskApprovalRequired` with no prior approval record. Never
    /// produced by anything else in this crate (connection/discovery
    /// failures use their own distinct variants above).
    PermissionDenied,
    /// M8.5: the live, immediately-pre-dispatch `tools/list` re-fetch
    /// found no tool matching `metadata.tool_name` on `metadata.server`
    /// — distinct from [`McpClientError::MalformedResponse`] (the list
    /// itself was well-formed; it simply no longer offers this tool).
    LiveToolMissing,
    /// M8.5: the live tool's own `input_schema` failed this crate's
    /// pre-compilation complexity/safety gate (oversized, too deeply
    /// nested, a `$ref` cycle, a non-canonical-local `$ref` shape, an
    /// unsupported/non-allowlisted keyword, or an unsupported `$schema`
    /// dialect) — rejected before ever being handed to the JSON-Schema
    /// validator, let alone `tools/call`.
    LiveSchemaMalformed(String),
    /// M8.5: the live tool's `input_schema` canonicalizes and hashes
    /// cleanly, but its hash does not match the caller-pinned
    /// `ExternalToolMetadata::pinned_input_schema_sha256` — the exact
    /// M6.5 schema-drift detection, now re-run immediately before every
    /// dispatch rather than once at discovery time.
    SchemaHashMismatch,
    /// M8.5: the caller-supplied invocation arguments failed validation
    /// against the live, hash-verified `input_schema` (or failed this
    /// crate's own pre-validation size/depth/node-count ceiling on the
    /// argument value itself). Carries a bounded, caller-facing reason
    /// only — never the validator's raw internal error chain, and never
    /// the argument values themselves (which may be sensitive).
    ArgumentValidationFailed(String),
    /// M8.5: `tools/call` returned (or this crate received) a result
    /// that exceeds one of [`crate::limits::InvocationResultLimits`]'s
    /// own ceilings. Never produced by silently truncating a result —
    /// this crate either returns the whole semantic result or rejects
    /// it outright.
    InvocationResultTooLarge { dimension: crate::limits::ResultLimitDimension, limit: u64, observed: u64 },
    /// M8.5: the injected [`crate::PreDispatchGate`]'s
    /// `register_attempt` call completed (was not cancelled by the
    /// overall deadline) and returned an error — durable registration
    /// of this invocation attempt DEFINITELY failed. `tools/call` is
    /// never dispatched on this path. Distinct from
    /// [`McpClientError::DurableRegistrationUncertain`] (which covers
    /// the case this crate cannot even tell whether registration
    /// succeeded or failed).
    DurableRegistrationFailed(crate::gate::GateError),
    /// M8.5: the injected [`crate::PreDispatchGate`]'s
    /// `register_attempt` call was still pending when the overall
    /// invocation deadline elapsed. This crate has NO WAY to know
    /// whether the gate would have returned `Ok` or `Err` had it been
    /// allowed to finish — a write may succeed durably while its
    /// acknowledgement to this caller is lost or delayed. `tools/call`
    /// is never dispatched on this path either way: dispatch proceeds
    /// only on a CONFIRMED `Ok` from the gate, never on an uncertain
    /// outcome.
    DurableRegistrationUncertain,
    /// M8.5: the injected gate confirmed `Ok` (registration genuinely
    /// succeeded, durably), but the overall invocation deadline had
    /// already elapsed by the time this crate rechecked it immediately
    /// before dispatch. `tools/call` is never sent on this path — the
    /// durable record of an attempt exists, but no bytes reached the
    /// external server.
    DeadlineExpiredBeforeDispatch,
}

impl std::fmt::Display for McpClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disabled => f.write_str("MCP client is disabled"),
            Self::Timeout => f.write_str("connection attempt timed out"),
            Self::ConnectionFailed(reason) => write!(f, "connection failed: {reason}"),
            Self::MalformedResponse(reason) => write!(f, "malformed response from external server: {reason}"),
            Self::PermissionDenied => f.write_str("permission denied"),
            Self::LiveToolMissing => f.write_str("the live tools/list re-fetch no longer offers this tool"),
            Self::LiveSchemaMalformed(reason) => write!(f, "live input_schema rejected before validation: {reason}"),
            Self::SchemaHashMismatch => f.write_str("live input_schema hash does not match the pinned hash"),
            Self::ArgumentValidationFailed(reason) => write!(f, "invocation arguments failed validation: {reason}"),
            Self::InvocationResultTooLarge { dimension, limit, observed } => write!(f, "invocation result exceeded {dimension:?} limit ({observed} > {limit})"),
            Self::DurableRegistrationFailed(reason) => write!(f, "durable pre-dispatch registration failed: {reason}"),
            Self::DurableRegistrationUncertain => f.write_str("durable pre-dispatch registration outcome is uncertain (deadline elapsed before confirmation)"),
            Self::DeadlineExpiredBeforeDispatch => f.write_str("invocation deadline expired after durable registration but before tools/call was dispatched"),
        }
    }
}

impl std::error::Error for McpClientError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_variants() -> Vec<McpClientError> {
        vec![
            McpClientError::Disabled,
            McpClientError::Timeout,
            McpClientError::ConnectionFailed("x".into()),
            McpClientError::MalformedResponse("x".into()),
            McpClientError::PermissionDenied,
            McpClientError::LiveToolMissing,
            McpClientError::LiveSchemaMalformed("x".into()),
            McpClientError::SchemaHashMismatch,
            McpClientError::ArgumentValidationFailed("x".into()),
            McpClientError::InvocationResultTooLarge { dimension: crate::limits::ResultLimitDimension::ContentBlockCount, limit: 1, observed: 2 },
            McpClientError::DurableRegistrationFailed(crate::gate::GateError::WorkerUnavailable),
            McpClientError::DurableRegistrationUncertain,
            McpClientError::DeadlineExpiredBeforeDispatch,
        ]
    }

    #[test]
    fn every_variant_has_a_stable_nonempty_display_message() {
        for case in all_variants() {
            assert!(!case.to_string().is_empty(), "{case:?} produced an empty Display message");
        }
    }

    #[test]
    fn display_messages_are_distinct_across_variants() {
        let messages: Vec<String> = all_variants().iter().map(|e| e.to_string()).collect();
        let unique: std::collections::HashSet<&String> = messages.iter().collect();
        assert_eq!(messages.len(), unique.len(), "two variants produced the same Display text: {messages:?}");
    }

    #[test]
    fn implements_std_error() {
        fn assert_is_error<E: std::error::Error>(_: &E) {}
        assert_is_error(&McpClientError::Timeout);
    }
}
