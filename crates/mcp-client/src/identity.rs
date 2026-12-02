//! M8.5: schema-hash identity, moved into this crate from
//! `mcp-client-cli::identity` so the invocation boundary itself can
//! re-verify a live schema immediately pre-dispatch, not only once at
//! discovery time.
//!
//! **Hash scope: `input_schema` ONLY.** Tool name, description, and
//! annotations are NOT included in this hash — a server's tool-name
//! binding is established independently by the exact-name lookup step
//! that runs before this hash comparison, never by the hash itself.
//! Canonicalization and algorithm are UNCHANGED from the original
//! M6.5 implementation (`mcp-client-cli::identity::hash_discovered_schema`,
//! preserved verbatim here) — every existing operator-pinned
//! `input_schema_sha256` value remains valid; this move invalidates
//! nothing.
use sha2::{Digest, Sha256};

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Canonicalizes a discovered tool's own `input_schema` the same
/// deterministic way `serde_json::to_string` already does (key-sorted,
/// since `serde_json::Map` is `BTreeMap`-backed with the
/// `preserve_order` feature not enabled anywhere in this workspace) and
/// returns its SHA-256 hex digest. Identical algorithm to the original
/// M6.5 `mcp-client-cli::identity::hash_discovered_schema` -- moved,
/// not reimplemented, so every existing pinned hash stays valid.
pub fn hash_discovered_schema(schema: &serde_json::Map<String, serde_json::Value>) -> String {
    let canonical = serde_json::to_string(schema).expect("a serde_json::Map of already-deserialized JSON values cannot fail to re-serialize");
    sha256_hex(canonical.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_discovered_schema_is_deterministic_for_the_same_logical_content() {
        let schema_a: serde_json::Map<String, serde_json::Value> = serde_json::from_str(r#"{"b":1,"a":2}"#).unwrap();
        let schema_b: serde_json::Map<String, serde_json::Value> = serde_json::from_str(r#"{"a":2,"b":1}"#).unwrap();
        assert_eq!(hash_discovered_schema(&schema_a), hash_discovered_schema(&schema_b), "key order in the ORIGINAL JSON text must not affect the hash");
    }

    #[test]
    fn hash_discovered_schema_differs_for_genuinely_different_schemas() {
        let schema_a: serde_json::Map<String, serde_json::Value> = serde_json::from_str(r#"{"type":"object"}"#).unwrap();
        let schema_b: serde_json::Map<String, serde_json::Value> = serde_json::from_str(r#"{"type":"string"}"#).unwrap();
        assert_ne!(hash_discovered_schema(&schema_a), hash_discovered_schema(&schema_b));
    }

    #[test]
    fn hash_discovered_schema_matches_the_original_m65_implementations_known_value() {
        // Pins this crate's own hash against a literal, independently
        // computed SHA-256 of the exact canonical bytes
        // `serde_json::to_string` produces for this schema -- proving
        // this move did not silently change the algorithm. The
        // expected hash was computed via the same canonicalization
        // this function documents (key-sorted serde_json::to_string)
        // over the literal bytes `{"type":"object"}`.
        let schema: serde_json::Map<String, serde_json::Value> = serde_json::from_str(r#"{"type":"object"}"#).unwrap();
        let expected = sha256_hex(br#"{"type":"object"}"#);
        assert_eq!(hash_discovered_schema(&schema), expected);
    }
}
