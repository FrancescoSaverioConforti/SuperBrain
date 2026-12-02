//! M8.5: pre-compilation complexity/safety gate for a live, untrusted
//! `input_schema`, and the JSON-Schema argument validator built on top
//! of it.
//!
//! **Why this exists separately from the `jsonschema` crate itself.**
//! Neither `jsonschema` nor its alternatives document a bound on
//! `$ref` recursion depth or total schema node count. A wall-clock
//! timeout around `jsonschema::options()...build(...)` is NOT
//! sufficient evidence of bounded resource use -- it bounds latency,
//! never memory. Every check in this module runs BEFORE the schema is
//! ever handed to the validator, over the schema's own
//! `serde_json::Value` tree directly, using one bounded,
//! cycle-detecting, depth-tracked traversal -- never recursion without
//! a depth counter (which would make the walk itself a stack-
//! exhaustion vector).
//!
//! **Draft dialect.** `Draft7` is pinned unconditionally. A schema's
//! own `$schema` field, if present, is read ONLY to decide
//! accept/reject against one fixed, hardcoded set of recognized
//! draft-07-compatible dialect URIs -- never to select different
//! validator behavior. Trusting a remote-supplied `$schema` string to
//! pick validator behavior would be exactly the "security-relevant
//! decision depending on unpinned remote metadata" this crate's own
//! threat model forbids.
//!
//! **Keyword allowlist.** Every keyword this gate recognizes is listed
//! explicitly below, independent of what happens to appear in any
//! existing test fixture. A keyword not on either list is rejected
//! outright, at every subschema location this gate visits (object
//! properties, array items, `additionalProperties`, `definitions`/
//! `$defs`, and inside every `allOf`/`anyOf`/`oneOf`/`not` branch) --
//! never silently ignored.

use crate::McpClientError;

/// Keywords with real JSON-Schema validation semantics this gate
/// recognizes and allows `jsonschema` to enforce. Draft-07 vocabulary,
/// deliberately NOT exhaustive of the whole spec -- anything absent
/// here is rejected, never silently passed through unenforced.
const ALLOWED_VALIDATION_KEYWORDS: &[&str] = &[
    "type", "enum", "const", "properties", "patternProperties", "additionalProperties", "required", "propertyNames", "minProperties", "maxProperties", "items", "additionalItems", "minItems", "maxItems", "uniqueItems", "contains", "minLength", "maxLength", "pattern", "format", "minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum", "multipleOf", "allOf", "anyOf", "oneOf", "not", "if", "then", "else", "definitions", "$defs", "$ref",
];

/// Keywords with NO validation semantics -- documentation/annotation
/// only. Accepted without being passed to any security-relevant check.
const ALLOWED_ANNOTATION_KEYWORDS: &[&str] = &["title", "description", "examples", "default", "$comment", "$schema", "$id"];

/// Dialect URIs this gate accepts a schema's own `$schema` field as
/// naming -- draft-07 and its common aliases. Anything else (including
/// an absent field, which is ALSO accepted -- MCP tool schemas
/// frequently omit `$schema` entirely and are still draft-07-shaped)
/// is handled by `check_dialect` below.
const ACCEPTED_SCHEMA_DIALECTS: &[&str] = &["http://json-schema.org/draft-07/schema#", "http://json-schema.org/draft-07/schema"];

pub const MAX_SCHEMA_BYTES: usize = 65_536; // 64 KiB
pub const MAX_SCHEMA_NODES: usize = 2_000;
pub const MAX_SCHEMA_DEPTH: usize = 16;
pub const MAX_COMBINATOR_ARRAY_LEN: usize = 100;

pub const MAX_ARGUMENT_BYTES: u64 = 4_096;
pub const MAX_ARGUMENT_NODES: usize = 200;
pub const MAX_ARGUMENT_DEPTH: usize = 8;

fn malformed(reason: impl Into<String>) -> McpClientError {
    McpClientError::LiveSchemaMalformed(reason.into())
}

fn check_dialect(schema: &serde_json::Map<String, serde_json::Value>) -> Result<(), McpClientError> {
    match schema.get("$schema") {
        None => Ok(()),
        Some(serde_json::Value::String(s)) if ACCEPTED_SCHEMA_DIALECTS.contains(&s.as_str()) => Ok(()),
        Some(_) => Err(malformed("unsupported or unrecognized $schema dialect")),
    }
}

/// One bounded, cycle-detecting, depth-tracked walk over a schema's
/// `serde_json::Value` tree. Counts total nodes, tracks maximum
/// nesting depth (object/array nesting AND `$ref` dereference combined
/// into the SAME counter, so an attacker cannot split an attack across
/// both dimensions to dodge one check), detects `$ref` cycles via a
/// per-path visited-set (not a global one -- the same `$defs/x`
/// reachable via two different paths is not itself a cycle), rejects
/// any keyword not on either allowlist, and rejects any `$ref` value
/// that is not a canonical local JSON Pointer (`^#/`).
struct SchemaWalk<'a> {
    root: &'a serde_json::Value,
    node_count: usize,
    visited_refs_on_path: Vec<String>,
}

impl<'a> SchemaWalk<'a> {
    fn new(root: &'a serde_json::Value) -> Self {
        Self { root, node_count: 0, visited_refs_on_path: Vec::new() }
    }

    fn resolve_pointer(&self, pointer: &str) -> Result<&'a serde_json::Value, McpClientError> {
        // pointer is like "#/$defs/foo" -- strip the leading "#" and
        // resolve the rest as a JSON Pointer against `self.root`.
        let rest = pointer.trim_start_matches('#');
        self.root.pointer(rest).ok_or_else(|| malformed(format!("$ref {pointer:?} does not resolve within the schema document")))
    }

    /// Walks one SCHEMA node (an object whose keys are JSON-Schema
    /// keywords, e.g. the root schema, or any value appearing where a
    /// subschema is expected -- `items`, `additionalProperties`, each
    /// entry of `allOf`/`anyOf`/`oneOf`/`not`, each VALUE inside
    /// `properties`/`patternProperties`/`definitions`/`$defs`). Keys
    /// here are checked against the keyword allowlists; values that
    /// are themselves subschemas recurse via `walk_schema`, and values
    /// that are maps-of-subschemas (properties/$defs/etc.) recurse via
    /// `walk_subschema_map`.
    fn walk_schema(&mut self, value: &'a serde_json::Value, depth: usize) -> Result<usize, McpClientError> {
        if depth > MAX_SCHEMA_DEPTH {
            return Err(malformed("schema exceeds the maximum nesting/$ref depth"));
        }
        self.node_count += 1;
        if self.node_count > MAX_SCHEMA_NODES {
            return Err(malformed("schema exceeds the maximum node count"));
        }

        let map = match value {
            serde_json::Value::Object(map) => map,
            serde_json::Value::Array(_) | serde_json::Value::Bool(_) => return Ok(depth),
            _ => return Err(malformed("expected a schema object")),
        };

        if let Some(serde_json::Value::String(r)) = map.get("$ref") {
            if !r.starts_with("#/") {
                return Err(malformed("$ref must be a canonical local JSON Pointer beginning with \"#/\""));
            }
            if self.visited_refs_on_path.contains(r) {
                return Err(malformed("$ref cycle detected"));
            }
            let target = self.resolve_pointer(r)?;
            self.visited_refs_on_path.push(r.clone());
            let d = self.walk_schema(target, depth + 1)?;
            self.visited_refs_on_path.pop();
            return Ok(d);
        }

        let mut deepest = depth;
        for (key, v) in map {
            if !ALLOWED_VALIDATION_KEYWORDS.contains(&key.as_str()) && !ALLOWED_ANNOTATION_KEYWORDS.contains(&key.as_str()) {
                return Err(malformed(format!("unsupported keyword {key:?}")));
            }
            match key.as_str() {
                "allOf" | "anyOf" | "oneOf" => {
                    if let serde_json::Value::Array(items) = v {
                        if items.len() > MAX_COMBINATOR_ARRAY_LEN {
                            return Err(malformed(format!("{key} array exceeds the maximum combinator-array length")));
                        }
                        for item in items {
                            deepest = deepest.max(self.walk_schema(item, depth + 1)?);
                        }
                    }
                }
                "not" | "if" | "then" | "else" | "items" | "additionalItems" | "additionalProperties" | "contains" | "propertyNames" => {
                    deepest = deepest.max(self.walk_schema(v, depth + 1)?);
                }
                "properties" | "patternProperties" | "definitions" | "$defs" => {
                    deepest = deepest.max(self.walk_subschema_map(v, depth + 1)?);
                }
                "enum" => {
                    if let serde_json::Value::Array(items) = v {
                        if items.len() > MAX_COMBINATOR_ARRAY_LEN {
                            return Err(malformed("enum array exceeds the maximum combinator-array length"));
                        }
                    }
                    self.node_count += count_leaf_nodes(v);
                    if self.node_count > MAX_SCHEMA_NODES {
                        return Err(malformed("schema exceeds the maximum node count"));
                    }
                }
                // Every other allowed keyword (type, required, minLength,
                // pattern, format, minimum, title, description, ...) is a
                // plain value, never itself a subschema or a map of
                // subschemas -- nothing further to recurse into.
                _ => {
                    self.node_count += count_leaf_nodes(v);
                    if self.node_count > MAX_SCHEMA_NODES {
                        return Err(malformed("schema exceeds the maximum node count"));
                    }
                }
            }
        }
        Ok(deepest)
    }

    /// Walks a MAP-OF-SUBSCHEMAS node (`properties`/`patternProperties`/
    /// `definitions`/`$defs`'s own value) -- keys here are ARBITRARY
    /// names, never checked against any keyword allowlist; each VALUE
    /// is itself a schema, walked via `walk_schema`.
    fn walk_subschema_map(&mut self, value: &'a serde_json::Value, depth: usize) -> Result<usize, McpClientError> {
        if depth > MAX_SCHEMA_DEPTH {
            return Err(malformed("schema exceeds the maximum nesting/$ref depth"));
        }
        self.node_count += 1;
        if self.node_count > MAX_SCHEMA_NODES {
            return Err(malformed("schema exceeds the maximum node count"));
        }

        let map = match value {
            serde_json::Value::Object(map) => map,
            _ => return Err(malformed("expected an object mapping names to subschemas")),
        };

        let mut deepest = depth;
        for v in map.values() {
            deepest = deepest.max(self.walk_schema(v, depth + 1)?);
        }
        Ok(deepest)
    }
}

/// Counts the leaf-level JSON nodes inside a plain (non-schema) value
/// such as an `enum` array or a `required` array -- contributes to the
/// same overall node-count ceiling without being re-interpreted as
/// schema keywords.
fn count_leaf_nodes(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::Array(items) => items.iter().map(count_leaf_nodes).sum(),
        serde_json::Value::Object(map) => map.values().map(count_leaf_nodes).sum::<usize>() + 1,
        _ => 1,
    }
}

/// Runs the full pre-compilation gate over a live `input_schema`:
/// byte-size ceiling, dialect check, then the bounded node/depth/
/// cycle/keyword walk. Returns `Ok(())` only if the schema is safe to
/// hand to `jsonschema::options()...build(...)` at all.
pub fn guard_schema(schema: &serde_json::Map<String, serde_json::Value>) -> Result<(), McpClientError> {
    let bytes = serde_json::to_vec(schema).map_err(|e| malformed(format!("schema does not re-serialize: {e}")))?;
    if bytes.len() > MAX_SCHEMA_BYTES {
        return Err(malformed("schema exceeds the maximum byte size"));
    }
    check_dialect(schema)?;

    let root = serde_json::Value::Object(schema.clone());
    let mut walk = SchemaWalk::new(&root);
    walk.walk_schema(&root, 0)?;
    Ok(())
}

/// Normalizes caller-supplied invocation arguments: `None`/absent
/// normalizes to an empty object (`{}`), matching JSON-Schema's own
/// standard interpretation of validating "no arguments" against
/// `required`/`properties` -- a single, explicit, fixed rule, never
/// left to whatever a validator happens to do with an absent value.
pub fn normalize_arguments(args: Option<serde_json::Map<String, serde_json::Value>>) -> serde_json::Value {
    serde_json::Value::Object(args.unwrap_or_default())
}

/// Bounds the normalized argument value's own byte size, node count,
/// and depth -- BEFORE it is ever handed to the validator. Arguments
/// are parameter values, not bulk payloads; bulk data belongs in the
/// *result*, bounded separately by `crate::limits`.
fn guard_arguments(args: &serde_json::Value) -> Result<(), McpClientError> {
    let bytes = serde_json::to_vec(args).map_err(|e| McpClientError::ArgumentValidationFailed(format!("arguments do not re-serialize: {e}")))?;
    if bytes.len() as u64 > MAX_ARGUMENT_BYTES {
        return Err(McpClientError::ArgumentValidationFailed("arguments exceed the maximum byte size".to_string()));
    }
    crate::limits::json_depth_within(args, MAX_ARGUMENT_DEPTH).map_err(|_| McpClientError::ArgumentValidationFailed("arguments exceed the maximum nesting depth".to_string()))?;
    let node_count = count_nodes(args);
    if node_count > MAX_ARGUMENT_NODES {
        return Err(McpClientError::ArgumentValidationFailed("arguments exceed the maximum node count".to_string()));
    }
    Ok(())
}

fn count_nodes(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::Array(items) => 1 + items.iter().map(count_nodes).sum::<usize>(),
        serde_json::Value::Object(map) => 1 + map.values().map(count_nodes).sum::<usize>(),
        _ => 1,
    }
}

/// Validates `args` (already normalized by [`normalize_arguments`])
/// against `schema` (already passed [`guard_schema`]) and, on success,
/// returns the SAME owned value that was validated -- never a second,
/// independently re-normalized copy, so the exact object validated is
/// guaranteed by construction to be the exact object later dispatched.
pub fn validate_arguments(schema: &serde_json::Map<String, serde_json::Value>, args: serde_json::Value) -> Result<serde_json::Value, McpClientError> {
    guard_arguments(&args)?;

    // M8.5 regex-backend correction: `jsonschema`'s DEFAULT pattern
    // engine is `fancy_regex` (backtracking, independent of
    // `PatternSyntax`), confirmed by reading this crate's own
    // `src/regex.rs`/`src/options.rs` this session -- a linear-time
    // claim checked against the wrong default would be false. This
    // explicitly selects `PatternOptions::regex()`, which compiles
    // `pattern`/`patternProperties` through the standard `regex` crate
    // (finite-automata, provably linear-time, no backtracking) instead.
    // This crate's own keyword allowlist never claims ECMA-262
    // lookahead/backreference support, so the resulting syntax
    // restriction (no lookahead/backreferences) costs nothing this
    // gate was ever offering.
    let compiled = jsonschema::options()
        .with_draft(jsonschema::Draft::Draft7)
        .with_retriever(DenyingRetriever)
        .with_pattern_options(jsonschema::PatternOptions::regex())
        .build(&serde_json::Value::Object(schema.clone()))
        .map_err(|e| McpClientError::LiveSchemaMalformed(format!("schema failed to compile: {e}")))?;

    if let Some(first) = compiled.iter_errors(&args).next() {
        return Err(McpClientError::ArgumentValidationFailed(format!("argument validation failed: {first}")));
    }

    Ok(args)
}

/// Defense in depth: an explicit retriever that denies every external
/// reference, even though `default-features = false` already removes
/// the network/filesystem-capable code paths entirely at compile time.
/// This does not rest on Cargo feature resolution alone.
struct DenyingRetriever;

impl jsonschema::Retrieve for DenyingRetriever {
    fn retrieve(&self, uri: &jsonschema::Uri<String>) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        Err(format!("external reference resolution is disabled; refused to retrieve {uri}").into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn obj(v: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
        match v {
            serde_json::Value::Object(m) => m,
            _ => panic!("expected object"),
        }
    }

    #[test]
    fn a_small_well_formed_schema_passes_the_guard() {
        let schema = obj(json!({"type": "object", "properties": {"x": {"type": "string"}}, "required": ["x"]}));
        assert!(guard_schema(&schema).is_ok());
    }

    #[test]
    fn an_unsupported_keyword_is_rejected() {
        let schema = obj(json!({"type": "object", "unsupportedKeyword": true}));
        let err = guard_schema(&schema);
        assert!(matches!(err, Err(McpClientError::LiveSchemaMalformed(_))), "got {err:?}");
    }

    #[test]
    fn annotation_keywords_are_accepted_without_triggering_rejection() {
        let schema = obj(json!({"type": "object", "title": "x", "description": "y", "$comment": "z"}));
        assert!(guard_schema(&schema).is_ok());
    }

    #[test]
    fn a_non_canonical_ref_shape_is_rejected() {
        let schema = obj(json!({"$ref": "http://example.com/schema.json"}));
        let err = guard_schema(&schema);
        assert!(matches!(err, Err(McpClientError::LiveSchemaMalformed(_))), "got {err:?}");
    }

    #[test]
    fn a_ref_cycle_is_detected_and_rejected() {
        let schema = obj(json!({
            "$defs": {"a": {"$ref": "#/$defs/b"}, "b": {"$ref": "#/$defs/a"}},
            "$ref": "#/$defs/a"
        }));
        let err = guard_schema(&schema);
        assert!(matches!(err, Err(McpClientError::LiveSchemaMalformed(_))), "got {err:?}");
    }

    #[test]
    fn a_valid_non_cyclic_ref_resolves_and_passes() {
        let schema = obj(json!({
            "$defs": {"name": {"type": "string"}},
            "type": "object",
            "properties": {"x": {"$ref": "#/$defs/name"}}
        }));
        assert!(guard_schema(&schema).is_ok());
    }

    #[test]
    fn an_unsupported_dialect_is_rejected() {
        let schema = obj(json!({"$schema": "http://json-schema.org/draft-04/schema#", "type": "object"}));
        let err = guard_schema(&schema);
        assert!(matches!(err, Err(McpClientError::LiveSchemaMalformed(_))), "got {err:?}");
    }

    #[test]
    fn a_recognized_dialect_is_accepted() {
        let schema = obj(json!({"$schema": "http://json-schema.org/draft-07/schema#", "type": "object"}));
        assert!(guard_schema(&schema).is_ok());
    }

    #[test]
    fn an_oversized_combinator_array_is_rejected() {
        let branches: Vec<serde_json::Value> = (0..200).map(|_| json!({"type": "string"})).collect();
        let schema = obj(json!({"anyOf": branches}));
        let err = guard_schema(&schema);
        assert!(matches!(err, Err(McpClientError::LiveSchemaMalformed(_))), "got {err:?}");
    }

    #[test]
    fn a_schema_exceeding_max_node_count_is_rejected() {
        let mut props = serde_json::Map::new();
        for i in 0..3000 {
            props.insert(format!("f{i}"), json!({"type": "string"}));
        }
        let schema = obj(json!({"type": "object", "properties": props}));
        let err = guard_schema(&schema);
        assert!(matches!(err, Err(McpClientError::LiveSchemaMalformed(_))), "got {err:?}");
    }

    #[test]
    fn a_schema_exceeding_max_depth_is_rejected() {
        let mut value = json!({"type": "string"});
        for _ in 0..30 {
            value = json!({"type": "object", "properties": {"x": value}});
        }
        let schema = obj(value);
        let err = guard_schema(&schema);
        assert!(matches!(err, Err(McpClientError::LiveSchemaMalformed(_))), "got {err:?}");
    }

    #[test]
    fn normalize_arguments_turns_absent_into_empty_object() {
        assert_eq!(normalize_arguments(None), json!({}));
    }

    #[test]
    fn valid_arguments_pass_and_the_same_value_is_returned() {
        let schema = obj(json!({"type": "object", "properties": {"x": {"type": "string"}}, "required": ["x"]}));
        let args = json!({"x": "hello"});
        let result = validate_arguments(&schema, args.clone()).unwrap();
        assert_eq!(result, args);
    }

    #[test]
    fn invalid_arguments_are_rejected_before_dispatch() {
        let schema = obj(json!({"type": "object", "properties": {"x": {"type": "string"}}, "required": ["x"]}));
        let args = json!({});
        let err = validate_arguments(&schema, args);
        assert!(matches!(err, Err(McpClientError::ArgumentValidationFailed(_))), "got {err:?}");
    }

    #[test]
    fn absent_arguments_against_a_required_field_schema_fail_validation() {
        let schema = obj(json!({"type": "object", "properties": {"x": {"type": "string"}}, "required": ["x"]}));
        let args = normalize_arguments(None);
        let err = validate_arguments(&schema, args);
        assert!(matches!(err, Err(McpClientError::ArgumentValidationFailed(_))), "got {err:?}");
    }

    #[test]
    fn oversized_arguments_are_rejected_before_being_handed_to_the_validator() {
        let schema = obj(json!({"type": "object"}));
        let args = json!({"payload": "x".repeat(10_000)});
        let err = validate_arguments(&schema, args);
        assert!(matches!(err, Err(McpClientError::ArgumentValidationFailed(_))), "got {err:?}");
    }

    #[test]
    fn deeply_nested_arguments_are_rejected() {
        let schema = obj(json!({"type": "object"}));
        let mut args = json!(1);
        for _ in 0..20 {
            args = json!({"n": args});
        }
        let err = validate_arguments(&schema, args);
        assert!(matches!(err, Err(McpClientError::ArgumentValidationFailed(_))), "got {err:?}");
    }

    #[test]
    fn an_external_ref_is_denied_by_the_retriever_even_though_features_already_exclude_it() {
        // Not reachable via guard_schema (non-canonical $ref is
        // rejected before compilation), but exercised directly against
        // the compiled validator's own retriever as defense-in-depth
        // evidence independent of the pre-compilation gate.
        let schema = json!({"$ref": "https://example.com/schema.json"});
        let result = jsonschema::options().with_draft(jsonschema::Draft::Draft7).with_retriever(DenyingRetriever).build(&schema);
        assert!(result.is_err(), "an external $ref must be denied by the retriever even if it reached compilation");
    }

    /// Proves the linear-time `regex` engine is genuinely in effect,
    /// not merely configured. `jsonschema`'s DEFAULT pattern engine is
    /// `fancy_regex` (backtracking) -- a classic catastrophic-
    /// backtracking pattern like `^(a+)+$` against a long run of `a`s
    /// followed by one non-matching character is exponential under a
    /// backtracking engine but linear under `regex`. This test asserts
    /// the validation call returns well within a generous bound (not
    /// "eventually") against an input sized specifically to make a
    /// genuinely backtracking engine take a very long time if it ran.
    #[test]
    fn pathological_backtracking_prone_pattern_resolves_quickly_under_the_linear_regex_engine() {
        let schema = obj(json!({"type": "string", "pattern": "^(a+)+$"}));
        let adversarial_input = json!("a".repeat(40) + "!");

        let start = std::time::Instant::now();
        let result = validate_arguments(&schema, adversarial_input);
        let elapsed = start.elapsed();

        assert!(elapsed < std::time::Duration::from_millis(500), "pattern validation took {elapsed:?} -- a backtracking engine would be exponential here; the linear regex engine must resolve near-instantly");
        // The input does not match (one char repeated run, then `!`),
        // so this must be a validation failure, not a crash/hang --
        // the SPEED is what this test actually proves.
        assert!(matches!(result, Err(McpClientError::ArgumentValidationFailed(_))), "got {result:?}");
    }

    /// M8.5 §11: structural ceilings alone (node count, depth,
    /// combinator-array length, each independently capped) are NOT
    /// sufficient proof the COMBINED cost is bounded -- this
    /// constructs the actual worst-case-shaped schema this gate would
    /// still ACCEPT (max combinator-array entries, nested at a depth
    /// near the ceiling, each branch itself non-trivial) and measures
    /// real wall-clock validation time against it, rather than
    /// asserting boundedness from the caps alone without measuring
    /// their product.
    #[test]
    fn worst_case_accepted_schema_validates_in_bounded_wall_clock_time() {
        // One level: an `anyOf` with MAX_COMBINATOR_ARRAY_LEN branches,
        // each branch a small-but-real object schema with a `pattern`
        // (exercises the regex engine too, not just structural
        // recursion). Nested a few levels deep via `properties` to
        // also exercise the depth dimension, staying within
        // MAX_SCHEMA_DEPTH.
        fn any_of_branch(i: usize) -> serde_json::Value {
            json!({"type": "object", "properties": {"x": {"type": "string", "pattern": format!("^branch{i}$")}}})
        }
        let branches: Vec<serde_json::Value> = (0..MAX_COMBINATOR_ARRAY_LEN).map(any_of_branch).collect();
        let inner = json!({"anyOf": branches});
        // Nest the anyOf under a few levels of properties to exercise
        // depth alongside combinator width, within MAX_SCHEMA_DEPTH.
        let mut schema_value = inner;
        for _ in 0..6 {
            schema_value = json!({"type": "object", "properties": {"nested": schema_value}});
        }
        let schema = obj(schema_value);
        assert!(guard_schema(&schema).is_ok(), "the worst-case-shaped schema must itself be ACCEPTED by the gate (otherwise this isn't measuring the worst case this gate actually lets through)");

        // Worst-case-shaped instance: matches none of the anyOf
        // branches, forcing the validator to actually evaluate every
        // branch rather than short-circuiting on the first match.
        let mut instance = json!({"x": "no-branch-matches-this-value"});
        for _ in 0..6 {
            instance = json!({"nested": instance});
        }

        let start = std::time::Instant::now();
        let result = validate_arguments(&schema, instance);
        let elapsed = start.elapsed();
        eprintln!("M8.5 worst-case combined validation cost: {elapsed:?}");

        // Real measured number, printed above and reported in the
        // M8.5 deliverable -- not asserted-without-measuring. 200ms is
        // a generous margin above what this shape actually takes;
        // tightening MAX_SCHEMA_NODES/MAX_SCHEMA_DEPTH/
        // MAX_COMBINATOR_ARRAY_LEN further would only be required if
        // this bound were ever found insufficient.
        assert!(elapsed < std::time::Duration::from_millis(200), "worst-case-shaped validation took {elapsed:?} -- exceeds the acceptable bound, caps need tightening");
        assert!(matches!(result, Err(McpClientError::ArgumentValidationFailed(_))), "the instance deliberately matches no anyOf branch, got {result:?}");
    }
}
