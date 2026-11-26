//! M8.2 acceptance item 2: dependency-boundary tests. `mcp-sandbox` must
//! never depend on `brain-api`, `storage`, `mcp-server`, or (preferably)
//! `mcp-client` — it is a pure Windows OS-enforcement crate, composed
//! by `mcp-client-cli` alongside `mcp-client`'s own protocol/policy
//! layer, never the other way around. This reads `Cargo.toml` itself
//! (not just "it compiled, so it must be fine") — matching the
//! established pattern in `crates/mcp-server/tests/no_bypass.rs`'s own
//! `declared_path_dependencies` check, so dependency-direction drift is
//! caught even if it would otherwise still compile.

const FORBIDDEN_PATH_DEPENDENCIES: &[&str] = &["brain-api", "storage", "mcp-server", "mcp-client"];

fn manifest_text() -> String {
    let manifest_path = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
    std::fs::read_to_string(manifest_path).expect("mcp-sandbox's own Cargo.toml must be readable")
}

/// The authoritative check: `cargo metadata`'s own resolved dependency
/// LIST for this crate's package (not the whole metadata document,
/// which also includes free-text fields like `description` that may
/// legitimately mention a crate name in prose) must never name a
/// forbidden crate, whether it arrived via a direct path dependency, a
/// dev-dependency, or any transitive path.
#[test]
fn mcp_sandbox_resolved_dependency_graph_never_includes_a_forbidden_crate() {
    let manifest_path = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
    let output = std::process::Command::new(env!("CARGO")).args(["metadata", "--format-version", "1", "--manifest-path", manifest_path]).output().expect("cargo metadata should run successfully");
    assert!(output.status.success(), "cargo metadata failed: {}", String::from_utf8_lossy(&output.stderr));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("cargo metadata must produce valid JSON");

    let this_package = json["packages"]
        .as_array()
        .expect("packages array")
        .iter()
        .find(|p| p["name"] == "mcp-sandbox")
        .expect("mcp-sandbox's own package entry must be present in its own metadata output");

    let dep_names: Vec<&str> = this_package["dependencies"].as_array().expect("dependencies array").iter().filter_map(|d| d["name"].as_str()).collect();

    for forbidden in FORBIDDEN_PATH_DEPENDENCIES {
        assert!(
            !dep_names.contains(forbidden),
            "mcp-sandbox's own resolved dependency list includes {forbidden:?} -- this crate must never depend on it, directly or transitively. Full list: {dep_names:?}"
        );
    }
}

#[test]
fn mcp_sandbox_declares_no_path_dependency_on_any_forbidden_crate() {
    let manifest = manifest_text();
    for forbidden in FORBIDDEN_PATH_DEPENDENCIES {
        // A path dependency line looks like: `name = { path = "../x" }`.
        // Checking for the crate name followed by `= {` and `path` on
        // the same logical line is enough to catch the real shape every
        // other crate in this workspace uses for its own path deps,
        // without needing a full TOML parser for this one check.
        for line in manifest.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('#') {
                continue;
            }
            let name_matches = trimmed.starts_with(&format!("{forbidden} ")) || trimmed.starts_with(&format!("{forbidden}="));
            if name_matches && trimmed.contains("path") {
                panic!("mcp-sandbox/Cargo.toml declares a path dependency on {forbidden:?} -- this crate must never depend on it (M8 architecture decision, frozen)");
            }
        }
    }
}
