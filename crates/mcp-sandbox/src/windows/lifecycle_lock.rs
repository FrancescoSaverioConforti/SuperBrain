//! Per-registration, cross-process lifecycle mutex (M8.3 design §H,
//! M8.3a §8's full-hash naming correction). Serializes every grant/
//! revoke/reconcile operation on the SAME registration identity across
//! processes; two different registrations' operations never contend.
//! A second caller that cannot acquire within a bounded wait receives a
//! typed busy error, never blocks indefinitely and never proceeds
//! unsynchronized.
//!
//! The mutex's own DACL is restricted to the current trusted user
//! only, immediately after creation — an AppContainer process (which
//! has no capability granting it access to an arbitrary named kernel
//! object outside its own container, and is additionally denied by
//! this explicit DACL even if it somehow guessed the name) cannot open
//! or signal this lock. See `appcontainer_child_cannot_open_the_lifecycle_mutex`
//! in `acl_lifecycle`'s own integration tests for the real-AppContainer
//! proof.

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Security::Authorization::SE_KERNEL_OBJECT;
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};

use crate::SandboxError;

fn lock_failed(reason: String) -> SandboxError {
    SandboxError::Io(format!("lifecycle lock error: {reason}"))
}

const DEFAULT_WAIT_MS: u32 = 5_000;

/// A held per-registration lifecycle lock. Releasing/closing happens on
/// `Drop`, so a panic mid-operation still releases the lock rather than
/// leaving it held forever (the OS also releases it automatically if
/// the owning process dies, closing the "stale lock file" problem a
/// filesystem-based lock would have).
pub(crate) struct LifecycleLock {
    handle: HANDLE,
}

impl Drop for LifecycleLock {
    fn drop(&mut self) {
        // SAFETY: `self.handle` is a valid, currently-owned mutex handle
        // for the duration of this process holding it; released exactly
        // once here.
        unsafe {
            let _ = ReleaseMutex(self.handle);
            let _ = CloseHandle(self.handle);
        }
    }
}

/// Builds the mutex's own name from the FULL identity hash (M8.3a §8:
/// never truncated) — `Local\` session-local namespace, never `Global\`
/// (this lock only needs to serialize within the current user session,
/// matching the trusted-composition-process-only scope this whole
/// lifecycle machinery operates in).
fn mutex_name(identity_hash_full: &str) -> String {
    format!("Local\\SuperBrainAclLifecycle_{identity_hash_full}")
}

/// Restricts the mutex's own DACL to the current trusted process's own
/// user SID — reuses `acl_mutate`'s own current-user-SID resolution,
/// but applies it to a kernel object (`SE_KERNEL_OBJECT`), not a
/// filesystem object.
fn restrict_mutex_to_current_user_only(handle: HANDLE) -> Result<(), SandboxError> {
    crate::windows::acl_mutate::restrict_kernel_object_to_current_user_only(handle, SE_KERNEL_OBJECT)
}

/// Acquires the per-registration lifecycle lock, waiting up to
/// `DEFAULT_WAIT_MS`. Returns [`SandboxError::Io`] with a
/// recognizable "busy" message if another process (or another
/// operation in this same process) already holds it past the timeout —
/// never blocks indefinitely.
pub(crate) fn acquire(identity_hash_full: &str) -> Result<LifecycleLock, SandboxError> {
    let name = mutex_name(identity_hash_full);
    let name_wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `name_wide` is NUL-terminated and outlives this call; no
    // initial ownership is requested (`binitialowner: false`) so the
    // subsequent WaitForSingleObject below is the real acquisition
    // step, matching the documented CreateMutexW + WaitForSingleObject
    // acquisition pattern.
    let handle = unsafe { CreateMutexW(None, false, windows::core::PCWSTR(name_wide.as_ptr())) }.map_err(|e| lock_failed(format!("CreateMutexW failed: {e}")))?;

    // Restrict the DACL immediately after creation/open -- whether this
    // call created a brand-new mutex or opened an already-existing one
    // (CreateMutexW does both), the DACL is (re-)applied here each
    // time, so even a mutex that already existed from a previous
    // process's creation ends up with this restriction enforced.
    if let Err(e) = restrict_mutex_to_current_user_only(handle) {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return Err(e);
    }

    // SAFETY: `handle` is a valid mutex handle for the duration of this
    // call.
    let wait_result = unsafe { WaitForSingleObject(handle, DEFAULT_WAIT_MS) };
    if wait_result != WAIT_OBJECT_0 {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return Err(lock_failed(format!("lifecycle lock busy: another operation on this registration identity is already in progress (WaitForSingleObject returned {wait_result:?})")));
    }

    Ok(LifecycleLock { handle })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_identity_hash() -> String {
        format!("{}", uuid::Uuid::new_v4().simple())
    }

    #[test]
    fn acquire_then_drop_releases_cleanly() {
        let id = unique_identity_hash();
        let lock = acquire(&id).unwrap();
        drop(lock);
        // A second acquire after the first is dropped must succeed
        // immediately, proving release actually happened.
        let lock2 = acquire(&id).unwrap();
        drop(lock2);
    }

    #[test]
    fn two_different_identities_never_contend() {
        let id_a = unique_identity_hash();
        let id_b = unique_identity_hash();
        let lock_a = acquire(&id_a).unwrap();
        let lock_b = acquire(&id_b).unwrap(); // must not block on lock_a
        drop(lock_a);
        drop(lock_b);
    }

    #[test]
    fn a_second_acquire_attempt_from_another_thread_on_the_same_identity_while_held_is_busy() {
        // Proves real contention using a second THREAD (a mutex is
        // reentrant for the thread that already owns it, so the
        // meaningful contention test needs a different thread -- the
        // closest in-process proxy for the real cross-process scenario
        // this lock exists for).
        let id = unique_identity_hash();
        let held = acquire(&id).unwrap();
        let id_clone = id.clone();
        let acquired_ok: bool = std::thread::spawn(move || acquire(&id_clone).is_ok()).join().unwrap();
        assert!(!acquired_ok, "a second thread acquiring the same registration's lock while held must be refused as busy");
        drop(held);
    }
}
