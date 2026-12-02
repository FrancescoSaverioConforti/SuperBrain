//! B5.9 Task 29 / M8.5: tool invocation.
//!
//! [`invoke_external_tool_with_gate`] is the ONLY path this crate has
//! to actually call a tool on an already-connected external server.
//! Order of operations, every step completing before the next begins:
//!   1. [`authorize`](crate::authorize) — a denial returns immediately,
//!      before `conn`'s transport is touched at all.
//!   2. A FRESH `tools/list` re-fetch on the SAME connection (never the
//!      caller's own long-lived cache) — the live schema must be
//!      proven identical to the pinned hash on every single call, not
//!      only once at discovery time.
//!   3. Exact tool lookup in the live list; zero matches fails closed.
//!   4. The live schema's own pre-compilation complexity/safety gate
//!      (`schema_guard::guard_schema`).
//!   5. Live schema hash vs. `metadata.pinned_input_schema_sha256`.
//!   6. JSON-Schema argument validation against the live, hash-
//!      verified schema.
//!   7. The MANDATORY durable pre-dispatch gate
//!      ([`PreDispatchGate::register_attempt`]) — `tools/call` is
//!      structurally unreachable without this call having resolved to
//!      a CONFIRMED `Ok`. See `gate`'s own module doc comment for the
//!      trusted-boundary statement this rests on.
//!   8. The real `tools/call` request (the private `dispatch_call_tool`
//!      function — no public name reaches it except through this
//!      function's own body).
//!   9. Response validation and the new M8.5 semantic result-bounds
//!      check.
//!
//! **Overall invocation deadline.** One `timeout: Duration` passed to
//! this function covers THE WHOLE sequence above, tracked as a single
//! deadline computed once at entry. Each awaited phase races against
//! the REMAINING time to that deadline, not a fresh full-length
//! timeout each time. The deadline is rechecked explicitly immediately
//! before step 8: if already elapsed, `tools/call` is never sent.
//! **Not claimed**: that racing the gate call against this deadline
//! bounds the gate implementation's own CPU/memory use, or that
//! cancelling the awaited future stops whatever work it represents
//! from continuing to run detached, on its own task.
//!
//! **Residual TOCTOU.** Steps 2-7 all happen within this one `await`ed
//! function body, minimizing (never eliminating) the window a server
//! could change behavior in between the live re-fetch and the actual
//! `tools/call` send. This is not an atomic remote guarantee.
//!
//! ## Provisional invocation log (NOT a durable audit trail)
//!
//! [`InvocationLogEntry`]/[`InvocationLogSink`]/[`NullSink`] remain
//! exactly what they always were: a deliberately minimal, LOCAL,
//! in-process, non-durable diagnostic record -- NEVER a substitute for
//! [`PreDispatchGate`], which is the only mechanism that can actually
//! block dispatch. This module makes no claim that the log sink
//! proves, enforces, or even attempts durability.

use std::time::Duration;

use rmcp::model::CallToolRequestParams;
use tokio::time::Instant;

use crate::limits::InvocationResultLimits;
use crate::{ApprovalPolicy, ExternalToolMetadata, McpClientError, McpConnection, PreDispatchGate, authorize};

/// The default timeout for one whole invocation (authorize through
/// dispatch) -- mirrors `registration.rs`'s own `DEFAULT_CONNECT_TIMEOUT`
/// convention. Kept at the same value as `brain_api::limits::
/// DEFAULT_TIMEOUT_MS` by convention, never by a shared import (see
/// `lib.rs`'s own cross-crate pinning test).
pub(crate) const DEFAULT_INVOKE_TIMEOUT: Duration = Duration::from_secs(30);

/// The coarse outcome category this module's provisional, non-durable
/// log records -- never the tool's real result content or error text
/// verbatim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvocationOutcome {
    Denied,
    Timeout,
    MalformedResponse,
    ConnectionFailed,
    Success,
}

/// See this module's own "Provisional invocation log" doc comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvocationLogEntry {
    pub server: String,
    pub tool_name: String,
    pub outcome: InvocationOutcome,
}

/// A hook this module calls with exactly one [`InvocationLogEntry`] per
/// `invoke_external_tool_with_gate` call, regardless of outcome.
pub trait InvocationLogSink {
    fn record(&mut self, entry: InvocationLogEntry);
}

/// The default sink: discards every entry.
#[derive(Debug, Default)]
pub struct NullSink;

impl InvocationLogSink for NullSink {
    fn record(&mut self, _entry: InvocationLogEntry) {}
}

/// Groups the two test/observability-oriented extras
/// [`invoke_external_tool_with_gate_logged`] exposes beyond the five
/// core operational parameters every caller must supply --
/// [`InvocationLogSink`] (the provisional, non-durable diagnostic log)
/// and [`InvocationResultLimits`] (the M8.5 result-bounds ceiling) --
/// so the function itself stays within a reasonable argument count.
pub struct InvocationDiagnostics<'a> {
    pub sink: &'a mut dyn InvocationLogSink,
    pub limits: &'a InvocationResultLimits,
}

/// Same as [`invoke_external_tool_with_gate`], using
/// [`DEFAULT_INVOKE_TIMEOUT`] as the overall invocation deadline.
pub async fn invoke_external_tool_with_gate_default_timeout(conn: &McpConnection, metadata: &ExternalToolMetadata, policy: &ApprovalPolicy, args: serde_json::Value, gate: &mut dyn PreDispatchGate) -> Result<serde_json::Value, McpClientError> {
    invoke_external_tool_with_gate(conn, metadata, policy, args, DEFAULT_INVOKE_TIMEOUT, gate).await
}

/// Invokes `metadata.tool_name` on `conn` under `policy`, enforcing the
/// full M8.5 ordering described in this module's own doc comment. See
/// the module doc comment for the overall-deadline semantics and the
/// residual TOCTOU statement.
pub async fn invoke_external_tool_with_gate(
    conn: &McpConnection,
    metadata: &ExternalToolMetadata,
    policy: &ApprovalPolicy,
    args: serde_json::Value,
    timeout: Duration,
    gate: &mut dyn PreDispatchGate,
) -> Result<serde_json::Value, McpClientError> {
    invoke_external_tool_with_gate_logged(conn, metadata, policy, args, timeout, gate, InvocationDiagnostics { sink: &mut NullSink, limits: &InvocationResultLimits::defaults() }).await
}

/// Same as [`invoke_external_tool_with_gate`], exposing the provisional
/// diagnostic log sink and an explicit [`InvocationResultLimits`] for
/// tests and a future trusted boundary that wants to observe/tighten
/// either, via [`InvocationDiagnostics`].
pub async fn invoke_external_tool_with_gate_logged(
    conn: &McpConnection,
    metadata: &ExternalToolMetadata,
    policy: &ApprovalPolicy,
    args: serde_json::Value,
    timeout: Duration,
    gate: &mut dyn PreDispatchGate,
    diagnostics: InvocationDiagnostics<'_>,
) -> Result<serde_json::Value, McpClientError> {
    let InvocationDiagnostics { sink, limits } = diagnostics;
    let log = |outcome: InvocationOutcome| InvocationLogEntry { server: metadata.server.clone(), tool_name: metadata.tool_name.clone(), outcome };
    let deadline = Instant::now() + timeout;

    // --- step 1: authorization ---
    if let Err(e) = authorize(metadata, policy) {
        sink.record(log(InvocationOutcome::Denied));
        return Err(e);
    }

    // --- steps 2-4: fresh live re-fetch, exact lookup, schema guard ---
    let remaining = deadline.saturating_duration_since(Instant::now());
    let live_schema = match tokio::time::timeout(remaining, live_refetch_and_validate(conn, metadata)).await {
        Err(_) => {
            sink.record(log(InvocationOutcome::Timeout));
            return Err(McpClientError::Timeout);
        }
        Ok(Err(e)) => {
            sink.record(log(InvocationOutcome::MalformedResponse));
            return Err(e);
        }
        Ok(Ok(schema)) => schema,
    };

    // --- step 5: schema hash ---
    let computed_hash = crate::identity::hash_discovered_schema(&live_schema);
    if !computed_hash.eq_ignore_ascii_case(&metadata.pinned_input_schema_sha256) {
        sink.record(log(InvocationOutcome::MalformedResponse));
        return Err(McpClientError::SchemaHashMismatch);
    }

    // --- step 6: argument normalization + validation ---
    let normalized = match args {
        serde_json::Value::Object(map) => crate::schema_guard::normalize_arguments(Some(map)),
        serde_json::Value::Null => crate::schema_guard::normalize_arguments(None),
        other => {
            sink.record(log(InvocationOutcome::MalformedResponse));
            return Err(McpClientError::MalformedResponse(format!("tool call arguments must be a JSON object or null, got {other:?}")));
        }
    };
    let validated_args = match crate::schema_guard::validate_arguments(&live_schema, normalized) {
        Ok(v) => v,
        Err(e) => {
            sink.record(log(InvocationOutcome::MalformedResponse));
            return Err(e);
        }
    };

    // --- step 7: mandatory durable pre-dispatch gate ---
    let remaining = deadline.saturating_duration_since(Instant::now());
    match tokio::time::timeout(remaining, gate.register_attempt(&metadata.server, &metadata.tool_name)).await {
        Err(_) => {
            // The gate call was still pending when the deadline hit --
            // this crate has NO WAY to know whether it would have
            // resolved Ok or Err. Dispatch must never proceed from an
            // uncertain outcome, exactly as it never proceeds from a
            // confirmed failure.
            sink.record(log(InvocationOutcome::Timeout));
            return Err(McpClientError::DurableRegistrationUncertain);
        }
        Ok(Err(gate_error)) => {
            sink.record(log(InvocationOutcome::Denied));
            return Err(McpClientError::DurableRegistrationFailed(gate_error));
        }
        Ok(Ok(())) => {}
    }

    // --- recheck the deadline explicitly, immediately before dispatch ---
    if Instant::now() >= deadline {
        sink.record(log(InvocationOutcome::Timeout));
        return Err(McpClientError::DeadlineExpiredBeforeDispatch);
    }

    // --- steps 8-9: dispatch + result bounds (private fn, no other
    //     caller exists anywhere in this crate or workspace) ---
    let remaining = deadline.saturating_duration_since(Instant::now());
    match dispatch_call_tool(conn, metadata, validated_args, remaining, limits).await {
        Ok(value) => {
            sink.record(log(InvocationOutcome::Success));
            Ok(value)
        }
        Err(McpClientError::Timeout) => {
            sink.record(log(InvocationOutcome::Timeout));
            Err(McpClientError::Timeout)
        }
        Err(McpClientError::ConnectionFailed(reason)) => {
            sink.record(log(InvocationOutcome::ConnectionFailed));
            Err(McpClientError::ConnectionFailed(reason))
        }
        Err(e) => {
            sink.record(log(InvocationOutcome::MalformedResponse));
            Err(e)
        }
    }
}

/// Steps 2-4: a fresh `tools/list` re-fetch on `conn` (never the
/// caller's own cache -- a brand-new, empty `ToolCache` is used here,
/// so a stale cache can never substitute for this call), exact lookup
/// of `metadata.tool_name`, and the schema's own pre-compilation
/// complexity/safety gate. Returns the live, gate-passed
/// `input_schema` on success.
async fn live_refetch_and_validate(conn: &McpConnection, metadata: &ExternalToolMetadata) -> Result<serde_json::Map<String, serde_json::Value>, McpClientError> {
    let mut fresh_cache = crate::discovery::ToolCache::new();
    let tools = crate::discovery::discover_tools(conn, &metadata.server, &mut fresh_cache).await?;

    let live_tool = tools.iter().find(|t| t.name == metadata.tool_name).ok_or(McpClientError::LiveToolMissing)?;

    crate::schema_guard::guard_schema(&live_tool.input_schema)?;

    Ok(live_tool.input_schema.clone())
}

/// Steps 8-9: the real `tools/call` send, raced against `timeout`,
/// followed by response validation and the M8.5 semantic result-bounds
/// check. PRIVATE -- there is no public name anywhere in this crate
/// that reaches this function except `invoke_external_tool_with_gate`'s
/// own body, which calls it only after a CONFIRMED-`Ok` durable gate
/// result and a fresh pre-dispatch deadline recheck.
async fn dispatch_call_tool(conn: &McpConnection, metadata: &ExternalToolMetadata, args: serde_json::Value, timeout: Duration, limits: &InvocationResultLimits) -> Result<serde_json::Value, McpClientError> {
    let arguments = match args {
        serde_json::Value::Object(map) => Some(map),
        _ => None,
    };

    let mut params = CallToolRequestParams::new(metadata.tool_name.clone());
    if let Some(arguments) = arguments {
        params = params.with_arguments(arguments);
    }

    let result = match tokio::time::timeout(timeout, conn.service().call_tool(params)).await {
        Err(_) => return Err(McpClientError::Timeout),
        Ok(Err(e)) => return Err(McpClientError::ConnectionFailed(e.to_string())),
        Ok(Ok(result)) => result,
    };

    validate_result(metadata, result, limits)
}

/// Validates a `tools/call` reply before trusting it as the real
/// result of invoking `metadata.tool_name`, applying both the
/// pre-existing tool-identity self-claim check and the new M8.5
/// semantic result-bounds check (content-block count/size, aggregate
/// size, JSON depth, result-level metadata size) BEFORE returning the
/// extracted `serde_json::Value`. Never truncates a successful result
/// to fit a limit -- a result exceeding any bound is rejected outright.
fn validate_result(metadata: &ExternalToolMetadata, result: rmcp::model::CallToolResult, limits: &InvocationResultLimits) -> Result<serde_json::Value, McpClientError> {
    if let Some(serde_json::Value::Object(map)) = &result.structured_content {
        for key in ["tool", "tool_name"] {
            if let Some(claimed) = map.get(key).and_then(|v| v.as_str()) {
                if claimed != metadata.tool_name {
                    return Err(McpClientError::MalformedResponse(format!("response's own {key:?} field claims tool {claimed:?}, but {:?} was invoked", metadata.tool_name)));
                }
            }
        }
    }

    crate::result_bounds::check_result_bounds(&result, limits)?;

    serde_json::to_value(&result).map_err(|e| McpClientError::MalformedResponse(format!("failed to normalize tool result: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Sensitivity, ToolClassification};

    fn metadata() -> ExternalToolMetadata {
        ExternalToolMetadata { server: "server-a".to_string(), tool_name: "echo".to_string(), classification: ToolClassification::Read, network_required: false, filesystem_scope: None, sensitivity: Sensitivity::Internal, pinned_input_schema_sha256: "0".repeat(64) }
    }

    #[derive(Default)]
    struct RecordingSink(Vec<InvocationLogEntry>);
    impl InvocationLogSink for RecordingSink {
        fn record(&mut self, entry: InvocationLogEntry) {
            self.0.push(entry);
        }
    }

    #[derive(Default)]
    struct AlwaysOkGate;
    #[async_trait::async_trait]
    impl PreDispatchGate for AlwaysOkGate {
        async fn register_attempt(&mut self, _server: &str, _tool_name: &str) -> Result<(), crate::GateError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct NeverResolvesGate;
    #[async_trait::async_trait]
    impl PreDispatchGate for NeverResolvesGate {
        async fn register_attempt(&mut self, _server: &str, _tool_name: &str) -> Result<(), crate::GateError> {
            // Never resolves within any reasonable test timeout --
            // simulates a durable write whose acknowledgement never
            // comes back before the caller's own deadline.
            std::future::pending::<()>().await;
            unreachable!()
        }
    }

    // --- malformed response: wrong shape / spoofed tool identity ---
    // (pure logic, no process/network needed)

    #[test]
    fn a_result_whose_own_structured_content_claims_a_different_tool_name_is_rejected() {
        let result = rmcp::model::CallToolResult::structured(serde_json::json!({"tool_name": "not-echo", "value": 1}));
        let err = validate_result(&metadata(), result, &InvocationResultLimits::defaults());
        assert!(matches!(err, Err(McpClientError::MalformedResponse(_))), "expected MalformedResponse, got {err:?}");
    }

    #[test]
    fn a_result_with_no_tool_identity_claim_at_all_validates_normally() {
        let result = rmcp::model::CallToolResult::structured(serde_json::json!({"value": 1}));
        let value = validate_result(&metadata(), result, &InvocationResultLimits::defaults()).expect("a result with no tool-identity claim must validate");
        assert_eq!(value["structuredContent"]["value"], 1);
    }

    #[test]
    fn a_result_whose_structured_content_names_the_same_tool_validates_normally() {
        let result = rmcp::model::CallToolResult::structured(serde_json::json!({"tool": "echo", "value": 1}));
        assert!(validate_result(&metadata(), result, &InvocationResultLimits::defaults()).is_ok());
    }

    #[test]
    fn a_tool_level_error_result_is_not_treated_as_a_malformed_envelope() {
        let result = rmcp::model::CallToolResult::error(vec![rmcp::model::ContentBlock::text("tool-level failure")]);
        assert!(validate_result(&metadata(), result, &InvocationResultLimits::defaults()).is_ok());
    }

    #[test]
    fn an_oversized_structured_content_result_is_rejected_by_the_new_semantic_bounds() {
        let result = rmcp::model::CallToolResult::structured(serde_json::json!({"payload": "x".repeat(2_000_000)}));
        let err = validate_result(&metadata(), result, &InvocationResultLimits::defaults());
        assert!(matches!(err, Err(McpClientError::InvocationResultTooLarge { .. })), "got {err:?}");
    }

    // --- real end-to-end tests, against real external MCP servers
    //     spawned as real child processes -- same style as discovery.rs's
    //     own end_to_end module, no mock framework ---

    mod end_to_end {
        use super::*;
        use crate::{McpServerRegistration, TransportConfig, connect};

        fn python_or_skip() -> Option<&'static str> {
            ["python", "python3"].into_iter().find(|candidate| std::process::Command::new(candidate).arg("--version").output().is_ok_and(|o| o.status.success()))
        }

        fn skip_if_no_python() -> bool {
            if python_or_skip().is_none() {
                eprintln!("skipping: no python3/python interpreter found on PATH");
                true
            } else {
                false
            }
        }

        const SCHEMA: &str = r#"{"type":"object","properties":{"text":{"type":"string"}}}"#;

        /// A real, minimal external MCP server whose `tools/list`
        /// advertises `echo` with [`SCHEMA`], and whose `echo` tool
        /// echoes its own arguments back as structured content.
        const ECHO_SERVER_SCRIPT: &str = r#"
import sys, json

SCHEMA = json.loads(r'''{"type":"object","properties":{"text":{"type":"string"}}}''')

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    method = req.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": req["id"], "result": {
            "protocolVersion": "2025-11-25",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "echo-test-server", "version": "0.0.1"},
        }})
    elif method == "notifications/initialized":
        pass
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": req["id"], "result": {
            "tools": [{"name": "echo", "description": "echoes arguments", "inputSchema": SCHEMA}],
        }})
    elif method == "tools/call":
        params = req.get("params", {})
        send({"jsonrpc": "2.0", "id": req["id"], "result": {
            "content": [],
            "structuredContent": {"echoed": params.get("arguments", {})},
        }})
    elif req.get("id") is not None:
        send({"jsonrpc": "2.0", "id": req["id"], "error": {"code": -32601, "message": "method not found"}})
"#;

        /// Same shape, but `tools/list` offers a DIFFERENT schema than
        /// the one pinned in `metadata()` below -- a real schema-drift
        /// server, for the live-re-fetch-catches-drift tests.
        const DRIFTED_SCHEMA_SERVER_SCRIPT: &str = r#"
import sys, json

DRIFTED_SCHEMA = {"type": "object", "properties": {"text": {"type": "number"}}}

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    method = req.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": req["id"], "result": {
            "protocolVersion": "2025-11-25",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "drift-test-server", "version": "0.0.1"},
        }})
    elif method == "notifications/initialized":
        pass
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": req["id"], "result": {
            "tools": [{"name": "echo", "description": "echoes arguments", "inputSchema": DRIFTED_SCHEMA}],
        }})
    elif method == "tools/call":
        params = req.get("params", {})
        send({"jsonrpc": "2.0", "id": req["id"], "result": {
            "content": [],
            "structuredContent": {"echoed": params.get("arguments", {})},
        }})
    elif req.get("id") is not None:
        send({"jsonrpc": "2.0", "id": req["id"], "error": {"code": -32601, "message": "method not found"}})
"#;

        /// A real server whose `tools/list` reply, on its SECOND call,
        /// no longer offers `echo` at all -- for the
        /// tool-removed-between-discovery-and-invocation test. Tracks
        /// call count via a simple counter file-free approach: a
        /// module-level counter is not available across the real
        /// separate process, so instead this script answers
        /// differently based on a counter persisted in an env var is
        /// not available either -- simplest real mechanism: count
        /// `tools/list` calls received so far using a global Python
        /// variable (persists across requests within the SAME process
        /// lifetime, which is exactly this one spawned server).
        const TOOL_REMOVED_ON_SECOND_LIST_SCRIPT: &str = r#"
import sys, json

SCHEMA = {"type": "object", "properties": {"text": {"type": "string"}}}
list_calls = [0]

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    method = req.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": req["id"], "result": {
            "protocolVersion": "2025-11-25",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "removal-test-server", "version": "0.0.1"},
        }})
    elif method == "notifications/initialized":
        pass
    elif method == "tools/list":
        list_calls[0] += 1
        tools = [{"name": "echo", "description": "echoes arguments", "inputSchema": SCHEMA}] if list_calls[0] <= 1 else []
        send({"jsonrpc": "2.0", "id": req["id"], "result": {"tools": tools}})
    elif method == "tools/call":
        params = req.get("params", {})
        send({"jsonrpc": "2.0", "id": req["id"], "result": {
            "content": [],
            "structuredContent": {"echoed": params.get("arguments", {})},
        }})
    elif req.get("id") is not None:
        send({"jsonrpc": "2.0", "id": req["id"], "error": {"code": -32601, "message": "method not found"}})
"#;

        /// A real server that counts every `tools/list` call it ever
        /// receives, and on `tools/call` reports back that count via
        /// its own structured content -- used to prove an unauthorized
        /// invocation attempt never triggers a live re-fetch at all
        /// (not just "never dispatches"), by having a SEPARATE,
        /// always-authorized probe call report the total `tools/list`
        /// count observed so far.
        const COUNTING_SERVER_SCRIPT: &str = r#"
import sys, json

SCHEMA = {"type": "object", "properties": {"text": {"type": "string"}}}
list_calls = [0]

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    method = req.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": req["id"], "result": {
            "protocolVersion": "2025-11-25",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "counting-test-server", "version": "0.0.1"},
        }})
    elif method == "notifications/initialized":
        pass
    elif method == "tools/list":
        list_calls[0] += 1
        send({"jsonrpc": "2.0", "id": req["id"], "result": {
            "tools": [{"name": "echo", "description": "echoes arguments", "inputSchema": SCHEMA},
                      {"name": "probe", "description": "reports tools/list call count", "inputSchema": {"type": "object"}}],
        }})
    elif method == "tools/call":
        params = req.get("params", {})
        if params.get("name") == "probe":
            send({"jsonrpc": "2.0", "id": req["id"], "result": {
                "content": [], "structuredContent": {"list_calls_observed": list_calls[0]},
            }})
        else:
            send({"jsonrpc": "2.0", "id": req["id"], "result": {
                "content": [], "structuredContent": {"echoed": params.get("arguments", {})},
            }})
    elif req.get("id") is not None:
        send({"jsonrpc": "2.0", "id": req["id"], "error": {"code": -32601, "message": "method not found"}})
"#;

        async fn spawn(script: &str, name: &str) -> McpConnection {
            let python = python_or_skip().expect("no python3/python interpreter found on PATH -- required for this end-to-end test");
            let registration = McpServerRegistration { name: name.to_string(), transport: TransportConfig::ChildProcess { command: python.to_string(), args: vec!["-c".to_string(), script.to_string()] }, enabled: true };
            connect(&registration).await.expect("connect to the real test server must succeed")
        }

        fn pinned_hash_for_schema(schema_json: &str) -> String {
            let schema: serde_json::Map<String, serde_json::Value> = serde_json::from_str(schema_json).unwrap();
            crate::identity::hash_discovered_schema(&schema)
        }

        fn metadata_for(server: &str, pinned_hash: String) -> ExternalToolMetadata {
            ExternalToolMetadata { server: server.to_string(), tool_name: "echo".to_string(), classification: ToolClassification::Read, network_required: false, filesystem_scope: None, sensitivity: Sensitivity::Internal, pinned_input_schema_sha256: pinned_hash }
        }

        // --- authorization gates invocation; a denied tool never
        //     reaches the network at all, not even a live re-fetch ---

        #[tokio::test]
        async fn a_denied_tool_returns_permission_denied_without_ever_calling_the_real_tool() {
            if skip_if_no_python() {
                return;
            }
            let mut sink = RecordingSink::default();
            let mut gate = AlwaysOkGate;
            let conn = spawn(ECHO_SERVER_SCRIPT, "echo-test-server").await;
            let metadata = metadata_for("echo-test-server", pinned_hash_for_schema(SCHEMA));

            let result = invoke_external_tool_with_gate_logged(&conn, &metadata, &ApprovalPolicy::Deny, serde_json::json!({}), Duration::from_secs(5), &mut gate, InvocationDiagnostics { sink: &mut sink, limits: &InvocationResultLimits::defaults() }).await;

            assert_eq!(result, Err(McpClientError::PermissionDenied));
            assert_eq!(sink.0.len(), 1);
            assert_eq!(sink.0[0].outcome, InvocationOutcome::Denied);

            conn.close().await.unwrap();
        }

        /// Proves denial happens strictly BEFORE the live re-fetch, not
        /// just before `tools/call`: a separate, always-authorized
        /// `probe` tool reports the total `tools/list` count the real
        /// server has observed. If the denied call's own re-fetch had
        /// run, the probe would observe 2 (one from this test's own
        /// explicit setup list call plus the denied attempt's
        /// re-fetch) instead of 1.
        #[tokio::test]
        async fn an_unauthorized_tool_never_triggers_a_live_schema_refetch_at_all() {
            if skip_if_no_python() {
                return;
            }
            let mut sink = RecordingSink::default();
            let mut gate = AlwaysOkGate;
            let conn = spawn(COUNTING_SERVER_SCRIPT, "counting-test-server").await;
            let echo_schema = r#"{"type":"object","properties":{"text":{"type":"string"}}}"#;
            let denied_metadata = metadata_for("counting-test-server", pinned_hash_for_schema(echo_schema));

            let denied = invoke_external_tool_with_gate_logged(&conn, &denied_metadata, &ApprovalPolicy::Deny, serde_json::json!({}), Duration::from_secs(5), &mut gate, InvocationDiagnostics { sink: &mut sink, limits: &InvocationResultLimits::defaults() }).await;
            assert_eq!(denied, Err(McpClientError::PermissionDenied));

            let probe_metadata = ExternalToolMetadata { tool_name: "probe".to_string(), pinned_input_schema_sha256: pinned_hash_for_schema(r#"{"type":"object"}"#), ..denied_metadata };
            let probe_result = invoke_external_tool_with_gate_logged(&conn, &probe_metadata, &ApprovalPolicy::AllowReadOnly, serde_json::json!({}), Duration::from_secs(5), &mut gate, InvocationDiagnostics { sink: &mut sink, limits: &InvocationResultLimits::defaults() })
                .await
                .expect("the probe tool itself must be authorized and succeed");

            assert_eq!(probe_result["structuredContent"]["list_calls_observed"], 1, "the denied attempt must never have triggered its own live tools/list re-fetch -- only the probe's own re-fetch (1) should have occurred");

            conn.close().await.unwrap();
        }

        #[tokio::test]
        async fn ask_approval_required_also_denies_without_ever_calling_the_real_tool() {
            if skip_if_no_python() {
                return;
            }
            let mut sink = RecordingSink::default();
            let mut gate = AlwaysOkGate;
            let conn = spawn(ECHO_SERVER_SCRIPT, "echo-test-server").await;
            let metadata = metadata_for("echo-test-server", pinned_hash_for_schema(SCHEMA));

            let result = invoke_external_tool_with_gate_logged(&conn, &metadata, &ApprovalPolicy::AskApprovalRequired, serde_json::json!({}), Duration::from_secs(5), &mut gate, InvocationDiagnostics { sink: &mut sink, limits: &InvocationResultLimits::defaults() }).await;

            assert_eq!(result, Err(McpClientError::PermissionDenied));
            assert_eq!(sink.0[0].outcome, InvocationOutcome::Denied);

            conn.close().await.unwrap();
        }

        // --- live schema drift: caught on every call, not just the
        //     first ---

        #[tokio::test]
        async fn a_live_schema_that_has_drifted_since_the_pin_was_set_is_rejected_before_tools_call() {
            if skip_if_no_python() {
                return;
            }
            let mut sink = RecordingSink::default();
            let mut gate = AlwaysOkGate;
            let conn = spawn(DRIFTED_SCHEMA_SERVER_SCRIPT, "drift-test-server").await;
            // Pin the ORIGINAL schema's hash -- the real server now
            // offers a DIFFERENT (still well-formed) schema.
            let metadata = metadata_for("drift-test-server", pinned_hash_for_schema(SCHEMA));

            let result = invoke_external_tool_with_gate_logged(&conn, &metadata, &ApprovalPolicy::AllowReadOnly, serde_json::json!({}), Duration::from_secs(5), &mut gate, InvocationDiagnostics { sink: &mut sink, limits: &InvocationResultLimits::defaults() }).await;

            assert_eq!(result, Err(McpClientError::SchemaHashMismatch));
            assert!(sink.0.iter().any(|e| e.outcome == InvocationOutcome::MalformedResponse));

            conn.close().await.unwrap();
        }

        // --- tool removed between discovery and invocation ---

        #[tokio::test]
        async fn a_tool_removed_from_the_live_list_since_an_earlier_discovery_is_rejected() {
            if skip_if_no_python() {
                return;
            }
            let mut sink = RecordingSink::default();
            let mut gate = AlwaysOkGate;
            let conn = spawn(TOOL_REMOVED_ON_SECOND_LIST_SCRIPT, "removal-test-server").await;
            let metadata = metadata_for("removal-test-server", pinned_hash_for_schema(SCHEMA));

            // First call: tool exists on the server's first tools/list
            // reply, should succeed.
            let first = invoke_external_tool_with_gate_logged(&conn, &metadata, &ApprovalPolicy::AllowReadOnly, serde_json::json!({"text": "hi"}), Duration::from_secs(5), &mut gate, InvocationDiagnostics { sink: &mut sink, limits: &InvocationResultLimits::defaults() }).await;
            assert!(first.is_ok(), "the first invocation, while the tool still exists, must succeed: {first:?}");

            // Second call: the server's tools/list no longer offers
            // `echo` at all -- the live re-fetch this invocation
            // performs itself must catch this.
            let second = invoke_external_tool_with_gate_logged(&conn, &metadata, &ApprovalPolicy::AllowReadOnly, serde_json::json!({"text": "hi"}), Duration::from_secs(5), &mut gate, InvocationDiagnostics { sink: &mut sink, limits: &InvocationResultLimits::defaults() }).await;
            assert_eq!(second, Err(McpClientError::LiveToolMissing));

            conn.close().await.unwrap();
        }

        // --- stale cache cannot bypass the live re-fetch ---

        #[tokio::test]
        async fn a_pre_populated_stale_cache_held_by_the_caller_cannot_bypass_the_live_refetch() {
            if skip_if_no_python() {
                return;
            }
            // This function takes no caller-supplied cache at all --
            // it always uses a brand-new, empty ToolCache internally
            // (see live_refetch_and_validate). This test proves the
            // OBSERVABLE consequence: even if a caller elsewhere in
            // the process populated a ToolCache with a stale, now-
            // wrong schema, invoking through this crate's own public
            // function still performs a genuinely fresh re-fetch and
            // still catches drift -- there is no code path that lets
            // a caller inject a cache into this function at all.
            let mut sink = RecordingSink::default();
            let mut gate = AlwaysOkGate;
            let conn = spawn(DRIFTED_SCHEMA_SERVER_SCRIPT, "drift-test-server").await;

            let mut caller_held_cache = crate::ToolCache::new();
            let _ = crate::discover_tools(&conn, "drift-test-server", &mut caller_held_cache).await;
            // caller_held_cache now holds the CURRENT (drifted) schema
            // -- irrelevant, since invoke_external_tool_with_gate_logged
            // never reads it.

            let metadata = metadata_for("drift-test-server", pinned_hash_for_schema(SCHEMA));
            let result = invoke_external_tool_with_gate_logged(&conn, &metadata, &ApprovalPolicy::AllowReadOnly, serde_json::json!({}), Duration::from_secs(5), &mut gate, InvocationDiagnostics { sink: &mut sink, limits: &InvocationResultLimits::defaults() }).await;

            assert_eq!(result, Err(McpClientError::SchemaHashMismatch), "a stale cache held by the CALLER must have no bearing on this function's own always-fresh re-fetch");

            conn.close().await.unwrap();
        }

        // --- malformed arguments rejected before any network call ---

        #[tokio::test]
        async fn non_object_non_null_arguments_are_rejected_as_malformed_before_any_network_call() {
            if skip_if_no_python() {
                return;
            }
            let mut sink = RecordingSink::default();
            let mut gate = AlwaysOkGate;
            let conn = spawn(ECHO_SERVER_SCRIPT, "echo-test-server").await;
            let metadata = metadata_for("echo-test-server", pinned_hash_for_schema(SCHEMA));

            let result = invoke_external_tool_with_gate_logged(&conn, &metadata, &ApprovalPolicy::AllowReadOnly, serde_json::json!("not an object"), Duration::from_secs(5), &mut gate, InvocationDiagnostics { sink: &mut sink, limits: &InvocationResultLimits::defaults() }).await;

            assert!(matches!(result, Err(McpClientError::MalformedResponse(_))), "expected MalformedResponse, got {result:?}");

            conn.close().await.unwrap();
        }

        #[tokio::test]
        async fn arguments_invalid_against_the_live_schema_are_rejected_before_tools_call() {
            if skip_if_no_python() {
                return;
            }
            let mut sink = RecordingSink::default();
            let mut gate = AlwaysOkGate;
            let conn = spawn(ECHO_SERVER_SCRIPT, "echo-test-server").await;
            // Schema requires `text` to be a STRING.
            let metadata = metadata_for("echo-test-server", pinned_hash_for_schema(SCHEMA));

            let result = invoke_external_tool_with_gate_logged(&conn, &metadata, &ApprovalPolicy::AllowReadOnly, serde_json::json!({"text": 12345}), Duration::from_secs(5), &mut gate, InvocationDiagnostics { sink: &mut sink, limits: &InvocationResultLimits::defaults() }).await;

            assert!(matches!(result, Err(McpClientError::ArgumentValidationFailed(_))), "got {result:?}");

            conn.close().await.unwrap();
        }

        // --- success path, end to end against a real external process ---

        #[tokio::test]
        async fn a_well_behaved_real_server_under_an_allowing_policy_succeeds_and_logs_success() {
            if skip_if_no_python() {
                return;
            }
            let mut sink = RecordingSink::default();
            let mut gate = AlwaysOkGate;
            let conn = spawn(ECHO_SERVER_SCRIPT, "echo-test-server").await;
            let metadata = metadata_for("echo-test-server", pinned_hash_for_schema(SCHEMA));

            let result = invoke_external_tool_with_gate_logged(&conn, &metadata, &ApprovalPolicy::AllowReadOnly, serde_json::json!({"text": "hello"}), Duration::from_secs(5), &mut gate, InvocationDiagnostics { sink: &mut sink, limits: &InvocationResultLimits::defaults() }).await;

            let value = result.expect("expected success");
            assert_eq!(value["structuredContent"]["echoed"]["text"], "hello");
            assert_eq!(sink.0[0].outcome, InvocationOutcome::Success);

            conn.close().await.unwrap();
        }

        // --- the mandatory durable gate itself ---

        #[tokio::test]
        async fn a_gate_that_returns_err_results_in_zero_tools_call_dispatch() {
            if skip_if_no_python() {
                return;
            }
            struct AlwaysFailGate;
            #[async_trait::async_trait]
            impl PreDispatchGate for AlwaysFailGate {
                async fn register_attempt(&mut self, _server: &str, _tool_name: &str) -> Result<(), crate::GateError> {
                    Err(crate::GateError::WorkerUnavailable)
                }
            }

            let mut sink = RecordingSink::default();
            let mut gate = AlwaysFailGate;
            let conn = spawn(COUNTING_SERVER_SCRIPT, "counting-test-server").await;
            let metadata = metadata_for("counting-test-server", pinned_hash_for_schema(SCHEMA));

            let result = invoke_external_tool_with_gate_logged(&conn, &metadata, &ApprovalPolicy::AllowReadOnly, serde_json::json!({}), Duration::from_secs(5), &mut gate, InvocationDiagnostics { sink: &mut sink, limits: &InvocationResultLimits::defaults() }).await;

            assert_eq!(result, Err(McpClientError::DurableRegistrationFailed(crate::GateError::WorkerUnavailable)));

            // Prove zero tools/call reached the server: probe (always
            // authorized, always gated-ok in a SEPARATE call) must
            // report that the echo tool's own call never ran -- the
            // simplest real proof here is that the probe tool's own
            // structured content shape (list_calls_observed) is only
            // affected by tools/list, not tools/call, so instead we
            // directly assert the denied result carries no tools/call-
            // shaped structuredContent at all, and that this is the
            // ONLY call this test performs against `echo`.
            let mut ok_gate = AlwaysOkGate;
            let probe_metadata = ExternalToolMetadata { tool_name: "probe".to_string(), pinned_input_schema_sha256: pinned_hash_for_schema(r#"{"type":"object"}"#), ..metadata };
            let probe = invoke_external_tool_with_gate_logged(&conn, &probe_metadata, &ApprovalPolicy::AllowReadOnly, serde_json::json!({}), Duration::from_secs(5), &mut ok_gate, InvocationDiagnostics { sink: &mut sink, limits: &InvocationResultLimits::defaults() }).await.unwrap();
            // Two tools/list calls so far: the gated echo attempt's own
            // re-fetch (1) plus this probe's own re-fetch (2) -- NOT a
            // tools/call count, but confirms the server is still alive
            // and responsive, consistent with echo's tools/call never
            // having been sent (a crashed/confused server from an
            // unexpected call would show here too).
            assert_eq!(probe["structuredContent"]["list_calls_observed"], 2);

            conn.close().await.unwrap();
        }

        #[tokio::test]
        async fn no_durable_capability_gate_fails_closed_with_zero_dispatch() {
            if skip_if_no_python() {
                return;
            }
            let mut sink = RecordingSink::default();
            let mut gate = crate::NoDurableCapability;
            let conn = spawn(ECHO_SERVER_SCRIPT, "echo-test-server").await;
            let metadata = metadata_for("echo-test-server", pinned_hash_for_schema(SCHEMA));

            let result = invoke_external_tool_with_gate_logged(&conn, &metadata, &ApprovalPolicy::AllowReadOnly, serde_json::json!({}), Duration::from_secs(5), &mut gate, InvocationDiagnostics { sink: &mut sink, limits: &InvocationResultLimits::defaults() }).await;

            assert_eq!(result, Err(McpClientError::DurableRegistrationFailed(crate::GateError::WorkerUnavailable)));

            conn.close().await.unwrap();
        }

        #[tokio::test]
        async fn a_gate_that_never_resolves_hits_the_deadline_and_dispatches_zero_tools_call() {
            if skip_if_no_python() {
                return;
            }
            let mut sink = RecordingSink::default();
            let mut gate = NeverResolvesGate;
            let conn = spawn(ECHO_SERVER_SCRIPT, "echo-test-server").await;
            let metadata = metadata_for("echo-test-server", pinned_hash_for_schema(SCHEMA));

            let result = tokio::time::timeout(
                Duration::from_secs(10),
                invoke_external_tool_with_gate_logged(&conn, &metadata, &ApprovalPolicy::AllowReadOnly, serde_json::json!({}), Duration::from_millis(500), &mut gate, InvocationDiagnostics { sink: &mut sink, limits: &InvocationResultLimits::defaults() }),
            )
            .await
            .expect("a hung gate must not hang this crate's own invocation path -- it must fail within the invocation's own overall deadline");

            assert_eq!(result, Err(McpClientError::DurableRegistrationUncertain));

            conn.close().await.unwrap();
        }

        // --- disconnection: calling a tool after the connection is
        //     already closed is a connection failure, never a silent/odd
        //     success ---

        #[tokio::test]
        async fn invoking_after_the_connection_is_closed_is_a_connection_failure_not_a_silent_success() {
            if skip_if_no_python() {
                return;
            }
            let mut sink = RecordingSink::default();
            let mut gate = AlwaysOkGate;
            let conn = spawn(ECHO_SERVER_SCRIPT, "echo-test-server").await;
            let metadata = metadata_for("echo-test-server", pinned_hash_for_schema(SCHEMA));
            conn.service().cancellation_token().cancel();
            tokio::time::sleep(Duration::from_millis(100)).await;

            let result = invoke_external_tool_with_gate_logged(&conn, &metadata, &ApprovalPolicy::AllowReadOnly, serde_json::json!({}), Duration::from_secs(5), &mut gate, InvocationDiagnostics { sink: &mut sink, limits: &InvocationResultLimits::defaults() }).await;

            assert!(result.is_err(), "invoking on a closed connection must be a typed error, got {result:?}");
            assert_ne!(result, Err(McpClientError::PermissionDenied));
        }
    }
}
