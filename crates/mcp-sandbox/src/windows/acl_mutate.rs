//! Handle-based DACL inspection/mutation. The one rule every function
//! here obeys: open a verified handle once, perform every
//! read/merge/write through THAT handle, never re-resolve a path
//! string between verification and mutation (M8.3 design §D's TOCTOU
//! model). Never a full-DACL snapshot/overwrite — every mutation is a
//! selective merge via `GetExplicitEntriesFromAclW`/`SetEntriesInAclW`,
//! preserving every unrelated pre-existing explicit ACE (M8.3 design
//! §A/§15; corrected guarantee in M8.3a §F — this preserves ACEs
//! present in our own read snapshot, it is not a compare-and-swap
//! against a concurrent external editor).
//!
//! `TreeSetNamedSecurityInfoW`/`TreeResetNamedSecurityInfoW` are never
//! called anywhere in this crate — both are name-based and documented
//! to traverse reparse points with no per-node opt-out, which this
//! design's own existing-descendant walk (see `acl_lifecycle`) avoids
//! entirely by self-walking and explicitly skipping any
//! `FILE_ATTRIBUTE_REPARSE_POINT` entry.

use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;

use windows::Win32::Foundation::{ERROR_SUCCESS, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{ACCESS_MODE, EXPLICIT_ACCESS_W, GRANT_ACCESS, GetExplicitEntriesFromAclW, GetSecurityInfo, REVOKE_ACCESS, SE_FILE_OBJECT, SE_OBJECT_TYPE, SetEntriesInAclW, SetSecurityInfo};
use windows::Win32::Security::{ACCESS_ALLOWED_ACE, ACL, ACE_FLAGS, AclSizeInformation, ACL_SIZE_INFORMATION, CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, GetAce, GetAclInformation, OBJECT_INHERIT_ACE, PROTECTED_DACL_SECURITY_INFORMATION, PSID, TOKEN_USER, TokenUser};
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::Security::TOKEN_QUERY;

use crate::SandboxError;

fn acl_failed(reason: String) -> SandboxError {
    SandboxError::Io(format!("ACL operation failed: {reason}"))
}

/// Reads `handle`'s real, current DACL via `GetSecurityInfo`. Returns
/// the owning `PSECURITY_DESCRIPTOR` (must be `LocalFree`'d by the
/// caller) alongside the raw `*mut ACL` pointer into it.
struct OwnedDacl {
    security_descriptor: windows::Win32::Security::PSECURITY_DESCRIPTOR,
    dacl: *mut ACL,
}

impl Drop for OwnedDacl {
    fn drop(&mut self) {
        if !self.security_descriptor.0.is_null() {
            // SAFETY: `security_descriptor.0` was allocated by
            // GetSecurityInfo (documented LocalAlloc-backed) and is
            // owned exclusively by this struct, freed exactly once.
            unsafe {
                let _ = LocalFree(Some(HLOCAL(self.security_descriptor.0)));
            }
        }
    }
}

fn read_dacl(handle: HANDLE) -> Result<OwnedDacl, SandboxError> {
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut security_descriptor = windows::Win32::Security::PSECURITY_DESCRIPTOR::default();
    // SAFETY: `handle` is a valid, currently-open handle for the
    // duration of this call; `dacl`/`security_descriptor` receive
    // OS-allocated output on success.
    let err = unsafe { GetSecurityInfo(handle, SE_FILE_OBJECT, DACL_SECURITY_INFORMATION, None, None, Some(&mut dacl), None, Some(&mut security_descriptor)) };
    if err != ERROR_SUCCESS {
        return Err(acl_failed(format!("GetSecurityInfo failed: {err:?}")));
    }
    Ok(OwnedDacl { security_descriptor, dacl })
}

/// One trustee-identified entry currently present in a DACL, as
/// returned by [`explicit_entries`] — `sid_bytes` is an owned copy (the
/// underlying `GetExplicitEntriesFromAclW` buffer is freed before this
/// function returns), never a borrowed pointer into freed memory.
pub(crate) struct ExplicitEntry {
    #[allow(dead_code)] // part of the real explicit-entry shape this type models; not currently read outside this module's own tests, but kept for parity with what GetExplicitEntriesFromAclW actually returns
    pub(crate) access_permissions: u32,
    #[allow(dead_code)]
    pub(crate) access_mode: i32,
    #[allow(dead_code)]
    pub(crate) inheritance: u32,
    pub(crate) sid_bytes: Vec<u8>,
}

fn sid_byte_len(sid: PSID) -> usize {
    // SAFETY: `sid` is assumed to be a valid SID pointer for the
    // duration of this call (GetLengthSid has no failure return value
    // other than 0, which only happens for a malformed SID).
    unsafe { windows::Win32::Security::GetLengthSid(sid) as usize }
}

/// Converts the current DACL's explicit entries into an owned Rust
/// `Vec`, copying each trustee SID's bytes out before the native buffer
/// is freed.
fn explicit_entries(dacl: *mut ACL) -> Result<Vec<ExplicitEntry>, SandboxError> {
    let mut count: u32 = 0;
    let mut entries_ptr: *mut EXPLICIT_ACCESS_W = std::ptr::null_mut();
    // SAFETY: `dacl` is a valid ACL pointer owned by the caller's
    // `OwnedDacl` for the duration of this call; on success,
    // `entries_ptr` receives an OS-allocated array of `count` entries.
    let err = unsafe { GetExplicitEntriesFromAclW(dacl, &mut count, &mut entries_ptr) };
    if err != ERROR_SUCCESS {
        return Err(acl_failed(format!("GetExplicitEntriesFromAclW failed: {err:?}")));
    }
    let mut out = Vec::with_capacity(count as usize);
    if !entries_ptr.is_null() && count > 0 {
        // SAFETY: `entries_ptr` points at `count` valid
        // `EXPLICIT_ACCESS_W` entries, allocated by the call above.
        let slice = unsafe { std::slice::from_raw_parts(entries_ptr, count as usize) };
        for entry in slice {
            if entry.Trustee.TrusteeForm.0 != 0 {
                // TRUSTEE_IS_SID == 0; skip any entry whose trustee is
                // not SID-form (e.g. a name-form trustee this crate
                // never installs itself, but may pre-exist from another
                // actor) -- we only need to identify/merge SID-form
                // entries, and a non-SID entry is preserved as-is by
                // simply not touching it (see `merge_and_apply` below,
                // which rebuilds the full entry list including
                // untouched ones).
                out.push(ExplicitEntry { access_permissions: entry.grfAccessPermissions, access_mode: entry.grfAccessMode.0, inheritance: entry.grfInheritance.0, sid_bytes: Vec::new() });
                continue;
            }
            let sid = PSID(entry.Trustee.ptstrName.0 as *mut _);
            let len = sid_byte_len(sid);
            // SAFETY: `sid` points at `len` valid bytes for a
            // well-formed SID, owned by the entries buffer being read
            // here (still valid, not yet freed).
            let bytes = if len > 0 { unsafe { std::slice::from_raw_parts(sid.0 as *const u8, len).to_vec() } } else { Vec::new() };
            out.push(ExplicitEntry { access_permissions: entry.grfAccessPermissions, access_mode: entry.grfAccessMode.0, inheritance: entry.grfInheritance.0, sid_bytes: bytes });
        }
        // SAFETY: `entries_ptr` was allocated by GetExplicitEntriesFromAclW
        // (documented LocalAlloc-backed) and is freed here exactly once,
        // after every entry's SID bytes have been copied out above.
        unsafe {
            let _ = LocalFree(Some(HLOCAL(entries_ptr as *mut _)));
        }
    }
    Ok(out)
}

/// One ACE as seen by walking the raw ACL directly (`GetAclInformation`
/// plus `GetAce`), as opposed to [`explicit_entries`]'s own
/// `GetExplicitEntriesFromAclW`-based view. The two views are NOT
/// equivalent. `GetExplicitEntriesFromAclW` returns only genuinely
/// explicit entries at the object itself and (empirically confirmed by
/// this module's own development) omits an ACE that reached the object
/// purely through NTFS inheritance from a parent directory's
/// inheritable ACE, exactly the case this crate needs to verify for a
/// future child created after a grant (M8.3 design §13's "future
/// children" acceptance requirement). This raw walk sees every ACE
/// physically present on the object, explicit or inherited, which is
/// what every READ/VERIFY path in this crate needs; `explicit_entries`
/// remains the correct, necessary view for the MERGE/WRITE path (so an
/// inherited ACE from a parent is never mistaken for one this crate
/// itself must preserve-and-rewrite at this object's own level).
struct RawAce {
    mask: u32,
    flags: u8,
    sid_bytes: Vec<u8>,
}

fn walk_raw_aces(dacl: *mut ACL) -> Result<Vec<RawAce>, SandboxError> {
    let mut size_info = ACL_SIZE_INFORMATION::default();
    // SAFETY: `dacl` is a valid ACL pointer for the duration of this
    // call; `size_info` receives a fully-initialized struct on success.
    unsafe { GetAclInformation(dacl, &mut size_info as *mut _ as *mut _, std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32, AclSizeInformation) }.map_err(|e| acl_failed(format!("GetAclInformation failed: {e}")))?;

    let mut out = Vec::with_capacity(size_info.AceCount as usize);
    for i in 0..size_info.AceCount {
        let mut ace_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
        // SAFETY: `dacl` is valid for the duration of this call; `i` is
        // within `0..AceCount` per the sizing call above; on success
        // `ace_ptr` points INTO `dacl`'s own backing memory (not a
        // separately-allocated buffer -- never freed by this function).
        unsafe { GetAce(dacl, i, &mut ace_ptr) }.map_err(|e| acl_failed(format!("GetAce({i}) failed: {e}")))?;
        // SAFETY: every ACE type this crate ever installs or expects to
        // read back (ACCESS_ALLOWED_ACE, including its inherited
        // copies) shares the same leading `Header`/`Mask`/`SidStart`
        // layout; `ace_ptr` is valid for the duration of this read.
        let header = unsafe { &*(ace_ptr as *const windows::Win32::Security::ACE_HEADER) };
        let allowed = unsafe { &*(ace_ptr as *const ACCESS_ALLOWED_ACE) };
        let sid_ptr = unsafe { (ace_ptr as *const u8).add(std::mem::offset_of!(ACCESS_ALLOWED_ACE, SidStart)) };
        let sid = PSID(sid_ptr as *mut _);
        let len = sid_byte_len(sid);
        // SAFETY: `sid_ptr` points at `len` valid bytes for a
        // well-formed SID, within `dacl`'s own backing memory, valid
        // for the duration of this read.
        let sid_bytes = if len > 0 { unsafe { std::slice::from_raw_parts(sid_ptr, len).to_vec() } } else { Vec::new() };
        out.push(RawAce { mask: allowed.Mask, flags: header.AceFlags, sid_bytes });
    }
    Ok(out)
}

/// Whether `dacl` contains an ACE (explicit OR inherited — see
/// [`walk_raw_aces`]'s own doc comment for why this distinction
/// matters) whose trustee SID exactly equals `sid_bytes`, with exactly
/// `expected_mask` granted and the given inheritance flags — the one
/// correctness check every grant apply/removal verification step in
/// `acl_lifecycle` performs. Trustee identification is always by SID
/// equality, never by ACE index/position (M8.3 design §3). The
/// inherited-ACE case carries an additional `INHERITED_ACE` (0x10) flag
/// bit the direct/explicit case does not — masked out of the
/// inheritance comparison here since that bit reflects HOW the ACE
/// arrived, not WHAT it grants, and `expected_inheritance` is always
/// expressed as the propagation flags this crate itself requested
/// (`OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE`), not as "inherited or
/// not."
pub(crate) fn dacl_has_exact_grant_ace(handle: HANDLE, sid_bytes: &[u8], expected_mask: u32, expected_inheritance: u32) -> Result<bool, SandboxError> {
    const INHERITED_ACE_FLAG: u8 = 0x10;
    let owned = read_dacl(handle)?;
    let aces = walk_raw_aces(owned.dacl)?;
    for ace in &aces {
        if ace.sid_bytes == sid_bytes {
            let flags_without_inherited_marker = ace.flags & !INHERITED_ACE_FLAG;
            return Ok(ace.mask == expected_mask && flags_without_inherited_marker as u32 == expected_inheritance);
        }
    }
    Ok(false)
}

/// Whether `dacl` contains ANY ACE (explicit or inherited) for
/// `sid_bytes`, regardless of mask/inheritance — used by removal-
/// verification (we want to know the trustee is gone entirely, not
/// merely that one particular mask is absent) and by the future-child-
/// inheritance acceptance test.
pub(crate) fn dacl_has_any_ace_for_sid(handle: HANDLE, sid_bytes: &[u8]) -> Result<bool, SandboxError> {
    let owned = read_dacl(handle)?;
    let aces = walk_raw_aces(owned.dacl)?;
    Ok(aces.iter().any(|a| a.sid_bytes == sid_bytes))
}

/// Same check as [`dacl_has_any_ace_for_sid`], but against an already-
/// obtained raw `*mut ACL` pointer (e.g. from `GetNamedSecurityInfoW`
/// on a kernel object, which returns the ACL pointer directly rather
/// than via a handle-based `GetSecurityInfo` call) — used only by the
/// lifecycle-mutex DACL verification test (`acl_lifecycle`'s own
/// `appcontainer_child_cannot_open_the_lifecycle_mutex`), which must
/// check a NAMED kernel object's DACL rather than a filesystem
/// handle's; no production code path needs this today.
#[allow(dead_code)] // used only by acl_lifecycle's own #[cfg(test)] mutex-DACL verification test
pub(crate) fn dacl_has_any_ace_for_sid_on_acl_ptr(dacl: *mut ACL, sid_bytes: &[u8]) -> Result<bool, SandboxError> {
    let aces = walk_raw_aces(dacl)?;
    Ok(aces.iter().any(|a| a.sid_bytes == sid_bytes))
}

/// Installs (or replaces, if one already exists for this exact trustee)
/// a single `GRANT_ACCESS` ACE for `sid_bytes` with `mask`/`inheritance`,
/// preserving every other explicit entry already present in the DACL
/// read at the start of this call. Never a full-DACL snapshot/overwrite:
/// `SetEntriesInAclW`'s own documented behavior is to merge the new
/// entry list against the `oldacl` passed to it, entry-by-entry, by
/// trustee -- this function supplies exactly one new entry (ours) and
/// the existing ACL as `oldacl`, letting `SetEntriesInAclW` itself
/// perform the merge/preservation.
pub(crate) fn apply_grant_ace(handle: HANDLE, sid: PSID, mask: u32, inheritance: u32) -> Result<(), SandboxError> {
    let owned = read_dacl(handle)?;

    let mut new_entry = EXPLICIT_ACCESS_W { grfAccessPermissions: mask, grfAccessMode: ACCESS_MODE(GRANT_ACCESS.0), grfInheritance: ACE_FLAGS(inheritance), ..Default::default() };
    new_entry.Trustee.TrusteeForm = windows::Win32::Security::Authorization::TRUSTEE_IS_SID;
    new_entry.Trustee.TrusteeType = windows::Win32::Security::Authorization::TRUSTEE_IS_UNKNOWN;
    new_entry.Trustee.ptstrName = windows::core::PWSTR(sid.0 as *mut u16);

    let mut new_acl: *mut ACL = std::ptr::null_mut();
    // SAFETY: `new_entry` is fully initialized and borrowed only for
    // this call; `owned.dacl` is a valid ACL pointer for the duration of
    // this call; `new_acl` receives an OS-allocated ACL on success.
    let err = unsafe { SetEntriesInAclW(Some(std::slice::from_ref(&new_entry)), Some(owned.dacl), &mut new_acl) };
    if err != ERROR_SUCCESS {
        return Err(acl_failed(format!("SetEntriesInAclW (apply) failed: {err:?}")));
    }

    // SAFETY: `handle` is valid for this call's duration; `new_acl` was
    // just allocated above and is a valid ACL for this call.
    let set_err = unsafe { SetSecurityInfo(handle, SE_FILE_OBJECT, DACL_SECURITY_INFORMATION, None, None, Some(new_acl as *const _), None) };
    // SAFETY: `new_acl` was allocated by SetEntriesInAclW (documented
    // LocalAlloc-backed) and is freed here exactly once, after
    // SetSecurityInfo has consumed (copied) its contents.
    unsafe {
        let _ = LocalFree(Some(HLOCAL(new_acl as *mut _)));
    }
    if set_err != ERROR_SUCCESS {
        return Err(acl_failed(format!("SetSecurityInfo (apply) failed: {set_err:?}")));
    }
    Ok(())
}

/// Removes every explicit ACE whose trustee SID exactly equals
/// `sid_bytes`, preserving every other explicit entry. Never a
/// full-DACL replacement -- the entries list minus the matching one(s)
/// is rebuilt and passed to `SetEntriesInAclW` as the new entry set
/// against the current ACL as `oldacl`.
pub(crate) fn remove_ace_for_sid(handle: HANDLE, sid_bytes: &[u8]) -> Result<(), SandboxError> {
    let owned = read_dacl(handle)?;
    let entries = explicit_entries(owned.dacl)?;

    // SetEntriesInAclW with an entry whose access mode is REVOKE_ACCESS
    // for a trustee is how removal is actually expressed: it strips any
    // existing entry for that trustee from `oldacl` while leaving every
    // other trustee's entries untouched.

    // Locate our own SID among the existing entries only to confirm
    // there is something to revoke (REVOKE_ACCESS against a trustee
    // with no existing entry is a documented no-op, not an error, but
    // we still only proceed when we have the matching bytes to build
    // the TRUSTEE_W for).
    let existing = entries.iter().find(|e| e.sid_bytes == sid_bytes);
    if existing.is_none() {
        // Nothing to remove; treat as success (idempotent).
        return Ok(());
    }

    let mut sid_copy = sid_bytes.to_vec();
    let mut revoke_entry = EXPLICIT_ACCESS_W { grfAccessPermissions: 0, grfAccessMode: REVOKE_ACCESS, grfInheritance: ACE_FLAGS(0), ..Default::default() };
    revoke_entry.Trustee.TrusteeForm = windows::Win32::Security::Authorization::TRUSTEE_IS_SID;
    revoke_entry.Trustee.TrusteeType = windows::Win32::Security::Authorization::TRUSTEE_IS_UNKNOWN;
    revoke_entry.Trustee.ptstrName = windows::core::PWSTR(sid_copy.as_mut_ptr() as *mut u16);

    let mut new_acl: *mut ACL = std::ptr::null_mut();
    // SAFETY: `revoke_entry` borrows `sid_copy`, kept alive for this
    // call's duration; `owned.dacl` is valid for this call.
    let err = unsafe { SetEntriesInAclW(Some(std::slice::from_ref(&revoke_entry)), Some(owned.dacl), &mut new_acl) };
    if err != ERROR_SUCCESS {
        return Err(acl_failed(format!("SetEntriesInAclW (revoke) failed: {err:?}")));
    }

    // SAFETY: `handle` valid for this call; `new_acl` just allocated.
    let set_err = unsafe { SetSecurityInfo(handle, SE_FILE_OBJECT, DACL_SECURITY_INFORMATION, None, None, Some(new_acl as *const _), None) };
    // SAFETY: freed exactly once, after SetSecurityInfo consumed it.
    unsafe {
        let _ = LocalFree(Some(HLOCAL(new_acl as *mut _)));
    }
    if set_err != ERROR_SUCCESS {
        return Err(acl_failed(format!("SetSecurityInfo (revoke) failed: {set_err:?}")));
    }
    Ok(())
}

/// Returns the current process's own user SID bytes, via
/// `OpenProcessToken`/`GetTokenInformation(TokenUser)` — used only to
/// build the restrictive journal-root ACE (`restrict_directory_to_current_user_only`).
fn current_user_sid_bytes() -> Result<Vec<u8>, SandboxError> {
    let mut token = HANDLE::default();
    // SAFETY: `GetCurrentProcess()` is always a valid pseudo-handle;
    // `token` receives a real handle on success, closed below.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.map_err(|e| acl_failed(format!("OpenProcessToken failed: {e}")))?;

    let mut needed: u32 = 0;
    // SAFETY: sizing call, documented to fail with ERROR_INSUFFICIENT_BUFFER
    // while writing the required size to `needed`.
    let _ = unsafe { get_token_information_sized(token, &mut needed) };
    if needed == 0 {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(token);
        }
        return Err(acl_failed("GetTokenInformation(TokenUser) sizing call returned 0".to_string()));
    }
    let mut buf = vec![0u8; needed as usize];
    // SAFETY: `buf` is sized to exactly `needed` bytes, per the sizing
    // call above; `token` is a valid, open handle.
    let result = unsafe { windows::Win32::Security::GetTokenInformation(token, TokenUser, Some(buf.as_mut_ptr() as *mut _), needed, &mut needed) };
    unsafe {
        let _ = windows::Win32::Foundation::CloseHandle(token);
    }
    result.map_err(|e| acl_failed(format!("GetTokenInformation(TokenUser) failed: {e}")))?;

    // SAFETY: `buf` holds a fully-initialized TOKEN_USER struct per the
    // successful call above; its `User.Sid` points within/alongside
    // this same buffer (Win32's own documented variable-length layout).
    let token_user = unsafe { &*(buf.as_ptr() as *const TOKEN_USER) };
    let sid = token_user.User.Sid;
    let len = sid_byte_len(sid);
    // SAFETY: `sid` points at `len` valid bytes within `buf`'s own
    // allocation, still alive here.
    let sid_bytes = unsafe { std::slice::from_raw_parts(sid.0 as *const u8, len).to_vec() };
    Ok(sid_bytes)
}

unsafe fn get_token_information_sized(token: HANDLE, needed: *mut u32) -> windows::core::Result<()> {
    // SAFETY: delegated to the real GetTokenInformation sizing-call
    // convention (None buffer, 0 length, OS writes required size to
    // `needed` and returns an error -- documented pattern, mirrored
    // from attribute_list.rs's own InitializeProcThreadAttributeList
    // sizing-call use).
    unsafe { windows::Win32::Security::GetTokenInformation(token, TokenUser, None, 0, needed) }
}

/// Creates (if absent) and restricts `dir` to the current trusted
/// process's own user SID only — `FILE_ACCESS_RIGHTS`'s full-control
/// equivalent for the owning user, no AppContainer SID anywhere in the
/// resulting DACL, and `PROTECTED_DACL_SECURITY_INFORMATION` to stop
/// this directory from inheriting any broader ACE from its own parent
/// (e.g. `%LOCALAPPDATA%` itself, which is already user-restricted on a
/// normal Windows profile, but this makes the restriction explicit and
/// independent of that assumption).
pub(crate) fn restrict_directory_to_current_user_only(dir: &Path) -> Result<(), SandboxError> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    opts.access_mode(READ_CONTROL_AND_WRITE_DAC);
    opts.custom_flags((FILE_FLAG_BACKUP_SEMANTICS.0) | (FILE_FLAG_OPEN_REPARSE_POINT.0));
    let handle_owner = opts.open(dir).map_err(|e| acl_failed(format!("failed to open journal root {dir:?}: {e}")))?;
    let handle = HANDLE(handle_owner.as_raw_handle());

    const FULL_CONTROL_FOR_OWNER: u32 = 0x001F_01FF; // FILE_ALL_ACCESS -- the owning trusted user's own directory, not an AppContainer-reachable one
    const INHERITABLE: u32 = OBJECT_INHERIT_ACE.0 | CONTAINER_INHERIT_ACE.0;
    restrict_object_to_current_user_only(handle, SE_FILE_OBJECT, FULL_CONTROL_FOR_OWNER, INHERITABLE)
}

/// Restricts a kernel object's (e.g. a named mutex) DACL to the current
/// trusted user's own SID only — same mechanism as
/// [`restrict_directory_to_current_user_only`], generalized over
/// `SE_OBJECT_TYPE` and with no inheritance flags (kernel objects have
/// no child-object concept).
pub(crate) fn restrict_kernel_object_to_current_user_only(handle: HANDLE, object_type: SE_OBJECT_TYPE) -> Result<(), SandboxError> {
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const MUTEX_ALL_ACCESS: u32 = READ_CONTROL_BIT | WRITE_DAC_BIT | SYNCHRONIZE | 0x0001_0001; // STANDARD_RIGHTS_REQUIRED-ish + MUTANT_QUERY_STATE(1) -- full control for the owning trusted user over this one lock object
    restrict_object_to_current_user_only(handle, object_type, MUTEX_ALL_ACCESS, 0)
}

const READ_CONTROL_BIT: u32 = 0x0002_0000;
pub(crate) const WRITE_DAC_BIT: u32 = 0x0004_0000;

fn restrict_object_to_current_user_only(handle: HANDLE, object_type: SE_OBJECT_TYPE, mask: u32, inheritance: u32) -> Result<(), SandboxError> {
    let sid_bytes = current_user_sid_bytes()?;
    let mut sid_copy = sid_bytes.clone();
    let sid = PSID(sid_copy.as_mut_ptr() as *mut _);

    let mut entry = EXPLICIT_ACCESS_W { grfAccessPermissions: mask, grfAccessMode: ACCESS_MODE(GRANT_ACCESS.0), grfInheritance: ACE_FLAGS(inheritance), ..Default::default() };
    entry.Trustee.TrusteeForm = windows::Win32::Security::Authorization::TRUSTEE_IS_SID;
    entry.Trustee.TrusteeType = windows::Win32::Security::Authorization::TRUSTEE_IS_UNKNOWN;
    entry.Trustee.ptstrName = windows::core::PWSTR(sid.0 as *mut u16);

    let mut new_acl: *mut ACL = std::ptr::null_mut();
    // SAFETY: `entry` borrows `sid_copy`, alive for this call; no old
    // ACL is passed (`None`) -- this constructs a fresh, minimal ACL
    // containing exactly this one entry, which is the intended behavior
    // specifically for trusted-root/trusted-lock establishment (the
    // ONLY places in this crate a full new ACL, rather than a merge
    // against an existing one, is constructed — because the object is
    // being newly established as exclusively trusted-user-owned, not
    // because this module ever discards an existing grant scope's DACL
    // elsewhere).
    let err = unsafe { SetEntriesInAclW(Some(std::slice::from_ref(&entry)), None, &mut new_acl) };
    if err != ERROR_SUCCESS {
        return Err(acl_failed(format!("SetEntriesInAclW (trusted-only restriction) failed: {err:?}")));
    }

    // SAFETY: `handle` valid for this call; `new_acl` just allocated.
    // PROTECTED_DACL_SECURITY_INFORMATION stops inheritance from a
    // parent object from re-widening this DACL (meaningful for a
    // filesystem directory; a harmless no-op flag for a kernel object
    // with no parent-inheritance concept).
    let set_err = unsafe { SetSecurityInfo(handle, object_type, DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION, None, None, Some(new_acl as *const _), None) };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(new_acl as *mut _)));
    }
    if set_err != ERROR_SUCCESS {
        return Err(acl_failed(format!("SetSecurityInfo (trusted-only restriction) failed: {set_err:?}")));
    }
    Ok(())
}

/// Opens `path` at the final component without following a reparse
/// point, matching `identity::verify_file_identity`/`verify_working_directory`'s
/// own discipline -- the same one-handle-per-operation TOCTOU model
/// this whole module is built on. Returns the open file/dir alongside
/// whether it is a directory and whether it has more than one hard
/// link (files only; always `false` for directories, matching
/// `identity.rs`'s own documented reasoning that hard-link count is not
/// a meaningful concept for a directory entry).
pub(crate) struct OpenedEntry {
    pub(crate) file: std::fs::File,
    pub(crate) is_directory: bool,
    pub(crate) is_reparse_point: bool,
    pub(crate) hard_link_count: u32,
}

/// `READ_CONTROL | WRITE_DAC` on top of ordinary `GENERIC_READ` — the
/// access mask every handle used for `GetSecurityInfo`/`SetSecurityInfo`
/// in this module needs (`std::fs::OpenOptions::read(true)` alone only
/// requests `GENERIC_READ`, which omits `WRITE_DAC` and is why
/// `SetSecurityInfo` fails with `ERROR_ACCESS_DENIED` without this).
const READ_CONTROL_AND_WRITE_DAC: u32 = 0x8000_0000 /* GENERIC_READ */ | 0x0002_0000 /* READ_CONTROL */ | 0x0004_0000 /* WRITE_DAC */;

pub(crate) fn open_entry_no_follow(path: &Path) -> Result<OpenedEntry, SandboxError> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    opts.access_mode(READ_CONTROL_AND_WRITE_DAC);
    opts.custom_flags((FILE_FLAG_BACKUP_SEMANTICS.0) | (FILE_FLAG_OPEN_REPARSE_POINT.0));
    let file = opts.open(path).map_err(|e| acl_failed(format!("failed to open {path:?}: {e}")))?;
    let raw_handle = HANDLE(file.as_raw_handle());
    let mut info = windows::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `raw_handle` is valid and owned by `file` for at least
    // the duration of this call.
    unsafe {
        windows::Win32::Storage::FileSystem::GetFileInformationByHandle(raw_handle, &mut info).map_err(|e| acl_failed(format!("GetFileInformationByHandle failed: {e}")))?;
    }
    let is_reparse_point = (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0;
    let is_directory = (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
    Ok(OpenedEntry { file, is_directory, is_reparse_point, hard_link_count: info.nNumberOfLinks })
}

#[allow(dead_code)] // referenced by acl_lifecycle's own descendant walk once implemented; kept here so acl_mutate's own tests can exercise it independently first
pub(crate) fn raw_handle_of(entry: &OpenedEntry) -> HANDLE {
    HANDLE(entry.file.as_raw_handle())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_test_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("mcp-sandbox-aclmutate-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn test_sid_bytes() -> Vec<u8> {
        // A real, well-known SID (Everyone, S-1-1-0) used purely as a
        // distinguishable trustee for these unit tests -- not an
        // AppContainer SID (those are exercised in acl_lifecycle's own
        // real-AppContainer integration tests).
        use windows::Win32::Security::{CreateWellKnownSid, WinWorldSid};
        let mut buf = vec![0u8; 64];
        let mut size = buf.len() as u32;
        let sid = PSID(buf.as_mut_ptr() as *mut _);
        unsafe { CreateWellKnownSid(WinWorldSid, None, Some(sid), &mut size) }.unwrap();
        buf.truncate(size as usize);
        buf
    }

    #[test]
    fn apply_then_read_back_exact_grant_ace() {
        let dir = unique_test_dir();
        let opened = open_entry_no_follow(&dir).unwrap();
        let handle = raw_handle_of(&opened);
        let sid_bytes = test_sid_bytes();
        let mut sid_copy = sid_bytes.clone();
        let sid = PSID(sid_copy.as_mut_ptr() as *mut _);

        apply_grant_ace(handle, sid, acl_rights_read_only_mask(), 0).unwrap();
        let has = dacl_has_exact_grant_ace(handle, &sid_bytes, acl_rights_read_only_mask(), 0).unwrap();
        assert!(has, "the exact installed ACE must be found on re-read");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_ace_for_sid_removes_only_the_matching_trustee() {
        let dir = unique_test_dir();
        let opened = open_entry_no_follow(&dir).unwrap();
        let handle = raw_handle_of(&opened);
        let sid_bytes = test_sid_bytes();
        let mut sid_copy = sid_bytes.clone();
        let sid = PSID(sid_copy.as_mut_ptr() as *mut _);

        apply_grant_ace(handle, sid, acl_rights_read_only_mask(), 0).unwrap();
        assert!(dacl_has_any_ace_for_sid(handle, &sid_bytes).unwrap());

        remove_ace_for_sid(handle, &sid_bytes).unwrap();
        assert!(!dacl_has_any_ace_for_sid(handle, &sid_bytes).unwrap(), "ACE must be gone after removal");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_ace_for_sid_is_idempotent_when_nothing_to_remove() {
        let dir = unique_test_dir();
        let opened = open_entry_no_follow(&dir).unwrap();
        let handle = raw_handle_of(&opened);
        let sid_bytes = test_sid_bytes();
        let result = remove_ace_for_sid(handle, &sid_bytes);
        assert!(result.is_ok(), "removing a non-existent ACE must be a no-op success, not an error");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unrelated_ace_present_before_grant_survives_apply_and_remove() {
        // M8.3a §F's corrected guarantee: a pre-existing unrelated ACE,
        // present in the DACL snapshot at the START of our own
        // operation, must survive both our apply and our later removal
        // of our OWN trustee's ACE.
        let dir = unique_test_dir();
        let opened = open_entry_no_follow(&dir).unwrap();
        let handle = raw_handle_of(&opened);

        // Install an "unrelated" ACE first (simulating a pre-existing
        // grant from some other actor), using a different well-known
        // SID (Authenticated Users, S-1-5-11) so it's distinguishable
        // from the "our own" SID used below.
        use windows::Win32::Security::{CreateWellKnownSid, WinAuthenticatedUserSid};
        let mut unrelated_buf = vec![0u8; 64];
        let mut unrelated_size = unrelated_buf.len() as u32;
        let unrelated_sid_ptr = PSID(unrelated_buf.as_mut_ptr() as *mut _);
        unsafe { CreateWellKnownSid(WinAuthenticatedUserSid, None, Some(unrelated_sid_ptr), &mut unrelated_size) }.unwrap();
        unrelated_buf.truncate(unrelated_size as usize);
        let unrelated_sid_bytes = unrelated_buf.clone();
        apply_grant_ace(handle, PSID(unrelated_buf.as_mut_ptr() as *mut _), acl_rights_read_only_mask(), 0).unwrap();

        // Now perform our own grant+removal cycle for a different SID.
        let our_sid_bytes = test_sid_bytes();
        let mut our_sid_copy = our_sid_bytes.clone();
        let our_sid = PSID(our_sid_copy.as_mut_ptr() as *mut _);
        apply_grant_ace(handle, our_sid, acl_rights_read_write_mask(), 0).unwrap();
        assert!(dacl_has_any_ace_for_sid(handle, &unrelated_sid_bytes).unwrap(), "unrelated ACE must survive our own apply");

        remove_ace_for_sid(handle, &our_sid_bytes).unwrap();
        assert!(dacl_has_any_ace_for_sid(handle, &unrelated_sid_bytes).unwrap(), "unrelated ACE must survive our own removal");
        assert!(!dacl_has_any_ace_for_sid(handle, &our_sid_bytes).unwrap(), "our own ACE must be gone");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_entry_no_follow_detects_directory_vs_file() {
        let dir = unique_test_dir();
        let file_path = dir.join("f.txt");
        std::fs::write(&file_path, b"x").unwrap();

        let dir_entry = open_entry_no_follow(&dir).unwrap();
        assert!(dir_entry.is_directory);
        assert!(!dir_entry.is_reparse_point);

        let file_entry = open_entry_no_follow(&file_path).unwrap();
        assert!(!file_entry.is_directory);
        assert_eq!(file_entry.hard_link_count, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_entry_no_follow_detects_multiple_hard_links() {
        let dir = unique_test_dir();
        let real = dir.join("real.txt");
        std::fs::write(&real, b"x").unwrap();
        let alias = dir.join("alias.txt");
        std::fs::hard_link(&real, &alias).unwrap();

        let entry = open_entry_no_follow(&alias).unwrap();
        assert_eq!(entry.hard_link_count, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_entry_no_follow_detects_reparse_point_without_following_it() {
        let parent = unique_test_dir();
        let real_dir = parent.join("real");
        std::fs::create_dir(&real_dir).unwrap();
        let link_dir = parent.join("link");
        match std::os::windows::fs::symlink_dir(&real_dir, &link_dir) {
            Ok(()) => {
                let entry = open_entry_no_follow(&link_dir).unwrap();
                assert!(entry.is_reparse_point, "must detect the reparse point at the link itself, not follow through to the real target");
            }
            Err(e) => {
                eprintln!("skipping reparse test: could not create directory symlink in this environment (needs admin/dev-mode): {e}");
            }
        }
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[test]
    fn current_user_sid_bytes_resolves_to_a_nonempty_sid() {
        let bytes = current_user_sid_bytes().expect("should resolve the current process's own user SID");
        assert!(!bytes.is_empty());
    }

    #[test]
    fn restrict_directory_to_current_user_only_leaves_only_one_explicit_trustee() {
        let dir = unique_test_dir();
        restrict_directory_to_current_user_only(&dir).unwrap();
        let opened = open_entry_no_follow(&dir).unwrap();
        let handle = raw_handle_of(&opened);
        let owned = read_dacl(handle).unwrap();
        let entries = explicit_entries(owned.dacl).unwrap();
        assert_eq!(entries.len(), 1, "the trusted root directory must carry exactly one explicit trustee (the current user) after restriction, got {} entries", entries.len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dacl_has_any_ace_for_sid_detects_a_purely_inherited_ace_on_a_new_child() {
        // Regression test for a real bug found during M8.3 development:
        // GetExplicitEntriesFromAclW (used by `explicit_entries`, the
        // correct view for the MERGE/WRITE path) returns ZERO entries
        // for an object whose only ACE for a trustee arrived purely
        // through NTFS inheritance -- confirmed empirically via icacls
        // alongside this exact scenario. dacl_has_any_ace_for_sid/
        // dacl_has_exact_grant_ace must use the raw ACE walk
        // (`walk_raw_aces`) instead, which sees inherited ACEs too.
        let dir = unique_test_dir();
        let sid_bytes = test_sid_bytes();
        let mut sid_copy = sid_bytes.clone();
        let sid = PSID(sid_copy.as_mut_ptr() as *mut _);

        let opened_root = open_entry_no_follow(&dir).unwrap();
        let root_handle = raw_handle_of(&opened_root);
        apply_grant_ace(root_handle, sid, acl_rights_read_only_mask(), 0x1 | 0x2).unwrap();

        let child_path = dir.join("child.txt");
        std::fs::write(&child_path, b"x").unwrap();
        let opened_child = open_entry_no_follow(&child_path).unwrap();
        let child_handle = raw_handle_of(&opened_child);

        // The explicit-entries view (correctly) sees nothing new here --
        // this documents that distinction rather than silently relying
        // on it.
        let owned_child_dacl = read_dacl(child_handle).unwrap();
        let explicit_view = explicit_entries(owned_child_dacl.dacl).unwrap();
        assert!(explicit_view.iter().all(|e| e.sid_bytes != sid_bytes), "GetExplicitEntriesFromAclW is expected to NOT show a purely-inherited ACE");

        let has = dacl_has_any_ace_for_sid(child_handle, &sid_bytes).unwrap();
        assert!(has, "dacl_has_any_ace_for_sid must detect the inherited ACE on the new child via the raw ACE walk");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dacl_has_exact_grant_ace_matches_an_inherited_ace_ignoring_the_inherited_marker_bit() {
        let dir = unique_test_dir();
        let sid_bytes = test_sid_bytes();
        let mut sid_copy = sid_bytes.clone();
        let sid = PSID(sid_copy.as_mut_ptr() as *mut _);

        let opened_root = open_entry_no_follow(&dir).unwrap();
        let root_handle = raw_handle_of(&opened_root);
        apply_grant_ace(root_handle, sid, acl_rights_read_only_mask(), 0x1 | 0x2).unwrap();

        let child_path = dir.join("child.txt");
        std::fs::write(&child_path, b"x").unwrap();
        let opened_child = open_entry_no_follow(&child_path).unwrap();
        let child_handle = raw_handle_of(&opened_child);

        // On a FILE (not a directory), NTFS strips the propagation bits
        // (OBJECT_INHERIT_ACE/CONTAINER_INHERIT_ACE) from the inherited
        // copy -- there is nothing further for a file to propagate to
        // -- so the inherited ACE's own flags end up as just
        // INHERITED_ACE (0x10) alone, not 0x10|0x3. This test
        // documents that real, observed behavior directly via the raw
        // walk, rather than asserting a flag combination that does not
        // actually occur on a file.
        let owned_child_dacl = read_dacl(child_handle).unwrap();
        let raw = walk_raw_aces(owned_child_dacl.dacl).unwrap();
        let inherited = raw.iter().find(|a| a.sid_bytes == sid_bytes).expect("the inherited ACE must be present in the raw walk");
        assert_eq!(inherited.flags, 0x10, "an inherited ACE on a FILE is expected to carry only the INHERITED_ACE marker, with propagation bits stripped by NTFS");

        let has_exact = dacl_has_exact_grant_ace(child_handle, &sid_bytes, acl_rights_read_only_mask(), 0).unwrap();
        assert!(has_exact, "matching against inheritance=0 (propagation bits stripped on a file) once the INHERITED_ACE marker bit is disregarded");

        let _ = std::fs::remove_dir_all(&dir);
    }

    // Test-only re-exports to avoid a circular test-time dependency on
    // `acl_rights` inside this module's own unit tests, while still
    // pinning the exact real values these tests exercise against.
    fn acl_rights_read_only_mask() -> u32 {
        crate::windows::acl_rights::READ_ONLY_MASK
    }
    fn acl_rights_read_write_mask() -> u32 {
        crate::windows::acl_rights::READ_WRITE_MASK
    }
}
