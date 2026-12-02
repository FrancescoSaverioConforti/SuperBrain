//! M8.5: compiler-enforced proof that `McpConnection::service()` -- the
//! raw `rmcp` session handle, and the one way to dispatch `tools/call`
//! without going through any of this crate's M8.5 checks -- cannot be
//! reached from outside `mcp-client`.
//!
//! This is NOT a documentation claim. `trybuild` compiles
//! `fixtures/service_bypass_attempt.rs` as a genuinely SEPARATE,
//! external crate (never `#[path]`-included into this one) and asserts
//! it fails to compile. A regression that accidentally widens
//! `service()` back to `pub` would make this fixture start compiling
//! successfully, and this test would then fail loudly.

#[test]
fn service_is_not_reachable_from_outside_this_crate() {
    let t = trybuild::TestCases::new();
    t.compile_fail("tests/fixtures/service_bypass_attempt.rs");
}
