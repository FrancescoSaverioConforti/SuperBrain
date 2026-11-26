//! DPAPI-sealed trusted head (M8.3 design, Layer 3 of the five-layer
//! model). Proves the journal's real on-disk tail is the same tail a
//! trusted-user-context process last attested — defends against the
//! untrusted AppContainer tier replaying/truncating the journal (the
//! property the journal-root ACL + this seal jointly provide), NOT
//! against a same-user trusted-host replay (M8.3b §A/§B's corrected,
//! honest scope — DPAPI alone cannot prove recency against an actor who
//! already has a full old (journal, head) pair and the same user's
//! DPAPI context).
//!
//! Never overwritten in place (M8.3b §F): every write goes to a
//! temporary sibling file, flushed durably, then atomically renamed
//! over the previous head via `MoveFileExW(MOVEFILE_REPLACE_EXISTING |
//! MOVEFILE_WRITE_THROUGH)` — an NTFS same-volume rename is a single
//! atomic directory-entry update, so there is no OS-observable
//! half-old/half-new intermediate state.

use std::io::Write;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{FlushFileBuffers, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW};

use crate::SandboxError;
use crate::windows::dpapi::{dpapi_protect, dpapi_unprotect};

fn head_failed(reason: String) -> SandboxError {
    SandboxError::Io(format!("trusted head error: {reason}"))
}

/// A process-id + nanosecond-timestamp-based uniqueness suffix for the
/// temporary sibling file's own name — never a security property, only
/// needed to avoid two concurrent writers picking the identical temp
/// filename (an extremely unlikely collision even without this, since
/// the per-registration lifecycle lock already serializes writers to
/// the SAME head path).
fn temp_suffix() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos()
}

/// The sealed head's own plaintext contents (before DPAPI-wrapping).
/// `head_nonce` is retained ONLY as a uniqueness/diagnostic field — per
/// M8.3b §A's corrected claim, it provides no anti-replay security
/// property and must never be treated as one.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct TrustedHead {
    pub(crate) format_version: u32,
    pub(crate) registration_identity_hash: String,
    pub(crate) tail_sequence: u64,
    pub(crate) tail_record_hash: String,
    /// Diagnostic/uniqueness only -- NOT a security property (M8.3b §A).
    pub(crate) head_nonce: [u8; 16],
}

const CURRENT_FORMAT_VERSION: u32 = 1;

impl TrustedHead {
    pub(crate) fn new(registration_identity_hash: String, tail_sequence: u64, tail_record_hash: String) -> Self {
        let nonce = diagnostic_nonce(&registration_identity_hash, tail_sequence, &tail_record_hash);
        Self { format_version: CURRENT_FORMAT_VERSION, registration_identity_hash, tail_sequence, tail_record_hash, head_nonce: nonce }
    }
}

/// A non-cryptographic, non-security uniqueness value for `head_nonce`
/// (M8.3b §A: diagnostic only, never an anti-replay property) — derived
/// from the current time plus the head's own content, never claimed to
/// be unpredictable or security-relevant. Using `sha2` (already a
/// direct dependency for the journal's own hash chain) instead of
/// adding a dedicated RNG/UUID dependency for a field with no security
/// role.
fn diagnostic_nonce(registration_identity_hash: &str, tail_sequence: u64, tail_record_hash: &str) -> [u8; 16] {
    use sha2::{Digest, Sha256};
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(registration_identity_hash.as_bytes());
    hasher.update(tail_sequence.to_le_bytes());
    hasher.update(tail_record_hash.as_bytes());
    hasher.update(now.as_nanos().to_le_bytes());
    let digest = hasher.finalize();
    let mut nonce = [0u8; 16];
    nonce.copy_from_slice(&digest[..16]);
    nonce
}

/// Reads and DPAPI-unseals the head at `path`. Returns `Ok(None)` only
/// when the file does not exist at all (a legitimate "never written"
/// state); any other failure (DPAPI context mismatch, malformed
/// envelope, malformed plaintext) is a distinct `Err` — callers
/// (`acl_lifecycle`) must treat `Err` as "head present but unreadable",
/// never silently equivalent to "no head."
pub(crate) fn read_head(path: &Path) -> Result<Option<TrustedHead>, SandboxError> {
    if !path.exists() {
        return Ok(None);
    }
    let sealed = std::fs::read(path).map_err(|e| head_failed(format!("failed to read head file {path:?}: {e}")))?;
    let plaintext = dpapi_unprotect(&sealed)?;
    let head: TrustedHead = serde_json::from_slice(&plaintext).map_err(|e| head_failed(format!("sealed head plaintext was not a valid TrustedHead: {e}")))?;
    Ok(Some(head))
}

/// Durably writes `head` to `path`, NEVER in place: serialize -> DPAPI
/// seal -> write to a temporary sibling -> flush + `FlushFileBuffers`
/// -> atomic `MoveFileExW` replace -> reopen + unseal + verify the
/// intended tail round-trips exactly (M8.3b §F's full algorithm).
pub(crate) fn write_head_durably(path: &Path, head: &TrustedHead) -> Result<(), SandboxError> {
    let plaintext = serde_json::to_vec(head).map_err(|e| head_failed(format!("head serialization failed: {e}")))?;
    let sealed = dpapi_protect(&plaintext)?;

    let temp_path = path.with_extension(format!("tmp-{}-{}", std::process::id(), temp_suffix()));
    {
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true);
        opts.write(true);
        opts.truncate(true);
        opts.custom_flags(0);
        let mut temp_file = opts.open(&temp_path).map_err(|e| head_failed(format!("failed to create temp head file {temp_path:?}: {e}")))?;
        temp_file.write_all(&sealed).map_err(|e| head_failed(format!("temp head write failed: {e}")))?;
        temp_file.flush().map_err(|e| head_failed(format!("temp head userspace flush failed: {e}")))?;
        let raw_handle = HANDLE(temp_file.as_raw_handle());
        // SAFETY: `raw_handle` is valid and owned by `temp_file` for the
        // duration of this call.
        unsafe { FlushFileBuffers(raw_handle) }.map_err(|e| head_failed(format!("FlushFileBuffers on temp head failed: {e}")))?;
        // `temp_file` drops here, closing the handle before the rename
        // below -- MoveFileExW requires the destination not be held
        // open with an incompatible sharing mode by this same process
        // in a way that would block the rename; dropping first avoids
        // that entirely.
    }

    let temp_wide: Vec<u16> = temp_path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let final_wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    // SAFETY: both wide strings are NUL-terminated and kept alive for
    // the duration of this call.
    unsafe { MoveFileExW(windows::core::PCWSTR(temp_wide.as_ptr()), windows::core::PCWSTR(final_wide.as_ptr()), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH) }
        .map_err(|e| head_failed(format!("MoveFileExW (atomic head replace) failed: {e}")))?;

    // Verify-after-write (M8.3b §F step 8): reopen, unseal, confirm the
    // intended tail round-trips exactly.
    let reread = read_head(path)?;
    match reread {
        Some(h) if &h == head => Ok(()),
        Some(h) => Err(head_failed(format!("post-write verification mismatch: wrote {head:?}, read back {h:?}"))),
        None => Err(head_failed("post-write verification failed: head file is absent immediately after a successful MoveFileExW".to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_test_path() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("mcp-sandbox-head-test-{}.head", uuid::Uuid::new_v4()))
    }

    #[test]
    fn missing_head_reads_as_none() {
        let path = unique_test_path();
        let result = read_head(&path).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn write_then_read_round_trips_exactly() {
        let path = unique_test_path();
        let head = TrustedHead::new("idhash".to_string(), 3, "somehash".to_string());
        write_head_durably(&path, &head).unwrap();
        let read_back = read_head(&path).unwrap().unwrap();
        assert_eq!(read_back, head);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn rewriting_the_head_never_leaves_a_stray_temp_file() {
        let path = unique_test_path();
        let parent = path.parent().unwrap().to_path_buf();
        let stem = path.file_stem().unwrap().to_string_lossy().to_string();

        let head1 = TrustedHead::new("idhash".to_string(), 0, "h0".to_string());
        write_head_durably(&path, &head1).unwrap();
        let head2 = TrustedHead::new("idhash".to_string(), 1, "h1".to_string());
        write_head_durably(&path, &head2).unwrap();

        let read_back = read_head(&path).unwrap().unwrap();
        assert_eq!(read_back, head2, "the second write must win");

        let stray_temps: Vec<_> = std::fs::read_dir(&parent)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(&stem) && e.file_name().to_string_lossy().contains("tmp-"))
            .collect();
        assert!(stray_temps.is_empty(), "no temp sibling file should remain after a successful rename: {stray_temps:?}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn head_nonce_differs_across_constructions_but_is_documented_as_non_security() {
        let h1 = TrustedHead::new("id".to_string(), 0, "h".to_string());
        let h2 = TrustedHead::new("id".to_string(), 0, "h".to_string());
        assert_ne!(h1.head_nonce, h2.head_nonce, "nonce should differ for uniqueness/diagnostic purposes");
    }

    #[test]
    fn sealed_bytes_on_disk_do_not_contain_the_plaintext_tail_hash() {
        let path = unique_test_path();
        let head = TrustedHead::new("idhash".to_string(), 7, "a-very-distinctive-tail-hash-value".to_string());
        write_head_durably(&path, &head).unwrap();
        let on_disk = std::fs::read(&path).unwrap();
        let on_disk_text = String::from_utf8_lossy(&on_disk);
        assert!(!on_disk_text.contains("a-very-distinctive-tail-hash-value"), "DPAPI-sealed bytes must not contain the plaintext tail hash");
        let _ = std::fs::remove_file(&path);
    }
}
