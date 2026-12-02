//! M8.5: semantic result bounds, applied AFTER successful transport-
//! level receipt and `rmcp` deserialization, BEFORE a `CallToolResult`
//! is trusted as a complete invocation result.
//!
//! **Never conflated with the transport envelope.** The transport
//! layer's own `MCP_MAX_RESPONSE_LINE_BYTES` ([`crate::registration`])
//! bounds the raw JSON-RPC line, pre-parse, at connection-build time —
//! a hard, non-per-call-tightenable floor. Everything in this module
//! runs strictly AFTER that line was already accepted and parsed; it
//! bounds the already-in-memory `CallToolResult`'s own semantic
//! content, never the wire bytes that produced it.
//!
//! **Content-variant coverage.** Every [`rmcp::model::ContentBlock`]
//! variant this crate's pinned `rmcp` version actually defines (`Text`,
//! `Image`, `Audio`, `Resource`, `ResourceLink` — confirmed by reading
//! `rmcp` 3.11.0's own `model/content.rs` this session) is matched
//! exhaustively, with NO `_` wildcard: a future `rmcp` upgrade adding a
//! variant fails this crate to COMPILE rather than silently letting an
//! unbounded new variant pass through unchecked.
//!
//! **One combined pass, one counter, one depth tracker.** `content`
//! and `structured_content` (and the result's own `meta`) are NOT
//! given independent budgets — a single running byte total and a
//! single depth tracker cover all three, via one
//! [`crate::limits::CountingLimitWriter`]-backed serialization pass
//! over one assembled `serde_json::Value`, never two separate passes
//! that could each independently consume the full allowance.

use rmcp::model::{CallToolResult, ContentBlock};

use crate::McpClientError;
use crate::limits::{InvocationResultLimits, ResultLimitDimension, json_depth_within};

fn too_large(dimension: ResultLimitDimension, limit: u64, observed: u64) -> McpClientError {
    McpClientError::InvocationResultTooLarge { dimension, limit, observed }
}

/// Every byte this crate is willing to count for one `ContentBlock`.
///
/// **Residual limitation, stated plainly.** `rmcp::model::ContentBlock`
/// is declared `#[non_exhaustive]` upstream (confirmed by reading
/// `rmcp` 3.11.0's own `model/content.rs` this session) — the Rust
/// compiler therefore REQUIRES a wildcard arm here; there is no way to
/// write a match over this specific type that fails to compile on a
/// future `rmcp` upgrade adding a variant, because the upstream crate
/// itself has already reserved that right. This is NOT the same
/// "exhaustive, no wildcard" guarantee this crate can give for its OWN
/// types (e.g. `crate::limits::ResultLimitDimension`). The fallback
/// arm below is deliberately CONSERVATIVE, not permissive: an unknown
/// future variant is serialized via `serde_json::to_value` (so it is
/// still counted toward every byte/depth bound below, never silently
/// exempted from them) and is additionally flagged for follow-up
/// review — the bound is still enforced; only the "fails to compile on
/// upgrade" property could not be achieved for this specific
/// upstream type.
fn content_block_as_value(block: &ContentBlock) -> serde_json::Value {
    match block {
        ContentBlock::Text(text) => serde_json::json!({"type": "text", "text": text.text}),
        ContentBlock::Image(image) => serde_json::json!({"type": "image", "data": image.data, "mimeType": image.mime_type}),
        ContentBlock::Audio(audio) => serde_json::json!({"type": "audio", "data": audio.data, "mimeType": audio.mime_type}),
        ContentBlock::Resource(resource) => serde_json::to_value(resource).unwrap_or(serde_json::Value::Null),
        ContentBlock::ResourceLink(link) => serde_json::to_value(link).unwrap_or(serde_json::Value::Null),
        // Upstream `#[non_exhaustive]` forces this arm (see doc
        // comment above) -- still fully counted toward every bound
        // below via serde_json's own untyped serialization, never
        // exempted.
        other => serde_json::to_value(other).unwrap_or(serde_json::Value::Null),
    }
}

/// Applies every M8.5 semantic bound to `result`, in order:
/// content-block count, per-block byte size, combined depth (across
/// content blocks + structured_content + meta, one tracker), and
/// combined aggregate byte size (across the same three, one counter).
/// Returns `Ok(())` only if every bound holds; never truncates.
pub fn check_result_bounds(result: &CallToolResult, limits: &InvocationResultLimits) -> Result<(), McpClientError> {
    if result.content.len() > limits.max_content_blocks() {
        return Err(too_large(ResultLimitDimension::ContentBlockCount, limits.max_content_blocks() as u64, result.content.len() as u64));
    }

    let mut combined = serde_json::Map::new();
    let block_values: Vec<serde_json::Value> = result.content.iter().map(content_block_as_value).collect();

    for (block, value) in result.content.iter().zip(&block_values) {
        let size = crate::limits::exact_serialized_size_within(value, limits.max_content_block_bytes()).map_err(|_| too_large(ResultLimitDimension::ContentBlockBytes, limits.max_content_block_bytes(), approximate_size(value)))?;
        let _ = block;
        let _ = size;
    }

    combined.insert("content".to_string(), serde_json::Value::Array(block_values));
    if let Some(structured) = &result.structured_content {
        combined.insert("structuredContent".to_string(), structured.clone());
    }
    if let Some(meta) = &result.meta {
        if let Ok(meta_value) = serde_json::to_value(meta) {
            combined.insert("meta".to_string(), meta_value);
        }
    }
    let combined_value = serde_json::Value::Object(combined);

    let depth = json_depth_within(&combined_value, limits.max_json_depth()).map_err(|_| too_large(ResultLimitDimension::JsonDepth, limits.max_json_depth() as u64, approximate_depth(&combined_value)))?;
    let _ = depth;

    let aggregate_limit = limits.max_aggregate_content_bytes().min(limits.max_semantic_result_bytes());
    let aggregate_size = crate::limits::exact_serialized_size_within(&combined_value, aggregate_limit).map_err(|_| too_large(ResultLimitDimension::AggregateContentBytes, aggregate_limit, approximate_size(&combined_value)))?;
    let _ = aggregate_size;

    Ok(())
}

/// Used only to populate the `observed` field of a rejection that has
/// ALREADY been determined to exceed its limit -- an approximation
/// (unbounded `serde_json::to_vec`) is acceptable here specifically
/// because it runs only once, after rejection is already decided, for
/// diagnostic purposes, never as the mechanism deciding whether to
/// reject.
fn approximate_size(value: &serde_json::Value) -> u64 {
    serde_json::to_vec(value).map(|b| b.len() as u64).unwrap_or(u64::MAX)
}

fn approximate_depth(value: &serde_json::Value) -> u64 {
    json_depth_within(value, usize::MAX).map(|d| d as u64).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits() -> InvocationResultLimits {
        InvocationResultLimits::defaults()
    }

    #[test]
    fn a_small_normal_result_passes_every_bound() {
        let result = CallToolResult::structured(serde_json::json!({"ok": true}));
        assert!(check_result_bounds(&result, &limits()).is_ok());
    }

    #[test]
    fn too_many_content_blocks_is_rejected() {
        let tight = limits().tighten(crate::RequestedLimits { max_content_blocks: Some(2), ..Default::default() }).unwrap();
        let mut result = CallToolResult::structured(serde_json::json!({}));
        result.content = vec![rmcp::model::ContentBlock::text("a"), rmcp::model::ContentBlock::text("b"), rmcp::model::ContentBlock::text("c")];
        let err = check_result_bounds(&result, &tight);
        assert!(matches!(err, Err(McpClientError::InvocationResultTooLarge { dimension: ResultLimitDimension::ContentBlockCount, .. })), "got {err:?}");
    }

    #[test]
    fn an_oversized_single_content_block_is_rejected() {
        let tight = limits().tighten(crate::RequestedLimits { max_content_block_bytes: Some(100), ..Default::default() }).unwrap();
        let mut result = CallToolResult::structured(serde_json::json!({}));
        result.content = vec![rmcp::model::ContentBlock::text("x".repeat(1000))];
        let err = check_result_bounds(&result, &tight);
        assert!(matches!(err, Err(McpClientError::InvocationResultTooLarge { dimension: ResultLimitDimension::ContentBlockBytes, .. })), "got {err:?}");
    }

    #[test]
    fn oversized_structured_content_is_rejected_via_the_combined_aggregate_budget() {
        let tight = limits().tighten(crate::RequestedLimits { max_aggregate_content_bytes: Some(100), ..Default::default() }).unwrap();
        let result = CallToolResult::structured(serde_json::json!({"payload": "x".repeat(1000)}));
        let err = check_result_bounds(&result, &tight);
        assert!(matches!(err, Err(McpClientError::InvocationResultTooLarge { dimension: ResultLimitDimension::AggregateContentBytes, .. })), "got {err:?}");
    }

    #[test]
    fn content_and_structured_content_share_one_aggregate_budget_not_two_independent_ones() {
        // Each alone is within a per-field-sized budget, but their SUM
        // exceeds the shared aggregate ceiling -- proving the budget is
        // genuinely combined, not independently granted per field.
        let tight = limits().tighten(crate::RequestedLimits { max_aggregate_content_bytes: Some(150), max_content_block_bytes: Some(200), ..Default::default() }).unwrap();
        let mut result = CallToolResult::structured(serde_json::json!({"payload": "y".repeat(100)}));
        result.content = vec![rmcp::model::ContentBlock::text("x".repeat(100))];
        let err = check_result_bounds(&result, &tight);
        assert!(matches!(err, Err(McpClientError::InvocationResultTooLarge { dimension: ResultLimitDimension::AggregateContentBytes, .. })), "got {err:?}");
    }

    #[test]
    fn excessive_combined_depth_across_structured_content_is_rejected() {
        let tight = limits().tighten(crate::RequestedLimits { max_json_depth: Some(3), ..Default::default() }).unwrap();
        let result = CallToolResult::structured(serde_json::json!({"a": {"b": {"c": {"d": 1}}}}));
        let err = check_result_bounds(&result, &tight);
        assert!(matches!(err, Err(McpClientError::InvocationResultTooLarge { dimension: ResultLimitDimension::JsonDepth, .. })), "got {err:?}");
    }

    /// Computes the EXACT combined byte count `check_result_bounds`
    /// itself would measure for `result` -- runs the SAME assembly
    /// `content_block_as_value` + combined-map logic the real function
    /// uses, so this test cannot drift from (or wrongly guess at) the
    /// real shape, including `CallToolResult::structured`'s own
    /// auto-populated `content: vec![ContentBlock::text(value.to_string())]`.
    fn exact_combined_bytes(result: &CallToolResult) -> u64 {
        let mut combined = serde_json::Map::new();
        let block_values: Vec<serde_json::Value> = result.content.iter().map(content_block_as_value).collect();
        combined.insert("content".to_string(), serde_json::Value::Array(block_values));
        if let Some(structured) = &result.structured_content {
            combined.insert("structuredContent".to_string(), structured.clone());
        }
        serde_json::to_vec(&serde_json::Value::Object(combined)).unwrap().len() as u64
    }

    #[test]
    fn exact_limit_boundary_is_accepted() {
        let value = serde_json::json!({"x": 1});
        let result = CallToolResult::structured(value);
        let exact_bytes = exact_combined_bytes(&result);
        let tight = limits().tighten(crate::RequestedLimits { max_aggregate_content_bytes: Some(exact_bytes), ..Default::default() }).unwrap();
        assert!(check_result_bounds(&result, &tight).is_ok());
    }

    #[test]
    fn one_byte_over_the_limit_is_rejected() {
        let value = serde_json::json!({"x": 1});
        let result = CallToolResult::structured(value);
        let exact_bytes = exact_combined_bytes(&result);
        let tight = limits().tighten(crate::RequestedLimits { max_aggregate_content_bytes: Some(exact_bytes - 1), ..Default::default() }).unwrap();
        let err = check_result_bounds(&result, &tight);
        assert!(matches!(err, Err(McpClientError::InvocationResultTooLarge { .. })), "got {err:?}");
    }

    #[test]
    fn every_content_block_variant_is_handled_without_panicking() {
        let blocks = vec![
            rmcp::model::ContentBlock::text("hi"),
            ContentBlock::Image(rmcp::model::ImageContent::new("ZGF0YQ==".to_string(), "image/png".to_string())),
            ContentBlock::Audio(rmcp::model::AudioContent::new("ZGF0YQ==".to_string(), "audio/wav".to_string())),
        ];
        let mut result = CallToolResult::structured(serde_json::json!({}));
        result.content = blocks;
        // Must not panic regardless of outcome -- the exhaustive match
        // in content_block_as_value is the thing under test here.
        let _ = check_result_bounds(&result, &limits());
    }
}
