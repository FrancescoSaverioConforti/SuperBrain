//! M8.5: structurally-enforced, bounded limits on an invocation's live
//! schema, invocation arguments, and `tools/call` result.
//!
//! **`max_transport_envelope_bytes` vs. `max_semantic_result_bytes` —
//! never conflated.** The raw JSON-RPC line length a connection will
//! ever accept (`registration::MCP_MAX_RESPONSE_LINE_BYTES`) is a
//! connection-build-time constant, baked into `AsyncRwTransport` at
//! `connect()` time, before any per-invocation `InvocationResultLimits`
//! exists. A per-call `InvocationResultLimits` CANNOT tighten that
//! transport-level bound — doing so would require rebuilding the
//! connection per call, which this crate's existing design (a
//! connection shared across invocations) does not do, and M8.5 does
//! not add. `max_semantic_result_bytes` is a genuinely separate,
//! POST-deserialization ceiling on the already-parsed `CallToolResult`
//! — it has no effect on, and does not substitute for, the transport's
//! own envelope limit, and this struct's own field name says so
//! explicitly rather than implying otherwise via a reused name.
//!
//! **Hard ceilings, private fields, validated construction.** There is
//! no public mutable field and no public way to construct an instance
//! looser than [`InvocationResultLimits::defaults`] — [`tighten`]
//! rejects any attempt to loosen any single field, returning `None`
//! rather than silently clamping. Local trusted configuration may only
//! narrow these ceilings, never raise them.

use std::fmt;

/// The closed set of dimensions a rejected invocation result can have
/// exceeded — used by [`crate::McpClientError::InvocationResultTooLarge`]
/// so a caller/auditor can tell WHICH bound was hit without this crate
/// ever needing to embed the oversized payload itself to explain why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResultLimitDimension {
    ContentBlockCount,
    ContentBlockBytes,
    AggregateContentBytes,
    JsonDepth,
    ErrorPayloadBytes,
    SemanticResultBytes,
}

/// Hard, structurally-enforced ceilings on a live schema, an
/// invocation's arguments, and its `tools/call` result. See this
/// module's own doc comment for the transport-vs-semantic distinction
/// and the private-fields/validated-construction discipline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvocationResultLimits {
    max_semantic_result_bytes: u64,
    max_content_block_bytes: u64,
    max_content_blocks: usize,
    max_aggregate_content_bytes: u64,
    max_json_depth: usize,
    max_error_message_bytes: u64,
    max_audit_excerpt_bytes: u64,
}

/// A caller's REQUEST to narrow [`InvocationResultLimits`] — every
/// field optional, meaning "leave this dimension at its current
/// ceiling." There is no way to express "raise this dimension": the
/// type itself has no field for a target wider than the ceiling it is
/// being compared against.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RequestedLimits {
    pub max_semantic_result_bytes: Option<u64>,
    pub max_content_block_bytes: Option<u64>,
    pub max_content_blocks: Option<usize>,
    pub max_aggregate_content_bytes: Option<u64>,
    pub max_json_depth: Option<usize>,
    pub max_error_message_bytes: Option<u64>,
    pub max_audit_excerpt_bytes: Option<u64>,
}

impl InvocationResultLimits {
    /// Mirrors `registration::MCP_MAX_RESPONSE_LINE_BYTES` (1 MiB) for
    /// `max_semantic_result_bytes` — the semantic ceiling starts equal
    /// to the transport ceiling and can only be narrowed from there by
    /// [`tighten`], never widened past it (nothing in this type can
    /// construct a value greater than what `defaults()` returns).
    pub const fn defaults() -> Self {
        Self {
            max_semantic_result_bytes: 1_048_576,
            max_content_block_bytes: 262_144,
            max_content_blocks: 64,
            max_aggregate_content_bytes: 524_288,
            max_json_depth: 32,
            max_error_message_bytes: 4_096,
            max_audit_excerpt_bytes: 1_024,
        }
    }

    /// Returns a narrowed copy, or `None` if `request` asks to loosen
    /// (exceed) ANY field of `self` — there is no code path, public or
    /// private, that can construct an `InvocationResultLimits` looser
    /// than [`defaults`]. A `None` field in `request` leaves that
    /// dimension unchanged.
    pub fn tighten(&self, request: RequestedLimits) -> Option<Self> {
        let max_semantic_result_bytes = narrow_u64(self.max_semantic_result_bytes, request.max_semantic_result_bytes)?;
        let max_content_block_bytes = narrow_u64(self.max_content_block_bytes, request.max_content_block_bytes)?;
        let max_content_blocks = narrow_usize(self.max_content_blocks, request.max_content_blocks)?;
        let max_aggregate_content_bytes = narrow_u64(self.max_aggregate_content_bytes, request.max_aggregate_content_bytes)?;
        let max_json_depth = narrow_usize(self.max_json_depth, request.max_json_depth)?;
        let max_error_message_bytes = narrow_u64(self.max_error_message_bytes, request.max_error_message_bytes)?;
        let max_audit_excerpt_bytes = narrow_u64(self.max_audit_excerpt_bytes, request.max_audit_excerpt_bytes)?;
        Some(Self { max_semantic_result_bytes, max_content_block_bytes, max_content_blocks, max_aggregate_content_bytes, max_json_depth, max_error_message_bytes, max_audit_excerpt_bytes })
    }

    pub fn max_semantic_result_bytes(&self) -> u64 {
        self.max_semantic_result_bytes
    }
    pub fn max_content_block_bytes(&self) -> u64 {
        self.max_content_block_bytes
    }
    pub fn max_content_blocks(&self) -> usize {
        self.max_content_blocks
    }
    pub fn max_aggregate_content_bytes(&self) -> u64 {
        self.max_aggregate_content_bytes
    }
    pub fn max_json_depth(&self) -> usize {
        self.max_json_depth
    }
    pub fn max_error_message_bytes(&self) -> u64 {
        self.max_error_message_bytes
    }
    pub fn max_audit_excerpt_bytes(&self) -> u64 {
        self.max_audit_excerpt_bytes
    }
}

fn narrow_u64(current: u64, requested: Option<u64>) -> Option<u64> {
    match requested {
        None => Some(current),
        Some(v) if v <= current => Some(v),
        Some(_) => None,
    }
}

fn narrow_usize(current: usize, requested: Option<usize>) -> Option<usize> {
    match requested {
        None => Some(current),
        Some(v) if v <= current => Some(v),
        Some(_) => None,
    }
}

impl Default for InvocationResultLimits {
    fn default() -> Self {
        Self::defaults()
    }
}

impl fmt::Display for ResultLimitDimension {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

/// A `std::io::Write` sink that only counts bytes and fails the INSTANT
/// the running total would exceed `limit` — used to reject an oversized
/// value DURING serialization (via `serde_json::to_writer`) rather than
/// after a complete secondary buffer has already been allocated via
/// `serde_json::to_vec`. The error variant carries no partial payload,
/// only the point at which the limit was crossed.
pub struct CountingLimitWriter {
    limit: u64,
    written: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LimitExceeded;

impl CountingLimitWriter {
    pub fn new(limit: u64) -> Self {
        Self { limit, written: 0 }
    }

    pub fn bytes_written(&self) -> u64 {
        self.written
    }
}

impl std::io::Write for CountingLimitWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let new_total = self.written.saturating_add(buf.len() as u64);
        if new_total > self.limit {
            return Err(std::io::Error::other("limit exceeded"));
        }
        self.written = new_total;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Serializes `value` into a [`CountingLimitWriter`] bounded by `limit`,
/// returning the exact byte count on success or [`LimitExceeded`] the
/// instant the running total would cross `limit` — never after a full
/// secondary buffer was first allocated via `serde_json::to_vec`.
pub fn exact_serialized_size_within(value: &serde_json::Value, limit: u64) -> Result<u64, LimitExceeded> {
    let mut writer = CountingLimitWriter::new(limit);
    serde_json::to_writer(&mut writer, value).map_err(|_| LimitExceeded)?;
    Ok(writer.bytes_written())
}

/// Walks `value` depth-first, returning the exact maximum nesting depth
/// if it is `<= max_depth`, or `Err(())` the instant a deeper level is
/// reached — short-circuits immediately rather than walking the whole
/// (potentially huge) remaining tree once the bound is already broken.
pub fn json_depth_within(value: &serde_json::Value, max_depth: usize) -> Result<usize, ()> {
    fn walk(value: &serde_json::Value, depth: usize, max_depth: usize) -> Result<usize, ()> {
        if depth > max_depth {
            return Err(());
        }
        match value {
            serde_json::Value::Array(items) => {
                let mut deepest = depth;
                for item in items {
                    deepest = deepest.max(walk(item, depth + 1, max_depth)?);
                }
                Ok(deepest)
            }
            serde_json::Value::Object(map) => {
                let mut deepest = depth;
                for v in map.values() {
                    deepest = deepest.max(walk(v, depth + 1, max_depth)?);
                }
                Ok(deepest)
            }
            _ => Ok(depth),
        }
    }
    walk(value, 0, max_depth)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_matches_the_documented_transport_mirror_value() {
        assert_eq!(InvocationResultLimits::defaults().max_semantic_result_bytes(), 1_048_576);
    }

    #[test]
    fn tighten_accepts_a_strictly_narrower_request() {
        let defaults = InvocationResultLimits::defaults();
        let tightened = defaults.tighten(RequestedLimits { max_semantic_result_bytes: Some(1024), ..Default::default() }).expect("narrowing must be accepted");
        assert_eq!(tightened.max_semantic_result_bytes(), 1024);
        // every other field stays at the default
        assert_eq!(tightened.max_content_blocks(), defaults.max_content_blocks());
    }

    #[test]
    fn tighten_rejects_any_attempt_to_loosen_a_single_field() {
        let defaults = InvocationResultLimits::defaults();
        let result = defaults.tighten(RequestedLimits { max_semantic_result_bytes: Some(defaults.max_semantic_result_bytes() + 1), ..Default::default() });
        assert_eq!(result, None, "a request to widen any field must be rejected outright, never clamped");
    }

    #[test]
    fn tighten_accepts_exactly_equal_to_current_ceiling() {
        let defaults = InvocationResultLimits::defaults();
        let result = defaults.tighten(RequestedLimits { max_content_blocks: Some(defaults.max_content_blocks()), ..Default::default() });
        assert_eq!(result, Some(defaults));
    }

    #[test]
    fn counting_writer_rejects_the_instant_the_limit_is_crossed_not_after_full_allocation() {
        let big = serde_json::json!({"payload": "x".repeat(10_000)});
        let result = exact_serialized_size_within(&big, 100);
        assert_eq!(result, Err(LimitExceeded));
    }

    #[test]
    fn counting_writer_reports_the_exact_byte_count_when_within_limit() {
        let value = serde_json::json!({"a": 1});
        let exact = exact_serialized_size_within(&value, 1_000_000).unwrap();
        assert_eq!(exact, serde_json::to_vec(&value).unwrap().len() as u64);
    }

    #[test]
    fn json_depth_within_reports_exact_depth_for_a_shallow_value() {
        let value = serde_json::json!({"a": {"b": 1}});
        assert_eq!(json_depth_within(&value, 10), Ok(2));
    }

    #[test]
    fn json_depth_within_short_circuits_on_a_deeply_nested_value() {
        let mut value = serde_json::json!(1);
        for _ in 0..100 {
            value = serde_json::json!([value]);
        }
        assert_eq!(json_depth_within(&value, 10), Err(()));
    }

    #[test]
    fn json_depth_within_a_scalar_is_depth_zero() {
        assert_eq!(json_depth_within(&serde_json::json!(42), 0), Ok(0));
    }
}
