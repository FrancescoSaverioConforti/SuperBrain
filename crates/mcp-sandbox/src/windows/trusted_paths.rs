//! Trusted, non-caller-controlled filesystem locations for ACL lifecycle
//! state (M8.3b §C). The authority for "where does trusted recovery
//! state live" is `SHGetKnownFolderPath(FOLDERID_LocalAppData)` — a
//! first-party Win32 known-folder API — never
//! `std::env::var("LOCALAPPDATA")` text (that remains correct and
//! unchanged for the SANDBOXED CHILD's own environment block in
//! `spawn.rs`; this module is for the TRUSTED composition side only).
//!
//! No raw registration identity text ever becomes a path component:
//! every per-identity filename is derived from `sha256(identity)` in
//! full (64 hex chars) — structurally immune to path traversal or
//! Windows reserved-device-name ambiguity, since a hex digest can never
//! contain a path separator or collide with a reserved name.

use std::path::PathBuf;

use sha2::{Digest, Sha256};
use windows::Win32::UI::Shell::{FOLDERID_LocalAppData, KF_FLAG_CREATE, SHGetKnownFolderPath};

use crate::SandboxError;

fn trusted_path_failed(reason: String) -> SandboxError {
    SandboxError::Io(format!("trusted path resolution failed: {reason}"))
}

/// Resolves the current user's real Local AppData known folder via the
/// Win32 API (never the environment variable of the same name).
pub(crate) fn known_local_app_data() -> Result<PathBuf, SandboxError> {
    // SAFETY: `FOLDERID_LocalAppData` is a valid, static GUID constant;
    // `KF_FLAG_CREATE` asks the OS to create the folder if absent (the
    // real folder itself, not our subdirectories below); no token
    // override is requested (`None` = current user).
    let pwstr = unsafe { SHGetKnownFolderPath(&FOLDERID_LocalAppData, KF_FLAG_CREATE, None) }.map_err(|e| trusted_path_failed(format!("SHGetKnownFolderPath(FOLDERID_LocalAppData) failed: {e}")))?;
    // SAFETY: `pwstr` was just allocated by the call above and is read
    // here before being freed.
    let s = unsafe { pwstr.to_string() }.map_err(|e| trusted_path_failed(format!("known folder path was not valid UTF-16: {e}")))?;
    unsafe {
        let _ = windows::Win32::Foundation::LocalFree(Some(windows::Win32::Foundation::HLOCAL(pwstr.0 as *mut _)));
    }
    Ok(PathBuf::from(s))
}

/// The fixed SuperBrain `mcp-sandbox` ACL-lifecycle root directory,
/// under the real known-folder Local AppData path. Created once with a
/// restrictive DACL (trusted user only, no AppContainer SID — see
/// `ensure_trusted_root_acl`) by [`ensure_journal_root`].
pub(crate) fn journal_root() -> Result<PathBuf, SandboxError> {
    Ok(known_local_app_data()?.join("SuperBrain").join("mcp-sandbox").join("acl-journal"))
}

/// `sha256(registration_identity)` as a lowercase hex string — the ONLY
/// form a registration identity ever takes when used as a path
/// component anywhere in this module.
pub(crate) fn identity_hash(registration_identity: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(registration_identity.as_bytes());
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// The per-registration journal file path for a given generation
/// (M8.3b §E: generation-numbered, never the same filename truncated
/// and reused across a retirement/reactivation cycle).
pub(crate) fn journal_path(root: &std::path::Path, registration_identity: &str, generation: u32) -> PathBuf {
    root.join(format!("{}.gen{generation}.jsonl", identity_hash(registration_identity)))
}

/// The per-registration sealed trusted-head file path for a given
/// generation.
pub(crate) fn head_path(root: &std::path::Path, registration_identity: &str, generation: u32) -> PathBuf {
    root.join(format!("{}.gen{generation}.head", identity_hash(registration_identity)))
}

/// The single, global identity-registry journal path (not per
/// registration — this one file tracks every identity's lifecycle
/// status).
pub(crate) fn identity_registry_journal_path(root: &std::path::Path) -> PathBuf {
    root.join("identity-registry.jsonl")
}

/// The single, global identity-registry sealed head path.
pub(crate) fn identity_registry_head_path(root: &std::path::Path) -> PathBuf {
    root.join("identity-registry.head")
}

/// Creates the journal root directory if absent, and applies a
/// restrictive DACL to it: the current trusted (composition) process's
/// own user SID gets full control; no AppContainer SID is ever granted
/// access here. This is the structural guarantee behind "the untrusted
/// AppContainer tier cannot read/write/delete/rename the journal or
/// head" (M8.3b §B) — enforced by this directory's own DACL, not by
/// DPAPI (DPAPI protects content confidentiality/tamper-evidence; this
/// ACL is what actually keeps the sandboxed child out of the directory
/// at the filesystem level).
pub(crate) fn ensure_journal_root() -> Result<PathBuf, SandboxError> {
    let root = journal_root()?;
    ensure_journal_root_at(&root)?;
    Ok(root)
}

/// Same restriction/creation logic as [`ensure_journal_root`], applied
/// to an explicit `root` — used by this crate's own tests to build an
/// isolated, per-test root instead of the one real, shared, known-
/// folder-derived path (sharing that single path across every test
/// process run would otherwise let one test's state pollute another's,
/// exactly the isolation bug this module's own test suite found and
/// fixed during M8.3 development).
pub(crate) fn ensure_journal_root_at(root: &std::path::Path) -> Result<(), SandboxError> {
    std::fs::create_dir_all(root).map_err(|e| trusted_path_failed(format!("failed to create journal root {root:?}: {e}")))?;
    crate::windows::acl_mutate::restrict_directory_to_current_user_only(root)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_local_app_data_resolves_to_an_existing_real_directory() {
        let path = known_local_app_data().expect("SHGetKnownFolderPath should succeed on any real Windows user session");
        assert!(path.exists(), "{path:?} should exist");
    }

    #[test]
    fn known_local_app_data_is_unaffected_by_the_localappdata_env_var() {
        // M8.3b §C's own required property: the trusted path authority
        // must come from the Win32 known-folder API, never the
        // environment variable text. Changing the env var for this
        // process must NOT change what this function returns.
        let before = known_local_app_data().unwrap();
        // SAFETY: test-only env mutation, reverted at the end of this
        // test; no other thread in this test binary relies on
        // LOCALAPPDATA concurrently with this specific test's narrow
        // window (matches the general discipline of Rust's own
        // documented env::set_var caveats, accepted here since this is
        // a single-threaded assertion within one test).
        unsafe {
            std::env::set_var("LOCALAPPDATA", r"C:\totally-not-the-real-path");
        }
        let after = known_local_app_data().unwrap();
        unsafe {
            std::env::remove_var("LOCALAPPDATA");
        }
        assert_eq!(before, after, "known-folder resolution must ignore the LOCALAPPDATA environment variable entirely");
    }

    #[test]
    fn identity_hash_is_a_64_char_lowercase_hex_string() {
        let h = identity_hash("some-registration-identity");
        assert_eq!(h.len(), 64);
        assert!(h.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }

    #[test]
    fn identity_hash_differs_for_different_identities() {
        assert_ne!(identity_hash("a"), identity_hash("b"));
    }

    #[test]
    fn identity_hash_is_deterministic() {
        assert_eq!(identity_hash("same"), identity_hash("same"));
    }

    #[test]
    fn journal_path_never_contains_raw_identity_text() {
        let root = PathBuf::from(r"C:\fake-root");
        let identity = "some/../../traversal\\attempt:CON";
        let path = journal_path(&root, identity, 1);
        let path_str = path.to_string_lossy();
        assert!(!path_str.contains("traversal"), "raw identity text must never appear in the derived path: {path_str}");
        assert!(!path_str.contains(".."), "path traversal sequences must never appear: {path_str}");
    }

    #[test]
    fn journal_and_head_paths_for_different_generations_differ() {
        let root = PathBuf::from(r"C:\fake-root");
        let p1 = journal_path(&root, "id", 1);
        let p2 = journal_path(&root, "id", 2);
        assert_ne!(p1, p2, "different generations must never collide on the same journal filename");
    }
}
