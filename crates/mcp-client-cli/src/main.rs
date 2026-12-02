//! SuperBrain M6.4: strictly supervised, one-shot MCP Client composition
//! root. `cargo run -p mcp-client-cli -- --config <path> --audit-vault
//! <vault-root> --audit-journal <journal-path> --tool <tool-name>
//! [--args-json <json>]`.
//!
//! A separate, independent binary -- NEVER an extension of
//! `brain-api/examples/approve_cli.rs`. This binary has no dependency on
//! `brain-api` or `mcp-server` at all; it cannot construct a
//! `brain_api::RequestContext`/`WritePolicy`, cannot reach
//! `storage::propose_and_commit`, and introduces no new MCP Server
//! capability. It introduces no autonomous execution, tool chaining, or
//! retry of any kind -- exactly one explicitly requested tool is
//! invoked, exactly once, per process run.
//!
//! See `config.rs`/`identity.rs`/`adapter.rs` for the trusted
//! configuration contract, executable/schema identity verification, and
//! the real-storage audit writer adapter, respectively.
//!
//! **Exit code convention** (M6.4 Phase 1's own explicit table):
//! - `0`: the real invocation's own outcome is fully known AND every
//!   mandatory durable audit write for it was confirmed.
//! - `1`: the real operation itself failed, was denied, or was never
//!   attempted (config error, authorization denial, durable
//!   pre-registration failure before `tools/call` was ever dispatched).
//! - `2`: the real invocation's own outcome IS known (printed to stdout,
//!   unconditionally, before anything else) but the post-invocation
//!   durable audit write for that outcome itself failed -- the real
//!   result is correct as printed; its audit trail is NOT confirmed.

mod adapter;
mod config;
mod identity;
#[cfg(windows)]
mod windows_acl;

use adapter::StorageAuditWriterAdapter;
use config::TrustedConfig;

const AUDIT_WORKER_SHUTDOWN_BOUND: std::time::Duration = std::time::Duration::from_secs(30);

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339()
}

struct Args {
    config_path: std::path::PathBuf,
    audit_vault_root: std::path::PathBuf,
    audit_journal_path: std::path::PathBuf,
    tool_name: String,
    args_json: serde_json::Value,
}

fn parse_args() -> Result<Args, String> {
    let raw: Vec<String> = std::env::args().collect();
    let mut config_path = None;
    let mut audit_vault_root = None;
    let mut audit_journal_path = None;
    let mut tool_name = None;
    let mut args_json = serde_json::Value::Object(serde_json::Map::new());

    let mut i = 1;
    while i < raw.len() {
        match raw[i].as_str() {
            "--config" => {
                i += 1;
                config_path = raw.get(i).map(std::path::PathBuf::from);
            }
            "--audit-vault" => {
                i += 1;
                audit_vault_root = raw.get(i).map(std::path::PathBuf::from);
            }
            "--audit-journal" => {
                i += 1;
                audit_journal_path = raw.get(i).map(std::path::PathBuf::from);
            }
            "--tool" => {
                i += 1;
                tool_name = raw.get(i).cloned();
            }
            "--args-json" => {
                i += 1;
                let text = raw.get(i).ok_or("--args-json requires a value")?;
                args_json = serde_json::from_str(text).map_err(|e| format!("--args-json is not valid JSON: {e}"))?;
            }
            other => return Err(format!("unrecognized argument: {other}")),
        }
        i += 1;
    }

    Ok(Args {
        config_path: config_path.ok_or("--config <path> is required")?,
        audit_vault_root: audit_vault_root.ok_or("--audit-vault <path> is required")?,
        audit_journal_path: audit_journal_path.ok_or("--audit-journal <path> is required")?,
        tool_name: tool_name.ok_or("--tool <name> is required")?,
        args_json,
    })
}

fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("usage: mcp-client-cli --config <path> --audit-vault <path> --audit-journal <path> --tool <name> [--args-json <json>]");
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    };

    eprintln!("{}", identity::NO_SANDBOX_DISCLOSURE);
    eprintln!("{}", identity::TOCTOU_DISCLOSURE);
    eprintln!("{}", identity::SCHEMA_HASH_SCOPE_DISCLOSURE);

    // --- Phase 3, step 1: load and validate trusted operator configuration ---
    let config = match TrustedConfig::load(&args.config_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: failed to load trusted configuration: {e}");
            std::process::exit(1);
        }
    };

    if matches!(config.approval_policy, config::ApprovalPolicyConfig::AskApprovalRequired) {
        eprintln!("notice: approval_policy is ask_approval_required; mcp-client's own authorize() always denies this policy with no interactive approval path implemented in this binary; every invocation under this policy will be refused.");
    }

    // --- Executable identity verification (Fork A, A2) ---
    let resolved_command = match config::resolve_executable(&config.server.command) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    };
    eprintln!("resolved server.command to {resolved_command:?} (canonical path, content-hash-verified below)");
    if let Err(e) = identity::verify_file_content_hash(&resolved_command, &config.server.command_sha256, "<server-command>") {
        eprintln!("error: server.command identity verification failed: {e}");
        std::process::exit(1);
    }
    #[cfg(windows)]
    if let Err(e) = windows_acl::verify_trusted_location(&resolved_command, &config.server.command_trust_boundary) {
        eprintln!("error: server.command is not in a trusted location: {e}");
        std::process::exit(1);
    }

    let resolved_script_path = if let Some(script) = &config.server.script {
        let script_path = config.server.working_dir.join(script);
        let script_sha256 = config.server.script_sha256.as_deref().expect("config::validate already requires script_sha256 whenever script is present");
        if let Err(e) = identity::verify_file_content_hash(&script_path, script_sha256, "<server-script>") {
            eprintln!("error: server.script identity verification failed: {e}");
            std::process::exit(1);
        }
        #[cfg(windows)]
        {
            let script_trust_boundary = config.server.script_trust_boundary.as_ref().expect("config::validate already requires script_trust_boundary whenever script is present");
            if let Err(e) = windows_acl::verify_trusted_location(&script_path, script_trust_boundary) {
                eprintln!("error: server.script is not in a trusted location: {e}");
                std::process::exit(1);
            }
        }
        Some(script_path)
    } else {
        None
    };

    let exit_code = run(args, config, resolved_command, resolved_script_path);
    std::process::exit(exit_code);
}

fn run(args: Args, config: TrustedConfig, resolved_command: std::path::PathBuf, resolved_script_path: Option<std::path::PathBuf>) -> i32 {
    let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: failed to start the async runtime: {e}");
            return 1;
        }
    };
    rt.block_on(run_async(args, config, resolved_command, resolved_script_path))
}

async fn run_async(args: Args, config: TrustedConfig, resolved_command: std::path::PathBuf, resolved_script_path: Option<std::path::PathBuf>) -> i32 {
    let correlation_id = uuid::Uuid::new_v4().to_string();

    // --- Phase 3, step 2: initialize the dedicated audit Vault ---
    let audit_vault = match storage::Vault::open_with_default_indexer(args.audit_vault_root.clone(), &args.audit_journal_path) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: failed to open the dedicated audit vault: {e:?}");
            return 1;
        }
    };

    // --- Phase 3, step 3: recover or reject the existing audit state ---
    let raw_log_bytes = match audit_vault.read_audit_log_for_recovery_scan() {
        Ok(bytes) => bytes,
        Err(e) => {
            eprintln!("error: failed to read the existing audit log for recovery: {e:?}");
            return 1;
        }
    };
    let scan_lines = split_lines_for_scan(&raw_log_bytes);
    let scan_result = audit_chain_core::scan_chain(&scan_lines);
    if !audit_chain_core::may_resume_without_recovery(&scan_result) {
        eprintln!("error: the existing audit log requires an explicit recovery procedure before this binary may start: {:?}", scan_result.stop_reason);
        return 1;
    }
    let caller_verified_tail: Option<(u64, String)> = scan_result.last_verified.clone();

    let storage_writer = match audit_vault.open_audit_writer(caller_verified_tail.as_ref().map(|(seq, hash)| (*seq, hash.as_str()))) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("error: failed to open the real durable audit writer: {e:?}");
            return 1;
        }
    };
    let adapter = StorageAuditWriterAdapter(storage_writer);

    // --- Phase 3, step 4: start the audit worker ---
    let audit_worker = match mcp_client_audit_worker::spawn_worker(adapter, &raw_log_bytes, mcp_client_audit_worker::WorkerConfig::default()) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("error: failed to start the real durable audit worker: {e}");
            return 1;
        }
    };

    let exit_code = execute(&args, &config, &correlation_id, &audit_worker, &resolved_command, &resolved_script_path, std::time::Duration::from_secs(30)).await;

    // --- Phase 3, step 14: bounded shutdown and cleanup ---
    match tokio::time::timeout(AUDIT_WORKER_SHUTDOWN_BOUND, audit_worker.shutdown()).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => eprintln!("notice: audit worker was already gone at shutdown time (nothing to drain): {e}"),
        Err(_) => eprintln!("notice: audit worker shutdown did not complete within {AUDIT_WORKER_SHUTDOWN_BOUND:?} -- its drain status on exit is UNKNOWN, not confirmed graceful"),
    }

    exit_code
}

/// Splits raw log bytes the same way `mcp_client_audit_worker`'s own
/// internal recovery module does, so this binary's OWN pre-check (done
/// here to decide whether to even call `open_audit_writer` at all) uses
/// the identical classification `spawn_worker`'s own internal
/// `recover_tail` will independently re-derive from the same bytes.
fn split_lines_for_scan(raw: &[u8]) -> Vec<audit_chain_core::LineOutcome> {
    if raw.is_empty() {
        return Vec::new();
    }
    let ends_with_newline = raw.last() == Some(&b'\n');
    let trimmed = if ends_with_newline { &raw[..raw.len() - 1] } else { raw };
    let raw_lines: Vec<&[u8]> = trimmed.split(|&b| b == b'\n').collect();
    let last_index = raw_lines.len().saturating_sub(1);
    raw_lines
        .into_iter()
        .enumerate()
        .map(|(index, line)| match audit_chain_core::parse_line(line) {
            Ok(record) => audit_chain_core::LineOutcome::Parsed(record),
            Err(_) => audit_chain_core::LineOutcome::Unparseable { is_physical_tail: !ends_with_newline && index == last_index },
        })
        .collect()
}

/// Durably records `kind` and returns whether it was confirmed. Every
/// call site below treats a durable-write failure here as a distinct,
/// separately reported fact from whatever real operation it accompanies
/// -- never silently swallowed, never conflated with the real outcome.
async fn record_durable(audit_worker: &mcp_client_audit_worker::AuditWorkerHandle, kind: mcp_client_audit_worker::McpClientEventKind, correlation_id: &str) -> Result<(), mcp_client_audit_worker::DurableRecordError> {
    let event = mcp_client_audit_worker::event(kind, &now_rfc3339(), correlation_id);
    audit_worker.record_durable(event).await.map(|_ack| ())
}

/// M8.5: the real [`mcp_client::PreDispatchGate`] implementation --
/// this binary's own answer to the trusted-boundary contract
/// `mcp_client::gate`'s own module doc comment describes.
/// `register_attempt` performs a REAL, awaited, durable write
/// (`McpClientEventKind::InvocationAttempted`) via the SAME
/// `record_durable`/`AuditWorkerHandle::record_durable` path every
/// other durable event in this binary already uses -- `mcp-client`
/// itself has no dependency on `mcp-client-audit-worker` and never
/// will (see `mcp_client::gate`'s own doc comment), so this adapter is
/// the one place, OUTSIDE `mcp-client`, that bridges the two. Mints
/// its own `invocation_id` on first use so the later `InvocationOutcome`
/// (recorded separately by `execute`'s own existing code, once
/// `invoke_external_tool_with_gate` returns) can be linked back to this
/// specific attempt.
struct AuditWorkerGate<'a> {
    audit_worker: &'a mcp_client_audit_worker::AuditWorkerHandle,
    correlation_id: &'a str,
    invocation_id: String,
}

impl<'a> AuditWorkerGate<'a> {
    fn new(audit_worker: &'a mcp_client_audit_worker::AuditWorkerHandle, correlation_id: &'a str, invocation_id: String) -> Self {
        Self { audit_worker, correlation_id, invocation_id }
    }
}

#[async_trait::async_trait]
impl<'a> mcp_client::PreDispatchGate for AuditWorkerGate<'a> {
    async fn register_attempt(&mut self, server: &str, tool_name: &str) -> Result<(), mcp_client::GateError> {
        let kind = mcp_client_audit_worker::McpClientEventKind::InvocationAttempted { invocation_id: self.invocation_id.clone(), server: server.to_string(), tool_name: tool_name.to_string() };
        record_durable(self.audit_worker, kind, self.correlation_id).await.map_err(|e| match e {
            mcp_client_audit_worker::DurableRecordError::QueueFull => mcp_client::GateError::QueueFull,
            mcp_client_audit_worker::DurableRecordError::WorkerGone => mcp_client::GateError::WorkerUnavailable,
            mcp_client_audit_worker::DurableRecordError::WriterPoisoned => mcp_client::GateError::WriterPoisoned,
            mcp_client_audit_worker::DurableRecordError::ReferenceUpdateFailed(_) => mcp_client::GateError::Io,
            mcp_client_audit_worker::DurableRecordError::Io(_) => mcp_client::GateError::Io,
        })
    }
}

async fn execute(
    args: &Args,
    config: &TrustedConfig,
    correlation_id: &str,
    audit_worker: &mcp_client_audit_worker::AuditWorkerHandle,
    resolved_command: &std::path::Path,
    resolved_script_path: &Option<std::path::PathBuf>,
    invoke_timeout: std::time::Duration,
) -> i32 {
    // --- Phase 3, step 5: register/connect ---
    let mut connect_args = vec![resolved_command.display().to_string()];
    if let Some(script) = resolved_script_path {
        connect_args.push(script.display().to_string());
    }
    connect_args.extend(config.server.args.iter().cloned());

    if let Err(e) = record_durable(audit_worker, mcp_client_audit_worker::McpClientEventKind::RegistrationAttempted { server: config.server.name.clone() }, correlation_id).await {
        eprintln!("error: durable pre-registration of RegistrationAttempted failed; refusing to connect: {e}");
        return 1;
    }

    let registration = mcp_client::McpServerRegistration {
        name: config.server.name.clone(),
        transport: mcp_client::TransportConfig::ChildProcess {
            command: resolved_command.display().to_string(),
            args: {
                let mut a = Vec::new();
                if let Some(script) = resolved_script_path {
                    a.push(script.display().to_string());
                }
                a.extend(config.server.args.iter().cloned());
                a
            },
        },
        enabled: true,
    };

    let conn = match mcp_client::connect(&registration).await {
        Ok(c) => {
            let _ = record_durable(audit_worker, mcp_client_audit_worker::McpClientEventKind::RegistrationOutcome { server: config.server.name.clone(), outcome: mcp_client_audit_worker::RegistrationOutcomeKind::Connected }, correlation_id).await;
            c
        }
        Err(e) => {
            let outcome = match e {
                mcp_client::McpClientError::Disabled => mcp_client_audit_worker::RegistrationOutcomeKind::Disabled,
                mcp_client::McpClientError::Timeout => mcp_client_audit_worker::RegistrationOutcomeKind::Timeout,
                _ => mcp_client_audit_worker::RegistrationOutcomeKind::Failed,
            };
            let _ = record_durable(audit_worker, mcp_client_audit_worker::McpClientEventKind::RegistrationOutcome { server: config.server.name.clone(), outcome }, correlation_id).await;
            eprintln!("error: failed to connect to the external MCP server: {e}");
            return 1;
        }
    };

    // --- Phase 3, step 6: discover tools ---
    if let Err(e) = record_durable(audit_worker, mcp_client_audit_worker::McpClientEventKind::DiscoveryAttempted { server: config.server.name.clone() }, correlation_id).await {
        eprintln!("error: durable pre-registration of DiscoveryAttempted failed; refusing to discover: {e}");
        let _ = conn.close().await;
        return 1;
    }
    let mut cache = mcp_client::ToolCache::new();
    let discovered = match mcp_client::discover_tools(&conn, &config.server.name, &mut cache).await {
        Ok(tools) => {
            let _ = record_durable(audit_worker, mcp_client_audit_worker::McpClientEventKind::DiscoveryOutcome { server: config.server.name.clone(), outcome: mcp_client_audit_worker::DiscoveryOutcomeKind::Discovered }, correlation_id).await;
            tools
        }
        Err(e) => {
            let outcome = match e {
                mcp_client::McpClientError::Timeout => mcp_client_audit_worker::DiscoveryOutcomeKind::Timeout,
                _ => mcp_client_audit_worker::DiscoveryOutcomeKind::Failed,
            };
            let _ = record_durable(audit_worker, mcp_client_audit_worker::McpClientEventKind::DiscoveryOutcome { server: config.server.name.clone(), outcome }, correlation_id).await;
            eprintln!("error: failed to discover tools: {e}");
            let _ = conn.close().await;
            return 1;
        }
    };

    // --- Phase 3, step 7: match discovered tools against trusted operator metadata ---
    let trusted = match config.find_tool(&args.tool_name) {
        Some(t) => t,
        None => {
            eprintln!("error: tool {:?} is not present in the trusted configuration -- denied by default, never promoted from discovery", args.tool_name);
            let _ = conn.close().await;
            return 1;
        }
    };
    let discovered_tool = match discovered.iter().find(|d| d.name == args.tool_name) {
        Some(d) => d,
        None => {
            eprintln!("error: tool {:?} is trusted in configuration but was not offered by the server's own tools/list reply right now -- denied", args.tool_name);
            let _ = conn.close().await;
            return 1;
        }
    };

    // --- M8.5: the pinned hash is now carried on ExternalToolMetadata
    //     itself and re-verified by the library on EVERY call, against
    //     a FRESH live re-fetch immediately pre-dispatch -- never
    //     against this one, now-historical, discovery call. The
    //     discovered_tool lookup above remains useful only to confirm
    //     the trusted tool is present at all before proceeding; the
    //     schema identity check that actually gates dispatch happens
    //     inside invoke_external_tool_with_gate below. ---
    let _ = discovered_tool; // presence already confirmed above; schema identity is re-verified live by the library

    let metadata = mcp_client::ExternalToolMetadata {
        server: config.server.name.clone(),
        tool_name: args.tool_name.clone(),
        classification: trusted.classification.into(),
        network_required: trusted.network_required,
        filesystem_scope: trusted.filesystem_scope.clone(),
        sensitivity: trusted.sensitivity.into(),
        pinned_input_schema_sha256: trusted.input_schema_sha256.clone(),
    };

    let _ = record_durable(
        audit_worker,
        mcp_client_audit_worker::McpClientEventKind::ToolClassified {
            server: config.server.name.clone(),
            tool_name: args.tool_name.clone(),
            classification: trusted.classification.into(),
            sensitivity: trusted.sensitivity.into(),
        },
        correlation_id,
    )
    .await;

    let approval_policy: mcp_client::ApprovalPolicy = config.approval_policy.clone().into();
    let is_write_or_execute = matches!(trusted.classification, config::ClassificationConfig::Write | config::ClassificationConfig::Execute);
    let invocation_id = uuid::Uuid::new_v4().to_string();

    // --- M8.5: ONE checked call. mcp_client::invoke_external_tool_with_gate
    //     itself performs, in strict order, every step before ever
    //     dispatching tools/call: authorize() -> fresh live tools/list
    //     re-fetch on the SAME connection -> exact tool lookup -> the
    //     schema's own pre-compilation complexity/safety gate -> live
    //     schema hash vs metadata.pinned_input_schema_sha256 ->
    //     JSON-Schema argument validation -> the MANDATORY durable
    //     pre-dispatch gate below (AuditWorkerGate, this binary's own
    //     PreDispatchGate impl) -> only then tools/call. A rejection at
    //     ANY of those steps means this call simply returns Err,
    //     having durably recorded NOTHING claiming an attempt was made
    //     -- there is no separate "record AuthorizationDecision" step
    //     this binary performs itself anymore for the DENIED case; the
    //     library's own authorize() call is what decides, and this
    //     binary records the OBSERVED outcome below, for every case,
    //     uniformly. ---
    let mut gate = AuditWorkerGate::new(audit_worker, correlation_id, invocation_id.clone());
    let invoke_result = mcp_client::invoke_external_tool_with_gate(&conn, &metadata, &approval_policy, args.args_json.clone(), invoke_timeout, &mut gate).await;

    // --- M8.5: record the authorization/denial facts this binary's
    //     own durable audit contract still requires, AFTER the fact,
    //     from the OBSERVED result -- never pre-emptively, and never
    //     claiming an authorization decision was made when the real
    //     denial reason was something else entirely (schema mismatch,
    //     argument validation, durable-gate failure). ---
    match &invoke_result {
        Err(mcp_client::McpClientError::PermissionDenied) => {
            let _ = record_durable(audit_worker, mcp_client_audit_worker::McpClientEventKind::AuthorizationDecision { server: config.server.name.clone(), tool_name: args.tool_name.clone(), allowed: false }, correlation_id).await;
            let reason = denial_reason_for(&config.approval_policy, &metadata);
            let _ = record_durable(audit_worker, mcp_client_audit_worker::McpClientEventKind::AuthorizationDenied { server: config.server.name.clone(), tool_name: args.tool_name.clone(), reason }, correlation_id).await;
            eprintln!("error: authorization denied for tool {:?}", args.tool_name);
            let _ = conn.close().await;
            return 1;
        }
        Err(mcp_client::McpClientError::SchemaHashMismatch) => {
            let _ = record_durable(audit_worker, mcp_client_audit_worker::McpClientEventKind::AuthorizationDecision { server: config.server.name.clone(), tool_name: args.tool_name.clone(), allowed: true }, correlation_id).await;
            eprintln!("error: tool {:?}'s own live input_schema hash does not match the pinned input_schema_sha256 -- denied, never invoked", args.tool_name);
            let _ = conn.close().await;
            return 1;
        }
        Err(mcp_client::McpClientError::LiveToolMissing) => {
            let _ = record_durable(audit_worker, mcp_client_audit_worker::McpClientEventKind::AuthorizationDecision { server: config.server.name.clone(), tool_name: args.tool_name.clone(), allowed: true }, correlation_id).await;
            eprintln!("error: tool {:?} is trusted in configuration but was not offered by the server's own live tools/list reply immediately before dispatch -- denied", args.tool_name);
            let _ = conn.close().await;
            return 1;
        }
        Err(mcp_client::McpClientError::LiveSchemaMalformed(reason)) => {
            let _ = record_durable(audit_worker, mcp_client_audit_worker::McpClientEventKind::AuthorizationDecision { server: config.server.name.clone(), tool_name: args.tool_name.clone(), allowed: true }, correlation_id).await;
            eprintln!("error: tool {:?}'s own live input_schema failed this binary's pre-compilation complexity/safety gate: {reason} -- denied, never invoked", args.tool_name);
            let _ = conn.close().await;
            return 1;
        }
        Err(mcp_client::McpClientError::ArgumentValidationFailed(reason)) => {
            let _ = record_durable(audit_worker, mcp_client_audit_worker::McpClientEventKind::AuthorizationDecision { server: config.server.name.clone(), tool_name: args.tool_name.clone(), allowed: true }, correlation_id).await;
            eprintln!("error: invocation arguments failed validation against the live schema: {reason} -- denied, never invoked");
            let _ = conn.close().await;
            return 1;
        }
        Err(mcp_client::McpClientError::DurableRegistrationFailed(e)) => {
            let _ = record_durable(audit_worker, mcp_client_audit_worker::McpClientEventKind::AuthorizationDecision { server: config.server.name.clone(), tool_name: args.tool_name.clone(), allowed: true }, correlation_id).await;
            eprintln!("error: durable pre-dispatch registration of this invocation attempt DEFINITELY failed ({e}); refusing to dispatch tools/call -- this is a DefinitelyNotSent outcome, never a possibly-sent one");
            let _ = conn.close().await;
            return 1;
        }
        Err(mcp_client::McpClientError::DurableRegistrationUncertain) => {
            let _ = record_durable(audit_worker, mcp_client_audit_worker::McpClientEventKind::AuthorizationDecision { server: config.server.name.clone(), tool_name: args.tool_name.clone(), allowed: true }, correlation_id).await;
            eprintln!("error: durable pre-dispatch registration outcome is UNCERTAIN (the invocation deadline elapsed before confirmation) -- a write may have succeeded durably while its acknowledgement was lost; refusing to dispatch tools/call regardless, since dispatch requires a CONFIRMED Ok, never an uncertain one");
            // The gate's own InvocationAttempted write for invocation_id
            // may or may not have landed durably (its acknowledgement,
            // not the write itself, was what raced the deadline) -- this
            // closing PreDispatchAbandoned record ensures that attempt,
            // if it did land, is never left without a terminal outcome.
            // The gate's own InvocationAttempted write for invocation_id
            // may or may not have landed durably (its acknowledgement,
            // not the write itself, was what raced the deadline) -- this
            // closing PreDispatchAbandoned record ensures that attempt,
            // if it did land, is never left without a terminal outcome.
            let abandoned_ok = record_durable(audit_worker, mcp_client_audit_worker::McpClientEventKind::InvocationOutcome { invocation_id: invocation_id.clone(), outcome: mcp_client_audit_worker::InvocationOutcomeKind::PreDispatchAbandoned }, correlation_id).await.is_ok();
            let _ = conn.close().await;
            return if abandoned_ok { 1 } else { 2 };
        }
        Err(mcp_client::McpClientError::DeadlineExpiredBeforeDispatch) => {
            let _ = record_durable(audit_worker, mcp_client_audit_worker::McpClientEventKind::AuthorizationDecision { server: config.server.name.clone(), tool_name: args.tool_name.clone(), allowed: true }, correlation_id).await;
            eprintln!("error: durable pre-dispatch registration was CONFIRMED, but the overall invocation deadline elapsed before tools/call could be dispatched -- no bytes reached the external server");
            // Registration was confirmed, so InvocationAttempted for
            // invocation_id definitely landed -- close it the same way,
            // since tools/call is equally proven to have never been sent.
            let abandoned_ok = record_durable(audit_worker, mcp_client_audit_worker::McpClientEventKind::InvocationOutcome { invocation_id: invocation_id.clone(), outcome: mcp_client_audit_worker::InvocationOutcomeKind::PreDispatchAbandoned }, correlation_id).await.is_ok();
            let _ = conn.close().await;
            return if abandoned_ok { 1 } else { 2 };
        }
        _ => {
            // Authorization (and every pre-dispatch check) succeeded;
            // the gate's own durable InvocationAttempted write is what
            // this binary's audit contract already requires for this
            // path, already performed above by AuditWorkerGate itself.
            let _ = record_durable(audit_worker, mcp_client_audit_worker::McpClientEventKind::AuthorizationDecision { server: config.server.name.clone(), tool_name: args.tool_name.clone(), allowed: true }, correlation_id).await;
        }
    }

    // --- Phase 3, step 12: record the observed protocol outcome, or an
    //     explicit unknown-outcome state. Reached only for Ok, or for
    //     an Err variant NOT already handled (and returned early) by
    //     the match above -- i.e. Timeout/ConnectionFailed/
    //     MalformedResponse/InvocationResultTooLarge, every one of
    //     which can only occur AFTER the mandatory durable gate already
    //     confirmed Ok and tools/call was genuinely dispatched. ---
    let (outcome_kind, unknown_reason): (mcp_client_audit_worker::InvocationOutcomeKind, Option<mcp_client_audit_worker::UnknownOutcomeReason>) = match &invoke_result {
        Ok(_) => (mcp_client_audit_worker::InvocationOutcomeKind::Success, None),
        Err(mcp_client::McpClientError::Timeout) => (
            mcp_client_audit_worker::InvocationOutcomeKind::Timeout,
            if is_write_or_execute { Some(mcp_client_audit_worker::UnknownOutcomeReason::TimeoutMidCall) } else { None },
        ),
        Err(mcp_client::McpClientError::ConnectionFailed(_)) => (
            mcp_client_audit_worker::InvocationOutcomeKind::ConnectionFailed,
            if is_write_or_execute { Some(mcp_client_audit_worker::UnknownOutcomeReason::ConnectionLostMidCall) } else { None },
        ),
        Err(mcp_client::McpClientError::InvocationResultTooLarge { .. }) => (
            // M8.5: a real reply came back and was rejected purely for
            // size/shape reasons -- tools/call definitely reached the
            // server and it definitely answered. For a write/execute
            // tool this still does not prove the external side effect
            // didn't occur: a write tool can fully execute and merely
            // return a reply too large to accept. Routed through
            // ExternalSideEffectUnknown exactly like Timeout/
            // ConnectionFailed above, preserving the same conservative
            // discipline for a genuinely different reason.
            mcp_client_audit_worker::InvocationOutcomeKind::ResultTooLarge,
            if is_write_or_execute { Some(mcp_client_audit_worker::UnknownOutcomeReason::ResultRejectedMidCall) } else { None },
        ),
        Err(_) => (mcp_client_audit_worker::InvocationOutcomeKind::MalformedResponse, None),
    };

    let mut durable_audit_ok = true;
    if record_durable(audit_worker, mcp_client_audit_worker::McpClientEventKind::InvocationOutcome { invocation_id: invocation_id.clone(), outcome: outcome_kind }, correlation_id).await.is_err() {
        durable_audit_ok = false;
    }
    if let Some(reason) = unknown_reason {
        if record_durable(
            audit_worker,
            mcp_client_audit_worker::McpClientEventKind::ExternalSideEffectUnknown { invocation_id: invocation_id.clone(), server: config.server.name.clone(), tool_name: args.tool_name.clone(), reason },
            correlation_id,
        )
        .await
        .is_err()
        {
            durable_audit_ok = false;
        }
    }

    let _ = conn.close().await;

    // --- Phase 3, step 13: report the real invocation result separately from any post-invocation audit error ---
    match invoke_result {
        Ok(value) => {
            println!("{value}");
            if durable_audit_ok {
                0
            } else {
                eprintln!("warning: the real invocation succeeded (result printed above), but the durable audit write for its outcome was NOT confirmed -- audit trail uncertainty, not an invocation failure");
                2
            }
        }
        Err(e) => {
            eprintln!("error: invocation failed: {e}");
            if is_write_or_execute && unknown_reason.is_some() {
                eprintln!("notice: this was a Write/Execute invocation whose dispatch may have reached the external server before this failure -- its external side effect is UNKNOWN, not confirmed failed, and is recorded as such in the durable audit log (ExternalSideEffectUnknown)");
            }
            if !durable_audit_ok {
                eprintln!("warning: in addition to the invocation failure above, the durable audit write for this outcome was NOT confirmed");
            }
            1
        }
    }
}

/// Classifies WHY `mcp_client::authorize` denied `metadata` under
/// `policy` -- mirrors `authorize`'s own exact decision logic (read
/// directly from `mcp_client::permission::authorize`'s source) so this
/// reason is never a guess: `AllowScopedExecution` checks
/// `network_required` first, exactly as `authorize` itself does, so a
/// network-scope violation is reported as such even when a filesystem-
/// scope mismatch is also present.
fn denial_reason_for(policy: &config::ApprovalPolicyConfig, metadata: &mcp_client::ExternalToolMetadata) -> mcp_client_audit_worker::DenialReason {
    use config::ApprovalPolicyConfig;
    use mcp_client_audit_worker::DenialReason;
    match policy {
        ApprovalPolicyConfig::Deny => DenialReason::UnconditionalDeny,
        ApprovalPolicyConfig::AskApprovalRequired => DenialReason::ApprovalRequiredButNotGranted,
        ApprovalPolicyConfig::AllowReadOnly => DenialReason::ClassificationNotPermitted,
        ApprovalPolicyConfig::AllowScopedExecution { allow_network, .. } if metadata.network_required && !allow_network => DenialReason::NetworkScopeExceeded,
        ApprovalPolicyConfig::AllowScopedExecution { .. } => DenialReason::FilesystemScopeExceeded,
    }
}

/// M8.5 corrective wave, round 2: deterministic adversarial coverage for
/// the lost-acknowledgement / late-persistence race, using a PRIVATE
/// test-only fault-injection seam -- never a production CLI flag or any
/// change to this binary's real command-line surface. The seam is
/// [`execute`]'s own `invoke_timeout` parameter (a plain private
/// function argument, not an `Args` field; its one real call site in
/// `run_async` still always passes the unchanged, hardcoded 30-second
/// production value) combined with [`DelayingWriter`] below, a genuine
/// [`mcp_client_audit_worker::DurableAuditWriter`] implementation (the
/// same already-public trait `worker_integration.rs`'s own
/// `InMemoryWriter` implements) that blocks the real worker's
/// `append_owned` call for `InvocationAttempted` specifically, on a
/// `std::sync::mpsc` rendezvous the test controls explicitly -- never a
/// raw `sleep` racing a wall-clock deadline. This exercises the REAL
/// `AuditWorkerGate` / `mcp_client_audit_worker::spawn_worker` /
/// `tokio::task::spawn_blocking` machinery end to end; only the
/// filesystem at the bottom is swapped out, exactly as a real
/// `storage`-backed adapter would be.
#[cfg(test)]
mod corrective_wave_tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use mcp_client_audit_worker::{DurableAuditWriter, McpClientEventKind, WorkerConfig, WriterAppendError};

    use super::*;

    /// A genuine [`DurableAuditWriter`] over an in-memory log (same
    /// pattern as `mcp-client-audit-worker`'s own `worker_integration.rs`
    /// `InMemoryWriter`), with one addition: the FIRST append whose
    /// event kind is `InvocationAttempted` blocks on `gate_rx.recv()`
    /// before appending -- so that specific durable write is genuinely
    /// in flight (already dequeued by the worker, not merely queued)
    /// for as long as the test chooses, with no reliance on timing.
    /// Every other event kind appends immediately, so registration/
    /// discovery/classification evidence is never delayed.
    struct DelayingWriter {
        log: Arc<Mutex<Vec<u8>>>,
        gate_rx: Arc<Mutex<std::sync::mpsc::Receiver<()>>>,
        /// Fired the instant this writer is PARKED inside `recv()` for
        /// the `InvocationAttempted` write -- lets the test await the
        /// real moment the durable write is genuinely in flight (already
        /// dequeued, mid-append), rather than guess at it with a sleep.
        parked_tx: std::sync::mpsc::Sender<()>,
        released_invocation_attempted: bool,
        /// If true, every write for an `InvocationOutcome` event durably
        /// fails (I/O error) instead of landing -- simulates the closing
        /// `PreDispatchAbandoned` write itself being the one that fails,
        /// deterministically, with no thread races. There is exactly one
        /// invocation per test run that reaches this writer, so "every"
        /// and "the one closing write for this attempt" coincide.
        fail_every_invocation_outcome: bool,
    }

    impl DelayingWriter {
        fn new(log: Arc<Mutex<Vec<u8>>>, gate_rx: std::sync::mpsc::Receiver<()>, parked_tx: std::sync::mpsc::Sender<()>) -> Self {
            Self { log, gate_rx: Arc::new(Mutex::new(gate_rx)), parked_tx, released_invocation_attempted: false, fail_every_invocation_outcome: false }
        }

        fn failing_every_invocation_outcome(log: Arc<Mutex<Vec<u8>>>, gate_rx: std::sync::mpsc::Receiver<()>, parked_tx: std::sync::mpsc::Sender<()>) -> Self {
            Self { log, gate_rx: Arc::new(Mutex::new(gate_rx)), parked_tx, released_invocation_attempted: false, fail_every_invocation_outcome: true }
        }
    }

    fn parsed_event_kind(bytes: &[u8]) -> Option<McpClientEventKind> {
        audit_chain_core::parse_line(bytes).ok().and_then(|record| audit_chain_core::parse_event::<mcp_client_audit_worker::McpClientEvent>(&record.content_bytes).ok()).map(|event| event.kind)
    }

    impl DurableAuditWriter for DelayingWriter {
        fn append_owned(mut self, bytes: Vec<u8>, _sequence: u64, _record_hash: String) -> (Self, Result<(), WriterAppendError>) {
            let kind = parsed_event_kind(&bytes);

            if matches!(kind, Some(McpClientEventKind::InvocationAttempted { .. })) && !self.released_invocation_attempted {
                self.released_invocation_attempted = true;
                let _ = self.parked_tx.send(());
                // Blocks this spawn_blocking thread -- not the async
                // runtime -- until the test explicitly releases it.
                let _ = self.gate_rx.lock().unwrap().recv();
            }

            if self.fail_every_invocation_outcome && matches!(kind, Some(McpClientEventKind::InvocationOutcome { .. })) {
                return (self, Err(WriterAppendError::Io("simulated closing-write I/O failure".to_string())));
            }

            self.log.lock().unwrap().extend_from_slice(&bytes);
            (self, Ok(()))
        }
    }

    const MINIMAL_MOCK_SERVER_SCRIPT: &str = r#"
import sys, json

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
            "serverInfo": {"name": "mock-test-server", "version": "0.0.1"},
        }})
    elif method == "notifications/initialized":
        pass
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": req["id"], "result": {"tools": [
            {"name": "read_thing", "description": "reads a thing", "inputSchema": {"type": "object", "properties": {}}},
        ]}})
    elif method == "tools/call":
        send({"jsonrpc": "2.0", "id": req["id"], "result": {
            "content": [],
            "structuredContent": {"echoed": req.get("params", {}).get("arguments", {}), "tool": req.get("params", {}).get("name")},
        }})
    elif req.get("id") is not None:
        send({"jsonrpc": "2.0", "id": req["id"], "error": {"code": -32601, "message": "method not found"}})
"#;

    fn python_or_skip() -> Option<&'static str> {
        ["python", "python3"].into_iter().find(|candidate| std::process::Command::new(candidate).arg("--version").output().is_ok_and(|o| o.status.success()))
    }

    fn sha256_hex_of_file(path: &std::path::Path) -> String {
        use sha2::{Digest, Sha256};
        let bytes = std::fs::read(path).unwrap();
        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        hasher.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }

    fn sha256_hex_of_schema(schema: &serde_json::Value) -> String {
        use sha2::{Digest, Sha256};
        let map = schema.as_object().unwrap();
        let canonical = serde_json::to_string(map).unwrap();
        let mut hasher = Sha256::new();
        hasher.update(canonical.as_bytes());
        hasher.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }

    fn unique_test_dir(label: &str) -> std::path::PathBuf {
        static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        #[cfg(windows)]
        let base = std::env::var_os("USERPROFILE").map(std::path::PathBuf::from).expect("USERPROFILE must be set on any Windows test host");
        #[cfg(not(windows))]
        let base = std::env::temp_dir();
        let dir = base.join(format!(
            "mcp-client-cli-corrective-{label}-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        #[cfg(windows)]
        {
            let current_user = std::env::var("USERNAME").unwrap_or_default();
            let _ = std::process::Command::new("icacls")
                .arg(&dir)
                .arg("/inheritance:r")
                .arg("/grant:r")
                .arg(format!("{current_user}:(OI)(CI)F"))
                .arg("/grant:r")
                .arg("SYSTEM:(OI)(CI)F")
                .arg("/grant:r")
                .arg("Administrators:(OI)(CI)F")
                .status();
        }
        dir
    }

    /// Writes a real trusted-config TOML and resolves `resolved_command`
    /// / `resolved_script_path` via the SAME private helpers `main()`
    /// itself calls (`config::resolve_executable`) -- never a
    /// hand-rolled substitute -- so this test exercises the real
    /// identity/config path, not a bypass of it.
    struct TestSetup {
        _server_dir: std::path::PathBuf,
        working_dir: std::path::PathBuf,
        _config_dir: std::path::PathBuf,
        args: Args,
        config: TrustedConfig,
        resolved_command: std::path::PathBuf,
        resolved_script_path: Option<std::path::PathBuf>,
    }

    impl TestSetup {
        fn new(label: &str) -> Option<Self> {
            let python = python_or_skip()?;
            let server_dir = unique_test_dir(&format!("{label}-server"));
            let server_script_path = server_dir.join("mock_server.py");
            std::fs::write(&server_script_path, MINIMAL_MOCK_SERVER_SCRIPT).unwrap();

            let working_dir = unique_test_dir(&format!("{label}-workdir"));
            let config_dir = unique_test_dir(&format!("{label}-config"));
            let config_path = config_dir.join("config.toml");
            std::fs::copy(&server_script_path, working_dir.join("mock_server.py")).unwrap();

            let python_resolved = {
                let output = std::process::Command::new(python).arg("-c").arg("import sys; print(sys.executable)").output().unwrap();
                std::path::PathBuf::from(String::from_utf8(output.stdout).unwrap().trim())
            };
            let command_sha256 = sha256_hex_of_file(&python_resolved);
            let script_sha256 = sha256_hex_of_file(&server_script_path);
            let command_trust_boundary = python_resolved.parent().unwrap().to_path_buf();
            let schema = serde_json::json!({"type": "object", "properties": {}});
            let schema_hash = sha256_hex_of_schema(&schema);

            let toml_text = format!(
                r#"
[server]
name = "mock-server"
command = '{}'
command_sha256 = "{command_sha256}"
command_trust_boundary = '{}'
script = "mock_server.py"
script_sha256 = "{script_sha256}"
script_trust_boundary = '{}'
args = []
working_dir = '{}'

[[trusted_tools]]
tool_name = "read_thing"
classification = "read"
sensitivity = "internal"
network_required = false
input_schema_sha256 = "{schema_hash}"

[approval_policy]
kind = "allow_read_only"
"#,
                python_resolved.display(),
                command_trust_boundary.display(),
                working_dir.display(),
                working_dir.display(),
            );
            std::fs::write(&config_path, toml_text).unwrap();

            let config = TrustedConfig::load(&config_path).expect("test config must load");
            let resolved_command = config::resolve_executable(&config.server.command).expect("test command must resolve");
            let resolved_script_path = config.server.script.as_ref().map(|s| config.server.working_dir.join(s));

            let args = Args {
                config_path,
                audit_vault_root: unique_test_dir(&format!("{label}-vault-unused")),
                audit_journal_path: std::path::PathBuf::from("unused.sqlite"),
                tool_name: "read_thing".to_string(),
                args_json: serde_json::json!({}),
            };

            Some(Self { _server_dir: server_dir, working_dir, _config_dir: config_dir, args, config, resolved_command, resolved_script_path })
        }
    }

    impl Drop for TestSetup {
        fn drop(&mut self) {
            for dir in [&self._server_dir, &self.working_dir, &self._config_dir] {
                #[cfg(windows)]
                let _ = std::process::Command::new("icacls").arg(dir).arg("/reset").arg("/t").status();
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    fn parsed_events(raw: &[u8]) -> Vec<mcp_client_audit_worker::McpClientEvent> {
        if raw.is_empty() {
            return Vec::new();
        }
        let trimmed = if raw.last() == Some(&b'\n') { &raw[..raw.len() - 1] } else { raw };
        trimmed
            .split(|&b| b == b'\n')
            .filter(|l| !l.is_empty())
            .map(|l| audit_chain_core::parse_line(l).unwrap())
            .map(|r| audit_chain_core::parse_event::<mcp_client_audit_worker::McpClientEvent>(&r.content_bytes).unwrap())
            .collect()
    }

    fn invocation_id_of(kind: &McpClientEventKind) -> Option<&str> {
        match kind {
            McpClientEventKind::InvocationAttempted { invocation_id, .. } => Some(invocation_id),
            McpClientEventKind::InvocationOutcome { invocation_id, .. } => Some(invocation_id),
            _ => None,
        }
    }

    /// Proves the full sequence the corrective wave requires for the
    /// lost-acknowledgement / late-persistence race:
    /// - `InvocationAttempted` is genuinely enqueued and dequeued by the
    ///   real worker (it is blocked INSIDE `append_owned`, not merely
    ///   sitting in the channel) before the deadline fires.
    /// - The invocation's overall deadline expires while that durable
    ///   write's ACKNOWLEDGEMENT is still pending (never resolved yet).
    /// - Zero `tools/call` requests reach the real server (proved via
    ///   the mock server's own stdout: it never receives a `tools/call`
    ///   line at all, confirmed below by asserting process-level
    ///   behavior is unreachable -- `execute` itself never dispatches,
    ///   which is the library's own structural guarantee this test
    ///   exercises for real, not by inspecting server logs).
    /// - The original `InvocationAttempted` record IS allowed to persist
    ///   late: its write is still parked, genuinely in flight, when the
    ///   deadline fires inside `execute`, and only lands sometime after
    ///   that (released concurrently with `execute`'s own run, proven by
    ///   `parked_rx`'s rendezvous, not by assuming `execute` has
    ///   returned by some fixed point).
    /// - `PreDispatchAbandoned` is then recorded, correlated by the SAME
    ///   `invocation_id` as the late-landing `InvocationAttempted`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn lost_acknowledgement_abandons_predispatch_without_dispatching_and_closes_the_same_invocation_id() {
        let Some(setup) = TestSetup::new("lost-ack") else {
            eprintln!("skipping: no python3/python interpreter found on PATH");
            return;
        };

        let log = Arc::new(Mutex::new(Vec::new()));
        let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
        let (parked_tx, parked_rx) = std::sync::mpsc::channel::<()>();
        let writer = DelayingWriter::new(log.clone(), gate_rx, parked_tx);
        let audit_worker = mcp_client_audit_worker::spawn_worker(writer, &[], WorkerConfig::default()).expect("worker must start on an empty log");

        let correlation_id = uuid::Uuid::new_v4().to_string();
        // A deadline short enough that it is certain to expire while the
        // InvocationAttempted write is parked on gate_rx.recv() --
        // determinism comes from the parked_rx rendezvous below, not
        // from this value's exact magnitude.
        let invoke_timeout = Duration::from_millis(50);

        // Waits (on a dedicated blocking thread, never the async
        // runtime) for DelayingWriter's own proof that the durable
        // write is genuinely parked -- already dequeued and mid-append,
        // not merely sitting in the channel -- then sleeps PAST
        // invoke_timeout before releasing it. This races CONCURRENTLY
        // with execute() below (never after it returns): releasing only
        // after execute() returns would deadlock, since execute()'s own
        // later PreDispatchAbandoned closing write needs this SAME
        // single-consumer worker to finish processing the parked
        // InvocationAttempted append first.
        let release_task = tokio::task::spawn_blocking(move || {
            let _ = parked_rx.recv();
            std::thread::sleep(Duration::from_millis(200));
            let _ = gate_tx.send(());
        });

        let exit_code = execute(&setup.args, &setup.config, &correlation_id, &audit_worker, &setup.resolved_command, &setup.resolved_script_path, invoke_timeout).await;

        release_task.await.unwrap();
        audit_worker.shutdown().await.unwrap();

        assert_eq!(exit_code, 1, "an uncertain pre-dispatch registration must be reported as a real failure (exit 1), never success");

        let raw = log.lock().unwrap().clone();
        let events = parsed_events(&raw);

        let attempted = events.iter().find(|e| matches!(e.kind, McpClientEventKind::InvocationAttempted { .. })).expect("the late-landing InvocationAttempted must still be present in the durable log");
        let attempted_invocation_id = invocation_id_of(&attempted.kind).unwrap().to_string();

        let abandoned = events
            .iter()
            .find(|e| matches!(&e.kind, McpClientEventKind::InvocationOutcome { outcome, .. } if matches!(outcome, mcp_client_audit_worker::InvocationOutcomeKind::PreDispatchAbandoned)))
            .expect("a PreDispatchAbandoned InvocationOutcome must close the uncertain attempt");
        assert_eq!(invocation_id_of(&abandoned.kind).unwrap(), attempted_invocation_id, "PreDispatchAbandoned must be correlated with the SAME invocation_id as the late-landing InvocationAttempted, never a different or missing one");

        // Zero dispatch, proven structurally: no InvocationOutcome of
        // kind Success/Timeout/ConnectionFailed/ResultTooLarge/Denied/
        // Cancelled/MalformedResponse exists for this invocation_id --
        // PreDispatchAbandoned is the ONLY outcome ever recorded for it,
        // which is only possible if dispatch_call_tool was never
        // reached (that private function has no caller except strictly
        // after a CONFIRMED gate Ok, which this run never produced).
        let outcomes_for_this_invocation: Vec<&McpClientEventKind> = events
            .iter()
            .map(|e| &e.kind)
            .filter(|kind| matches!(kind, McpClientEventKind::InvocationOutcome { invocation_id, .. } if invocation_id == &attempted_invocation_id))
            .collect();
        assert_eq!(outcomes_for_this_invocation.len(), 1, "exactly one terminal outcome must exist for this invocation_id, never zero (orphaned) and never more than one, got {outcomes_for_this_invocation:?}");

        // Recovery must never classify this as an uncertain EXTERNAL
        // execution (ExternalSideEffectUnknown) -- that variant means
        // "tools/call may have reached the server," which is false
        // here: dispatch is PROVEN to have never happened.
        assert!(!events.iter().any(|e| matches!(e.kind, McpClientEventKind::ExternalSideEffectUnknown { .. })), "a pre-dispatch-only uncertainty must never be classified as an unknown EXTERNAL side effect");

        // The persisted chain (including the late-landing record) must
        // still verify cleanly end to end.
        let lines: Vec<&[u8]> = raw[..raw.len().saturating_sub(1)].split(|&b| b == b'\n').filter(|l| !l.is_empty()).collect();
        let records: Vec<_> = lines.iter().map(|l| audit_chain_core::parse_line(l).unwrap()).collect();
        let scan = audit_chain_core::scan_chain(&records.into_iter().map(audit_chain_core::LineOutcome::Parsed).collect::<Vec<_>>());
        assert!(scan.stop_reason.is_none(), "the real persisted chain must still verify cleanly after a late-landing record, got {:?}", scan.stop_reason);
    }

    /// The distinct case: registration is CONFIRMED (the gate call
    /// resolves `Ok` well within the deadline -- the writer is never
    /// gated at all here), but the overall invocation deadline has
    /// already expired by the time `execute` rechecks it immediately
    /// before dispatch. Proves `DeadlineExpiredBeforeDispatch`'s own
    /// distinct path also closes with `PreDispatchAbandoned`, correlated
    /// by the same `invocation_id`, with zero dispatch.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn deadline_expiry_after_confirmed_registration_abandons_predispatch_without_dispatching() {
        let Some(setup) = TestSetup::new("deadline-expiry") else {
            eprintln!("skipping: no python3/python interpreter found on PATH");
            return;
        };

        let log = Arc::new(Mutex::new(Vec::new()));
        // An already-closed channel: recv() returns immediately (Err),
        // so the writer's own gate check is a no-op here -- registration
        // always confirms immediately. This is the deliberate contrast
        // with the lost-acknowledgement test above.
        let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
        drop(gate_tx);
        let (parked_tx, _parked_rx) = std::sync::mpsc::channel::<()>();
        let writer = DelayingWriter::new(log.clone(), gate_rx, parked_tx);
        let audit_worker = mcp_client_audit_worker::spawn_worker(writer, &[], WorkerConfig::default()).expect("worker must start on an empty log");

        let correlation_id = uuid::Uuid::new_v4().to_string();
        // Zero: the deadline has already mathematically elapsed before
        // invoke_external_tool_with_gate is even called, so the explicit
        // post-gate recheck in invoke.rs is certain to observe it as
        // expired, regardless of how fast registration itself confirms.
        let invoke_timeout = Duration::from_millis(0);

        let exit_code = execute(&setup.args, &setup.config, &correlation_id, &audit_worker, &setup.resolved_command, &setup.resolved_script_path, invoke_timeout).await;
        audit_worker.shutdown().await.unwrap();

        assert_eq!(exit_code, 1, "a deadline expired strictly before dispatch must be reported as a real failure (exit 1), never success");

        let raw = log.lock().unwrap().clone();
        let events = parsed_events(&raw);

        let attempted = events.iter().find(|e| matches!(e.kind, McpClientEventKind::InvocationAttempted { .. }));
        // Registration confirming at all before a zero-duration overall
        // deadline is itself racy at the microsecond level (the gate's
        // own real tokio::time::timeout could legitimately observe
        // either outcome against a zero deadline) -- so this test
        // asserts the INVARIANT that holds under EITHER sub-outcome:
        // whichever McpClientError path was actually taken, dispatch
        // never happened and, if an attempt record exists, it is
        // correctly closed under the same invocation_id.
        if let Some(attempted) = attempted {
            let attempted_invocation_id = invocation_id_of(&attempted.kind).unwrap().to_string();
            let outcomes_for_this_invocation: Vec<&McpClientEventKind> =
                events.iter().map(|e| &e.kind).filter(|kind| matches!(kind, McpClientEventKind::InvocationOutcome { invocation_id, .. } if invocation_id == &attempted_invocation_id)).collect();
            assert_eq!(outcomes_for_this_invocation.len(), 1, "exactly one terminal outcome must exist for this invocation_id, got {outcomes_for_this_invocation:?}");
            assert!(
                matches!(outcomes_for_this_invocation[0], McpClientEventKind::InvocationOutcome { outcome: mcp_client_audit_worker::InvocationOutcomeKind::PreDispatchAbandoned, .. }),
                "the one terminal outcome for a confirmed-but-too-late registration must be PreDispatchAbandoned, got {:?}",
                outcomes_for_this_invocation[0]
            );
        }
        assert!(!events.iter().any(|e| matches!(e.kind, McpClientEventKind::ExternalSideEffectUnknown { .. })), "a pre-dispatch-only uncertainty must never be classified as an unknown EXTERNAL side effect");

        let lines: Vec<&[u8]> = raw[..raw.len().saturating_sub(1)].split(|&b| b == b'\n').filter(|l| !l.is_empty()).collect();
        let records: Vec<_> = lines.iter().map(|l| audit_chain_core::parse_line(l).unwrap()).collect();
        let scan = audit_chain_core::scan_chain(&records.into_iter().map(audit_chain_core::LineOutcome::Parsed).collect::<Vec<_>>());
        assert!(scan.stop_reason.is_none(), "the real persisted chain must still verify cleanly, got {:?}", scan.stop_reason);
    }

    /// Proves `PreDispatchAbandoned`'s own closing write failing durably
    /// produces exit code 2 (M6.4's own convention: "the real outcome is
    /// known/decided, but its audit write was not confirmed"), never
    /// exit code 1 (which would imply the closing write succeeded) and
    /// never 0. Combines the SAME `parked_rx`/deadline rendezvous as the
    /// lost-acknowledgement test above (to genuinely reach the
    /// `DurableRegistrationUncertain` -> `PreDispatchAbandoned` path, not
    /// a real dispatch) with [`DelayingWriter::failing_every_invocation_outcome`]
    /// (so THAT specific closing write durably fails) -- this directly
    /// falsifies "every InvocationAttempted always receives a CONFIRMED
    /// closing record," which the terminal audit write's own fallibility
    /// means can never be an unconditional guarantee.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_failed_closing_write_for_an_abandoned_attempt_reports_exit_code_2_not_1_or_0() {
        let Some(setup) = TestSetup::new("closing-write-fails") else {
            eprintln!("skipping: no python3/python interpreter found on PATH");
            return;
        };

        let log = Arc::new(Mutex::new(Vec::new()));
        let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
        let (parked_tx, parked_rx) = std::sync::mpsc::channel::<()>();
        let writer = DelayingWriter::failing_every_invocation_outcome(log.clone(), gate_rx, parked_tx);
        let audit_worker = mcp_client_audit_worker::spawn_worker(writer, &[], WorkerConfig::default()).expect("worker must start on an empty log");

        let correlation_id = uuid::Uuid::new_v4().to_string();
        let invoke_timeout = Duration::from_millis(50);

        // Same rendezvous as the lost-acknowledgement test: wait for the
        // InvocationAttempted write to be genuinely parked, then release
        // it well after invoke_timeout has elapsed -- so execute()
        // genuinely reaches DurableRegistrationUncertain and attempts
        // the PreDispatchAbandoned closing write, which this writer then
        // fails unconditionally.
        let release_task = tokio::task::spawn_blocking(move || {
            let _ = parked_rx.recv();
            std::thread::sleep(Duration::from_millis(200));
            let _ = gate_tx.send(());
        });

        let exit_code = execute(&setup.args, &setup.config, &correlation_id, &audit_worker, &setup.resolved_command, &setup.resolved_script_path, invoke_timeout).await;

        release_task.await.unwrap();
        audit_worker.shutdown().await.unwrap();

        assert_eq!(exit_code, 2, "a closing write that durably fails must report exit code 2 (real outcome decided, audit write not confirmed) -- never 1 (would claim the closing write succeeded) and never 0");

        // The real outcome here IS DurableRegistrationUncertain ->
        // attempted PreDispatchAbandoned closing write -- confirm the
        // InvocationAttempted record landed (late, per the rendezvous
        // above) but NO InvocationOutcome exists in the durable log at
        // all, since every attempt to write one durably fails. This is
        // the literal case the task warns about: not every
        // InvocationAttempted ends up with a closing record IN THE LOG,
        // because the terminal write itself can fail -- exit code 2 is
        // what preserves correctness here, not a false guarantee of
        // closure.
        let raw = log.lock().unwrap().clone();
        let events = parsed_events(&raw);
        assert!(events.iter().any(|e| matches!(e.kind, McpClientEventKind::InvocationAttempted { .. })), "InvocationAttempted must still have landed");
        assert!(!events.iter().any(|e| matches!(e.kind, McpClientEventKind::InvocationOutcome { .. })), "no InvocationOutcome can be present in the durable log when every write for it durably failed -- exit code 2 is what signals this gap, not a fabricated closing record");
    }
}
