//! AppContainer profile identity: stable per trusted registration (per
//! M8.1b's design decision — never a single shared identity across
//! registrations, never derived from remote/server-supplied metadata).
//!
//! **Idempotency, empirically confirmed in M8.1c/M8.1d**:
//! `CreateAppContainerProfile` on an already-existing name returns
//! `ERROR_ALREADY_EXISTS` and does NOT hand back a usable SID. The
//! correct pattern — attempt create, absorb `ERROR_ALREADY_EXISTS` as
//! success, then ALWAYS separately derive the SID — is implemented
//! here exactly as that empirical finding requires.

use windows::Win32::Foundation::ERROR_ALREADY_EXISTS;
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::Isolation::{CreateAppContainerProfile, DeleteAppContainerProfile, DeriveAppContainerSidFromAppContainerName, GetAppContainerFolderPath};
use windows::Win32::Security::PSID;
use windows::core::{HRESULT, PCWSTR};

use crate::SandboxError;

/// An owned AppContainer SID, obtained via `DeriveAppContainerSidFromAppContainerName`.
/// The underlying `PSID` is allocated by the OS (documented as
/// `LocalAlloc`-backed); this type's `Drop` frees it exactly once, and
/// never before the last use of `.raw()` — callers holding this value
/// alive for the duration of a `CreateProcessW` call get that guarantee
/// for free via normal Rust ownership/borrowing, closing exactly the
/// buffer-lifetime bug the M8.1b probe hit (a native buffer freed
/// before `CreateProcessW` read through the pointer it held).
pub(crate) struct AppContainerSid(PSID);

impl AppContainerSid {
    pub(crate) fn raw(&self) -> PSID {
        self.0
    }

    /// Test-only: wraps an already-derived `PSID` (e.g. from
    /// `DeriveAppContainerSidFromAppContainerName` called directly by a
    /// test) without going through `ensure_profile`'s own create-or-
    /// derive logic — used specifically to prove that SID derivation
    /// alone is NOT proof of profile existence (a test needs a `PSID`
    /// for a name whose profile was never created via `ensure_profile`,
    /// which this constructor allows without itself creating one).
    #[cfg(test)]
    pub(crate) fn from_raw_for_test(sid: PSID) -> Self {
        Self(sid)
    }

    /// The SID's own string form (`S-1-15-2-...`), needed by
    /// `GetAppContainerFolderPath` (which takes a SID *string*, not a
    /// `PSID`, unlike every other API this module calls).
    pub(crate) fn to_string_sid(&self) -> Result<String, SandboxError> {
        let mut pwstr = windows::core::PWSTR::null();
        // SAFETY: `self.raw()` is a valid SID for the duration of this
        // call; `pwstr` receives a freshly LocalAlloc'd string on success.
        unsafe { ConvertSidToStringSidW(self.raw(), &mut pwstr) }.map_err(|e| SandboxError::AppContainerSetupFailed { identity: String::new(), reason: format!("ConvertSidToStringSidW failed: {e}") })?;
        // SAFETY: `pwstr` was just allocated above and is read here
        // before being freed.
        let s = unsafe { pwstr.to_string() }.map_err(|e| SandboxError::AppContainerSetupFailed { identity: String::new(), reason: format!("SID string was not valid UTF-16: {e}") })?;
        unsafe {
            let _ = windows::Win32::Foundation::LocalFree(Some(windows::Win32::Foundation::HLOCAL(pwstr.0 as *mut _)));
        }
        Ok(s)
    }

    /// This AppContainer's own, default-accessible private storage
    /// folder (`%LOCALAPPDATA%\Packages\<profile>\AC`), via the real
    /// `GetAppContainerFolderPath` API — never a guessed/hand-built
    /// path string. Confirmed (M8.1c/d, and the real-world
    /// CreateProcessW/ERROR_ENVVAR_NOT_FOUND investigation this
    /// session) to be the one location an AppContainer process can
    /// always reach without any ACL grant, and the correct basis for
    /// that process's own `LOCALAPPDATA`/`TEMP`/`TMP` environment
    /// variables.
    pub(crate) fn folder_path(&self) -> Result<std::path::PathBuf, SandboxError> {
        let sid_string = self.to_string_sid()?;
        let sid_wide: Vec<u16> = sid_string.encode_utf16().chain(std::iter::once(0)).collect();
        let sid_pcwstr = PCWSTR(sid_wide.as_ptr());
        // SAFETY: `sid_pcwstr` points at `sid_wide`, which outlives this call.
        let pwstr = unsafe { GetAppContainerFolderPath(sid_pcwstr) }.map_err(|e| SandboxError::AppContainerSetupFailed { identity: String::new(), reason: format!("GetAppContainerFolderPath failed: {e}") })?;
        // SAFETY: `pwstr` was just allocated by the call above and is
        // read here before being freed.
        let s = unsafe { pwstr.to_string() }.map_err(|e| SandboxError::AppContainerSetupFailed { identity: String::new(), reason: format!("folder path was not valid UTF-16: {e}") })?;
        unsafe {
            let _ = windows::Win32::Foundation::LocalFree(Some(windows::Win32::Foundation::HLOCAL(pwstr.0 as *mut _)));
        }
        Ok(std::path::PathBuf::from(s))
    }
}

impl Drop for AppContainerSid {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: `self.0` was allocated by `DeriveAppContainerSidFromAppContainerName`
            // (documented LocalAlloc-backed) and is owned exclusively by
            // this struct, freed exactly once here.
            unsafe {
                let _ = windows::Win32::Foundation::LocalFree(Some(windows::Win32::Foundation::HLOCAL(self.0.0)));
            }
        }
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Ensures an AppContainer profile named `identity` exists (creating it
/// if absent, absorbing `ERROR_ALREADY_EXISTS` as success if already
/// present — the one real idempotency behavior confirmed empirically,
/// see this module's own doc comment), then derives and returns its
/// SID. `identity` must already be a stable, locally-trusted
/// registration name — never anything derived from remote MCP server
/// metadata.
pub(crate) fn ensure_profile(identity: &str) -> Result<AppContainerSid, SandboxError> {
    let setup_failed = |reason: String| SandboxError::AppContainerSetupFailed { identity: identity.to_string(), reason };

    let name_wide = to_wide(identity);
    let name_pcwstr = PCWSTR(name_wide.as_ptr());

    // SAFETY: `name_pcwstr` points at `name_wide`, which outlives this
    // call. `pcapabilities: None` — M8.2 grants no AppContainer
    // capabilities (M8 v1 network decision: NetworkScope::None only;
    // no filesystem capability is needed since M8.2's filesystem
    // enforcement is ACL-based, realized in M8.3, not capability-based).
    let create_result = unsafe { CreateAppContainerProfile(name_pcwstr, name_pcwstr, name_pcwstr, None) };

    match create_result {
        Ok(_sid) => {
            // CreateAppContainerProfile's own returned SID is immediately
            // dropped/ignored here (not wrapped in AppContainerSid) --
            // ALWAYS re-derive via DeriveAppContainerSidFromAppContainerName
            // below, matching the uniform code path for both the
            // just-created and already-existing cases, per this
            // module's own doc comment.
        }
        Err(e) => {
            let is_already_exists = e.code() == HRESULT::from_win32(ERROR_ALREADY_EXISTS.0);
            if !is_already_exists {
                return Err(setup_failed(format!("CreateAppContainerProfile failed: {e}")));
            }
        }
    }

    // SAFETY: `name_pcwstr` points at `name_wide`, which outlives this
    // call.
    let sid = unsafe { DeriveAppContainerSidFromAppContainerName(name_pcwstr) }.map_err(|e| setup_failed(format!("DeriveAppContainerSidFromAppContainerName failed: {e}")))?;

    Ok(AppContainerSid(sid))
}

/// Removes the AppContainer profile named `identity`, if present. Does
/// NOT remove any filesystem ACE referencing this identity's SID — that
/// is a separate concern (M8.3's own `AclGrantRecord` lifecycle); a
/// caller managing ACL grants must remove them BEFORE calling this
/// (M8.1b/M8.1c's own documented ordering: ACE removal before profile
/// deletion, since the derived SID is deterministic and therefore
/// reusable by a later registration of the same name).
#[allow(dead_code)] // used by this module's own tests today; the real M8.3 ACL-grant lifecycle (registration removal) will call this from mcp-client-cli's composition code
pub(crate) fn delete_profile(identity: &str) -> Result<(), SandboxError> {
    let name_wide = to_wide(identity);
    let name_pcwstr = PCWSTR(name_wide.as_ptr());
    // SAFETY: `name_pcwstr` points at `name_wide`, which outlives this call.
    unsafe { DeleteAppContainerProfile(name_pcwstr) }.map_err(|e| SandboxError::AppContainerSetupFailed { identity: identity.to_string(), reason: format!("DeleteAppContainerProfile failed: {e}") })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_identity(label: &str) -> String {
        format!("McpSandboxTest{label}{}", uuid::Uuid::new_v4().simple())
    }

    #[test]
    fn ensure_profile_succeeds_and_derives_a_real_sid() {
        let identity = unique_identity("A");
        let result = ensure_profile(&identity);
        assert!(result.is_ok(), "expected Ok, got {:?}", result.err());
        let _ = delete_profile(&identity);
    }

    #[test]
    fn ensure_profile_is_idempotent_and_derives_the_same_sid_both_times() {
        let identity = unique_identity("B");
        let sid1 = ensure_profile(&identity).unwrap();
        let sid1_str = sid_to_string(&sid1);
        let sid2 = ensure_profile(&identity).unwrap();
        let sid2_str = sid_to_string(&sid2);
        assert_eq!(sid1_str, sid2_str, "the same identity must always derive the same SID");
        let _ = delete_profile(&identity);
    }

    #[test]
    fn different_identities_derive_different_sids() {
        let identity_a = unique_identity("C1");
        let identity_b = unique_identity("C2");
        let sid_a = ensure_profile(&identity_a).unwrap();
        let sid_b = ensure_profile(&identity_b).unwrap();
        assert_ne!(sid_to_string(&sid_a), sid_to_string(&sid_b), "distinct identities must never derive the same SID");
        let _ = delete_profile(&identity_a);
        let _ = delete_profile(&identity_b);
    }

    #[test]
    fn delete_profile_removes_a_real_profile() {
        let identity = unique_identity("D");
        ensure_profile(&identity).unwrap();
        let delete_result = delete_profile(&identity);
        assert!(delete_result.is_ok(), "expected Ok, got {:?}", delete_result.err());
    }

    fn sid_to_string(sid: &AppContainerSid) -> String {
        sid.to_string_sid().expect("a valid AppContainer SID must always convert to a string")
    }

    #[test]
    fn folder_path_returns_a_real_existing_directory() {
        let identity = unique_identity("E");
        let sid = ensure_profile(&identity).unwrap();
        let path = sid.folder_path().expect("GetAppContainerFolderPath should succeed for a real profile");
        assert!(path.exists(), "the AppContainer's own folder path must exist on disk: {path:?}");
        let _ = delete_profile(&identity);
    }
}
