//! Creation-time `PROC_THREAD_ATTRIBUTE_LIST` construction, carrying
//! `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES`, `PROC_THREAD_ATTRIBUTE_JOB_LIST`,
//! and `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` together in ONE list, so all
//! three apply atomically at `CreateProcessW` time — no second phase,
//! no race (M8.1c proved this composition works; M8.2 ports it into
//! production code).
//!
//! **The M8.1b probe bug this module exists to never repeat**: in
//! PowerShell, `$si.StartupInfo.cb = X` on a nested value-type struct
//! silently writes into a discarded copy, leaving `cb` wrong and
//! causing `CreateProcessW` to either reject the call or silently
//! ignore the attribute list. Rust has no equivalent footgun for this
//! specific mistake (there is no implicit by-value copy-on-field-access
//! for a `&mut` struct field), but `spawn.rs`'s own construction of
//! `STARTUPINFOEXW` is written to set `.StartupInfo.cb` directly on the
//! real struct, confirmed by this crate's own regression test
//! asserting the field holds `size_of::<STARTUPINFOEXW>()` immediately
//! before the real `CreateProcessW` call.

use std::ffi::c_void;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Security::{PSID, SID_AND_ATTRIBUTES, SECURITY_CAPABILITIES};
use windows::Win32::System::Threading::{
    InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
    UpdateProcThreadAttribute,
};

use crate::SandboxError;

fn attr_failed(reason: String) -> SandboxError {
    SandboxError::AttributeListFailed { reason }
}

/// An owned `PROC_THREAD_ATTRIBUTE_LIST` buffer carrying exactly the
/// attributes this crate needs: AppContainer security capabilities, Job
/// Object list, and inheritable-handle list. Holds the backing byte
/// buffer alive for its own lifetime (the list header points into it)
/// and is released via `DeleteProcThreadAttributeList` on drop.
pub(crate) struct AttributeList {
    #[allow(dead_code)] // kept alive only for Drop ordering relative to `list`
    buffer: Vec<u8>,
    list: LPPROC_THREAD_ATTRIBUTE_LIST,
}

impl AttributeList {
    pub(crate) fn raw(&self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.list
    }

    /// Builds the attribute list with all three attributes. `app_container_sid`,
    /// `job_handle`, and `inherit_handles` must each outlive the
    /// returned list AND the `CreateProcessW` call it is used in — this
    /// function borrows them, it does not take ownership.
    pub(crate) fn with_security_capabilities_job_and_handles(
        security_capabilities: &SECURITY_CAPABILITIES,
        job_handle: &HANDLE,
        inherit_handles: &[HANDLE],
    ) -> Result<Self, SandboxError> {
        const ATTRIBUTE_COUNT: u32 = 3;

        let mut required_size: usize = 0;
        // SAFETY: documented sizing-call pattern -- `None` list, only
        // `required_size` is written.
        let first = unsafe { InitializeProcThreadAttributeList(None, ATTRIBUTE_COUNT, None, &mut required_size) };
        if first.is_ok() || required_size == 0 {
            return Err(attr_failed("InitializeProcThreadAttributeList sizing call did not fail as documented; refusing to proceed with an untrusted buffer size".to_string()));
        }

        let mut buffer = vec![0u8; required_size];
        let list = LPPROC_THREAD_ATTRIBUTE_LIST(buffer.as_mut_ptr() as *mut c_void);

        // SAFETY: `buffer` is sized exactly to `required_size` and kept
        // alive for this struct's own lifetime; `list` points into it.
        unsafe { InitializeProcThreadAttributeList(Some(list), ATTRIBUTE_COUNT, None, &mut required_size) }.map_err(|e| attr_failed(format!("InitializeProcThreadAttributeList real call failed: {e}")))?;

        let attrs = Self { buffer, list };

        // SAFETY: `security_capabilities` outlives this call (borrowed
        // from the caller, kept alive across CreateProcessW).
        unsafe {
            UpdateProcThreadAttribute(
                attrs.list,
                0,
                PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES as usize,
                Some(security_capabilities as *const SECURITY_CAPABILITIES as *const c_void),
                std::mem::size_of::<SECURITY_CAPABILITIES>(),
                None,
                None,
            )
        }
        .map_err(|e| attr_failed(format!("UpdateProcThreadAttribute(SECURITY_CAPABILITIES) failed: {e}")))?;

        // SAFETY: `job_handle` outlives this call (borrowed from the
        // caller, kept alive across CreateProcessW).
        unsafe {
            UpdateProcThreadAttribute(attrs.list, 0, PROC_THREAD_ATTRIBUTE_JOB_LIST as usize, Some(job_handle as *const HANDLE as *const c_void), std::mem::size_of::<HANDLE>(), None, None)
        }
        .map_err(|e| attr_failed(format!("UpdateProcThreadAttribute(JOB_LIST) failed: {e}")))?;

        // SAFETY: `inherit_handles` outlives this call (borrowed from
        // the caller, kept alive across CreateProcessW); its address
        // and exact byte length are passed together.
        unsafe {
            UpdateProcThreadAttribute(
                attrs.list,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                Some(inherit_handles.as_ptr() as *const c_void),
                std::mem::size_of_val(inherit_handles),
                None,
                None,
            )
        }
        .map_err(|e| attr_failed(format!("UpdateProcThreadAttribute(HANDLE_LIST) failed: {e}")))?;

        Ok(attrs)
    }
}

impl Drop for AttributeList {
    fn drop(&mut self) {
        // SAFETY: `self.list` was initialized above and is released
        // exactly once here, before `self.buffer` (the memory it points
        // into) is freed by this struct's own auto-generated `Vec` drop.
        unsafe { windows::Win32::System::Threading::DeleteProcThreadAttributeList(self.list) };
    }
}

/// Builds a `SECURITY_CAPABILITIES` value for `app_container_sid`, with
/// no capabilities granted (M8 v1: no AppContainer capability is ever
/// requested — filesystem enforcement is ACL-based, network scope is
/// always `None`).
pub(crate) fn security_capabilities_no_capabilities(app_container_sid: PSID) -> SECURITY_CAPABILITIES {
    SECURITY_CAPABILITIES { AppContainerSid: app_container_sid, Capabilities: std::ptr::null_mut::<SID_AND_ATTRIBUTES>(), CapabilityCount: 0, Reserved: 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows::appcontainer;
    use crate::windows::job::OwnedJobHandle;

    #[test]
    fn with_security_capabilities_job_and_handles_succeeds_for_real_values() {
        let identity = format!("McpSandboxAttrTest{}", uuid::Uuid::new_v4().simple());
        let sid = appcontainer::ensure_profile(&identity).unwrap();
        let sec_cap = security_capabilities_no_capabilities(sid.raw());
        let job = OwnedJobHandle::create_with_kill_on_close().unwrap();
        let job_handle = job.raw();
        let dummy_handle = HANDLE::default();
        let handles = [dummy_handle];
        let result = AttributeList::with_security_capabilities_job_and_handles(&sec_cap, &job_handle, &handles);
        assert!(result.is_ok(), "expected Ok, got {:?}", result.err());
        let _ = appcontainer::delete_profile(&identity);
    }

    #[test]
    fn with_security_capabilities_job_and_handles_rejects_an_empty_handle_list() {
        let identity = format!("McpSandboxAttrTest{}", uuid::Uuid::new_v4().simple());
        let sid = appcontainer::ensure_profile(&identity).unwrap();
        let sec_cap = security_capabilities_no_capabilities(sid.raw());
        let job = OwnedJobHandle::create_with_kill_on_close().unwrap();
        let job_handle = job.raw();
        let result = AttributeList::with_security_capabilities_job_and_handles(&sec_cap, &job_handle, &[]);
        assert!(result.is_err(), "an empty handle list must be rejected, matching the existing windows_job.rs precedent");
        let _ = appcontainer::delete_profile(&identity);
    }
}
