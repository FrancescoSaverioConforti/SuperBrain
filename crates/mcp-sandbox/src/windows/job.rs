//! Job Object containment. Ported from `crates/mcp-client/src/windows_job.rs`'s
//! `OwnedJobHandle` (M6.6) per M8.2's migration-phase-1 instruction:
//! reproduce the existing, proven behavior first, in this crate,
//! BEFORE `mcp-client-cli` switches to consuming it from here and
//! BEFORE the old implementation is removed from `mcp-client`. Both
//! implementations exist simultaneously during this migration window —
//! intentional, not an oversight.
//!
//! Preserves exactly the same security property the original closes:
//! `KILL_ON_JOB_CLOSE` is set at job-creation time, before any process
//! is ever assigned to it, so dropping this handle terminates every
//! process still in the job — the whole contained process tree, since
//! no `SILENT_BREAKAWAY_OK`/`BREAKAWAY_OK` limit is ever set.

use std::ffi::c_void;

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::JobObjects::{CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject};

use crate::SandboxError;

fn job_failed(reason: String) -> SandboxError {
    SandboxError::JobSetupFailed { reason }
}

/// An owned Windows Job Object handle with `KILL_ON_JOB_CLOSE` already
/// configured at creation. Dropping it terminates every process still
/// assigned to the job.
pub(crate) struct OwnedJobHandle(HANDLE);

impl OwnedJobHandle {
    /// Creates a new, anonymous job object with `KILL_ON_JOB_CLOSE`
    /// already configured. Returns an error (no handle leaked) if
    /// either the create or the limit-configuration step fails — a
    /// caller must never treat a job object without this limit as
    /// equivalent to one with it.
    pub(crate) fn create_with_kill_on_close() -> Result<Self, SandboxError> {
        // SAFETY: `CreateJobObjectW(None, PCWSTR::null())` creates an
        // anonymous job object; no attributes/name pointers are kept
        // past this call.
        let handle = unsafe { CreateJobObjectW(None, windows::core::PCWSTR::null()) }.map_err(|e| job_failed(format!("CreateJobObjectW failed: {e}")))?;
        let job = Self(handle);

        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: `info` is a valid, fully-initialized struct; its
        // address and exact size are passed together, matching what
        // `SetInformationJobObject` requires for this information class.
        unsafe { SetInformationJobObject(job.0, JobObjectExtendedLimitInformation, &info as *const _ as *const c_void, std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32) }
            .map_err(|e| job_failed(format!("SetInformationJobObject failed: {e}")))?;

        Ok(job)
    }

    pub(crate) fn raw(&self) -> HANDLE {
        self.0
    }

    /// A NULL `HANDLE` — never created by `CreateJobObjectW`; closing
    /// it on eventual Drop is a documented, safe no-op. Used only by
    /// `start_kill` (see `spawn.rs`) to leave a placeholder in place of
    /// a real job handle it has already closed itself.
    pub(crate) fn placeholder() -> Self {
        Self(HANDLE::default())
    }
}

impl Drop for OwnedJobHandle {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a valid job object handle (or the NULL
        // placeholder, whose CloseHandle is a documented no-op) owned
        // exclusively by this struct, closed exactly once here.
        // KILL_ON_JOB_CLOSE means this also terminates every process
        // still assigned to the job.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_with_kill_on_close_succeeds_and_closes_without_panicking() {
        let job = OwnedJobHandle::create_with_kill_on_close().expect("job creation should succeed on any Windows 10+ host");
        drop(job);
    }

    #[test]
    fn placeholder_is_a_null_handle_and_closes_without_panicking() {
        let job = OwnedJobHandle::placeholder();
        assert!(job.raw().is_invalid());
        drop(job);
    }
}
