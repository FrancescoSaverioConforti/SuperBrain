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

use windows::Win32::Foundation::{CloseHandle, ERROR_FILE_NOT_FOUND, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Security::Authorization::SE_KERNEL_OBJECT;
use windows::Win32::System::Threading::{CreateMutexW, OpenMutexW, ReleaseMutex, SYNCHRONIZATION_SYNCHRONIZE, WaitForSingleObject};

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
///
/// M8.6b: tries [`OpenMutexW`] with only `SYNCHRONIZE` access FIRST —
/// the minimum right actually needed to wait on and release a mutex
/// this process does not own the DACL of establishing. This closes a
/// real defect found during this session's investigation: `CreateMutexW`
/// always requests the full `MUTEX_ALL_ACCESS` when the named object
/// already exists, but this module's own restrictive DACL (below) only
/// ever grants a narrower mask (missing `WRITE_OWNER`) — so a second,
/// independent, same-trusted-user caller could receive ACCESS_DENIED
/// from `CreateMutexW` itself while a first handle to the same mutex
/// was still open, even though that caller never needed anything beyond
/// `SYNCHRONIZE`. `CreateMutexW` (full access, DACL-establishing) is
/// now used ONLY as the fallback for the genuinely-first caller, when
/// the mutex does not exist yet — this is also least-privilege for the
/// common case: nearly every real call is now a non-owning,
/// `SYNCHRONIZE`-only open, never touching the DACL at all. The
/// AppContainer-denial guarantee this lock exists for is unaffected:
/// the DACL itself is unchanged, still grants nothing to any
/// AppContainer SID, and `OpenMutexW` honors that exact same DACL --
/// a disallowed caller is denied regardless of which access mask it
/// requests, including `SYNCHRONIZE` alone (see
/// `appcontainer_child_cannot_open_the_lifecycle_mutex` in
/// `acl_lifecycle`'s own tests, unaffected by this change since it
/// asserts on the DACL's own contents, not on which Win32 call reads
/// it).
pub(crate) fn acquire(identity_hash_full: &str) -> Result<LifecycleLock, SandboxError> {
    let name = mutex_name(identity_hash_full);
    let name_wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();

    // SAFETY: `name_wide` is NUL-terminated and outlives this call.
    let open_result = unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, windows::core::PCWSTR(name_wide.as_ptr())) };
    let handle = match open_result {
        Ok(handle) => handle,
        Err(e) if e.code() == windows::core::HRESULT::from_win32(ERROR_FILE_NOT_FOUND.0) => {
            // The mutex genuinely does not exist yet -- this caller is
            // establishing it for the first time, so it must use
            // CreateMutexW (which requests full access on the new
            // object) and apply the restrictive DACL below.
            // SAFETY: `name_wide` is NUL-terminated and outlives this
            // call; no initial ownership is requested
            // (`binitialowner: false`) so the subsequent
            // WaitForSingleObject below is the real acquisition step,
            // matching the documented CreateMutexW + WaitForSingleObject
            // acquisition pattern.
            let created = unsafe { CreateMutexW(None, false, windows::core::PCWSTR(name_wide.as_ptr())) }.map_err(|e| lock_failed(format!("CreateMutexW failed: {e}")))?;
            if let Err(e) = restrict_mutex_to_current_user_only(created) {
                unsafe {
                    let _ = CloseHandle(created);
                }
                return Err(e);
            }
            created
        }
        Err(e) => return Err(lock_failed(format!("OpenMutexW failed: {e}"))),
    };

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

    /// M8.6b: `a_second_acquire_attempt_from_another_thread_on_the_same_identity_while_held_is_busy`
    /// above only asserts `is_err()`, which is also satisfied by a
    /// completely different, genuinely broken failure mode this
    /// investigation found: while a FIRST handle to a mutex is still
    /// open (even once released/signaled, as long as that first
    /// `LifecycleLock` has not yet been dropped), a SECOND `acquire()`
    /// call for the SAME name, from the SAME trusted user but a
    /// DIFFERENT thread, can fail at the raw `CreateMutexW` call itself
    /// with access denied -- because `CreateMutexW` always requests the
    /// full `MUTEX_ALL_ACCESS` (0x001F0001) when opening an existing
    /// object, but this module's own DACL only grants a narrower mask
    /// (0x00170001, missing `WRITE_OWNER`/0x00080000) -- confirmed by
    /// reading the `windows` crate's own `MUTEX_ALL_ACCESS` constant
    /// against `acl_mutate::restrict_kernel_object_to_current_user_only`'s
    /// mask. Confirmed empirically to depend on handle overlap
    /// specifically: a second acquire AFTER the first handle is fully
    /// dropped succeeds fine (no live handle at CreateMutexW time); a
    /// second acquire while the first handle is still open (whether
    /// that handle currently owns the mutex or has already released
    /// ownership via `ReleaseMutex` but not yet `CloseHandle`) is the
    /// failing case -- exactly the real caller pattern
    /// `append_registry_event`'s own fix exercises (a worker thread
    /// calling `acquire` while this test still holds its own open
    /// handle to the same name). This is a real defect distinct from
    /// legitimate contention: it fires regardless of whether the first
    /// holder still OWNS the mutex, is unrelated to the busy-timeout
    /// path, and would incorrectly surface as "busy" to every caller
    /// today even once the first holder's own critical section has
    /// finished.
    #[test]
    fn a_second_acquire_while_the_first_handle_is_still_open_but_released_does_not_fail_with_access_denied() {
        let id = unique_identity_hash();
        let held = acquire(&id).unwrap();
        // Release ownership (so the second caller is not blocked by
        // real contention) but do NOT drop/close the first handle yet
        // -- this is the overlapping-handle-lifetime shape that
        // triggers the access-denied defect, distinct from the
        // sequential create-then-drop-then-reopen shape, which already
        // works fine.
        unsafe {
            let _ = ReleaseMutex(held.handle);
        }
        let id_clone = id.clone();
        let second_result: Result<(), String> = std::thread::spawn(move || acquire(&id_clone).map(|lock| drop(lock)).map_err(|e| format!("{e}"))).join().unwrap();
        drop(held);
        assert!(second_result.is_ok(), "a second acquire() for the same trusted user, while a first handle to the same mutex is still open (even though released), must not fail with access denied, got {second_result:?}");
    }
}
