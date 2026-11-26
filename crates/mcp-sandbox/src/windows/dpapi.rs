//! Local DPAPI wrap/unwrap, reimplemented in THIS crate rather than
//! imported from `vault-security` (frozen dependency boundary:
//! `mcp-sandbox` never depends on `storage`/`vault-security`/any other
//! M7 crate). The pattern (raw `CRYPT_INTEGER_BLOB` in/out,
//! `LocalFree`-the-output-buffer discipline) matches
//! `vault-security::keys::dpapi_protect`/`dpapi_unprotect` exactly —
//! reused because it is already a reviewed, proven pattern in this
//! codebase, not reinvented, but duplicated locally per M8's own
//! established "reimplement, never share" discipline (see
//! `windows::identity`'s own doc comment for the same reasoning applied
//! to hard-link/reparse defense).
//!
//! **What this proves, precisely** (M8.3b §A's corrected claim):
//! `CryptProtectData`/`CryptUnprotectData` bind the sealed bytes'
//! confidentiality and tamper-evidence to the current Windows user
//! context. They prove neither recency nor anti-replay — an actor who
//! already possesses an old, validly-sealed blob can present it again
//! without forging anything. This module's own callers (`trusted_head`)
//! never claim otherwise.

use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{CRYPT_INTEGER_BLOB, CryptProtectData, CryptUnprotectData};
use windows::core::PCWSTR;

use crate::SandboxError;

fn dpapi_failed(reason: String) -> SandboxError {
    SandboxError::Io(format!("DPAPI operation failed: {reason}"))
}

fn copy_blob(blob: &CRYPT_INTEGER_BLOB) -> Vec<u8> {
    if blob.cbData == 0 || blob.pbData.is_null() {
        return Vec::new();
    }
    // SAFETY: `blob.pbData` points at `blob.cbData` initialized bytes,
    // allocated by the Win32 call that produced this blob, valid for the
    // duration of this copy.
    unsafe { std::slice::from_raw_parts(blob.pbData, blob.cbData as usize).to_vec() }
}

/// DPAPI-protects `bytes`, scoped to the current user (no explicit
/// entropy, no prompt, matching `vault-security::keys::dpapi_protect`'s
/// own call shape).
pub(crate) fn dpapi_protect(bytes: &[u8]) -> Result<Vec<u8>, SandboxError> {
    let input = CRYPT_INTEGER_BLOB { cbData: bytes.len() as u32, pbData: bytes.as_ptr() as *mut u8 };
    let mut output = CRYPT_INTEGER_BLOB::default();

    // SAFETY: `input` points at `bytes`, valid for this call's duration.
    // `output` is zero-initialized; on success CryptProtectData
    // allocates its own LocalAlloc'd buffer for it, freed below.
    let result = unsafe { CryptProtectData(&input, PCWSTR::null(), None, None, None, 0, &mut output) };

    match result {
        Ok(()) => {
            let out = copy_blob(&output);
            // SAFETY: `output.pbData` was allocated by the call above;
            // freed here exactly once, after copying its contents out.
            unsafe {
                let _ = LocalFree(Some(HLOCAL(output.pbData as *mut core::ffi::c_void)));
            }
            Ok(out)
        }
        Err(e) => Err(dpapi_failed(format!("CryptProtectData failed: {e}"))),
    }
}

/// DPAPI-unprotects a blob previously produced by [`dpapi_protect`].
/// Fails distinctly (never panics, never silently returns garbage) when
/// the calling user/context differs from the one that sealed the data,
/// or the envelope is otherwise malformed/rejected.
pub(crate) fn dpapi_unprotect(bytes: &[u8]) -> Result<Vec<u8>, SandboxError> {
    if bytes.is_empty() {
        return Err(dpapi_failed("input is empty; cannot be a DPAPI envelope".to_string()));
    }
    let input = CRYPT_INTEGER_BLOB { cbData: bytes.len() as u32, pbData: bytes.as_ptr() as *mut u8 };
    let mut output = CRYPT_INTEGER_BLOB::default();

    // SAFETY: `input` points at `bytes`, valid for this call's duration.
    // `output` is zero-initialized; on success CryptUnprotectData
    // allocates its own LocalAlloc'd buffer for it, freed below.
    let result = unsafe { CryptUnprotectData(&input, None, None, None, None, 0, &mut output) };

    match result {
        Ok(()) => {
            let out = copy_blob(&output);
            // SAFETY: `output.pbData` was allocated by the call above;
            // freed here exactly once, after copying its contents out.
            unsafe {
                let _ = LocalFree(Some(HLOCAL(output.pbData as *mut core::ffi::c_void)));
            }
            Ok(out)
        }
        Err(e) => Err(dpapi_failed(format!("CryptUnprotectData failed (wrong user context or malformed envelope): {e}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protect_then_unprotect_round_trips_exact_bytes() {
        let original = b"mcp-sandbox trusted head test payload".to_vec();
        let sealed = dpapi_protect(&original).expect("protect should succeed for the current user");
        assert_ne!(sealed, original, "sealed bytes must not equal the plaintext");
        let unsealed = dpapi_unprotect(&sealed).expect("unprotect should succeed in the same user context");
        assert_eq!(unsealed, original);
    }

    #[test]
    fn unprotect_rejects_garbage_input() {
        let garbage = vec![1u8, 2, 3, 4, 5];
        let result = dpapi_unprotect(&garbage);
        assert!(result.is_err(), "garbage bytes must never unprotect successfully");
    }

    #[test]
    fn unprotect_rejects_empty_input() {
        let result = dpapi_unprotect(&[]);
        assert!(result.is_err());
    }

    #[test]
    fn protect_of_empty_input_still_round_trips() {
        let sealed = dpapi_protect(&[]).expect("protecting empty bytes should still succeed");
        let unsealed = dpapi_unprotect(&sealed).expect("unprotect should succeed");
        assert!(unsealed.is_empty());
    }
}
