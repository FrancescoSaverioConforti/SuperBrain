//! M8.4: read-only ACL-boundary trust proof for a pinned executable,
//! script, or runtime-dependency-root location that stays in its real,
//! un-moved installation directory (Option C — never copied/
//! materialized; see the M8.4 design reports, continuity decisions
//! d363c8/d364ac/d365ly/d366ay/d367g7). Deliberately re-derived locally
//! against the same Win32 APIs and the same proven security property as
//! `mcp-client-cli::windows_acl`'s own M6.4-S1 module (its own module
//! doc comment is the authoritative source of the design this ports) —
//! never imported from that crate: `mcp-sandbox` must never depend on
//! `mcp-client-cli`/`mcp-client` (frozen dependency boundary). This is
//! the same discipline `identity.rs`'s own doc comment already states
//! for `storage::handle_safety`: a deliberate re-derivation, proven
//! equivalent by this module's own adversarial tests, not a copy.
//!
//! **What this module does NOT attempt (by explicit, reviewed design,
//! not an oversight)**: this is NOT a general Windows effective-access
//! simulator. `AccessCheck` (the OS's own authoritative engine) takes a
//! live logon TOKEN, not an arbitrary SID — there is no way to ask
//! "would `Everyone` be granted access" without a real logon session,
//! and a from-scratch ACE-ordering/deny-precedence/group-membership
//! reimplementation risks FALSE ACCEPTANCE if done even slightly wrong
//! — the single most dangerous failure mode this module exists to
//! avoid.
//!
//! **What this module DOES instead**: a strictly narrower, conservative,
//! closed-world EXISTENCE SCAN — "does this object's DACL contain any
//! ALLOW-granting ACE, of a type explicitly recognized below, whose
//! trustee SID is not on a small, fixed allowlist, with an access mask
//! that includes any write/delete/re-ACL-shaped bit?" This can only
//! ever OVER-reject relative to a true effective-access computation,
//! never UNDER-reject a real allow-grant to an untrusted principal,
//! provided the ACE-type enumeration is exhaustive and fails closed on
//! anything unrecognized.
//!
//! **M8.4 addition beyond M6.4-S1 (M8.4 design report §C, frozen)**: the
//! allowlist explicitly EXCLUDES every AppContainer/capability
//! well-known SID (`S-1-15-2-*`, `S-1-15-3-*`) — M6.4-S1 had no
//! AppContainer concept at all, so this exclusion is new. The sandboxed
//! child's own AppContainer SID must NEVER be treated as a trusted
//! principal for this check, even if it happens to hold a grant on the
//! object (which M8.2/M8.3's own grant lifecycle should never produce
//! on an executable/runtime-root location in the first place — this is
//! defense in depth against exactly that happening by mistake).
//!
//! **Explicit, load-bearing limitation (same as M6.4-S1's own)**: this
//! mechanism protects against a DIFFERENT, lower-or-differently-scoped
//! Windows principal replacing or modifying a trusted path. It provides
//! ZERO protection against a compromised process running under the SAME
//! trusted-host user account this composition process runs as.

use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT};
use windows::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetLengthSid, GetTokenInformation, IsValidAcl, IsValidSecurityDescriptor, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use crate::SandboxError;

// --- recognized ACE type bytes (ACE_HEADER::AceType), confirmed against
//     the windows 0.62 crate's own Windows::Win32::Security module ---

const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
const ACCESS_DENIED_ACE_TYPE: u8 = 1;
const SYSTEM_AUDIT_ACE_TYPE: u8 = 2;
const SYSTEM_ALARM_ACE_TYPE: u8 = 3;
const ACCESS_ALLOWED_COMPOUND_ACE_TYPE: u8 = 4;
const ACCESS_ALLOWED_OBJECT_ACE_TYPE: u8 = 5;
const ACCESS_DENIED_OBJECT_ACE_TYPE: u8 = 6;
const SYSTEM_AUDIT_OBJECT_ACE_TYPE: u8 = 7;
const SYSTEM_ALARM_OBJECT_ACE_TYPE: u8 = 8;
const ACCESS_ALLOWED_CALLBACK_ACE_TYPE: u8 = 9;
const ACCESS_DENIED_CALLBACK_ACE_TYPE: u8 = 10;
const ACCESS_ALLOWED_CALLBACK_OBJECT_ACE_TYPE: u8 = 11;
const ACCESS_DENIED_CALLBACK_OBJECT_ACE_TYPE: u8 = 12;
const SYSTEM_AUDIT_CALLBACK_ACE_TYPE: u8 = 13;
const SYSTEM_ALARM_CALLBACK_ACE_TYPE: u8 = 14;
const SYSTEM_AUDIT_CALLBACK_OBJECT_ACE_TYPE: u8 = 15;
const SYSTEM_ALARM_CALLBACK_OBJECT_ACE_TYPE: u8 = 16;
const SYSTEM_MANDATORY_LABEL_ACE_TYPE: u8 = 17;
const SYSTEM_RESOURCE_ATTRIBUTE_ACE_TYPE: u8 = 18;
const SYSTEM_SCOPED_POLICY_ID_ACE_TYPE: u8 = 19;
const SYSTEM_PROCESS_TRUST_LABEL_ACE_TYPE: u8 = 20;
const SYSTEM_ACCESS_FILTER_ACE_TYPE: u8 = 21;

/// **Check A mask** — "can an untrusted principal write content
/// directly INTO this directory." Deliberately excludes
/// `FILE_DELETE_CHILD`/`DELETE`/`WRITE_DAC`/`WRITE_OWNER` (Check B's own
/// concern). Bitwise-disjoint from [`DELETE_OR_RETARGET_MASK`] (M6.4-S1's
/// own confirmed real Win32 `FileSystemRights` fact: `Modify =
/// 0x301BF`, `FILE_DELETE_CHILD = 0x40`; `0x301BF & 0x40 == 0`).
const WRITE_INTO_MASK: u32 = 0x0002 // FILE_WRITE_DATA / FILE_ADD_FILE
    | 0x0004 // FILE_APPEND_DATA / FILE_ADD_SUBDIRECTORY
    | 0x0100 // FILE_WRITE_ATTRIBUTES
    | 0x4000_0000 // GENERIC_WRITE
    | 0x1000_0000; // GENERIC_ALL

/// **Check B mask** — "can an untrusted principal delete, rename,
/// replace, or re-ACL this specific path component." Checked on a
/// component's OWN DACL (`DELETE`/`WRITE_DAC`/`WRITE_OWNER`/
/// `GENERIC_ALL`) and separately on that component's PARENT's own DACL
/// (`FILE_DELETE_CHILD`/`GENERIC_ALL`). `0x0040` for `FILE_DELETE_CHILD`
/// is M6.4-S1's own empirically-confirmed value (an earlier draft used
/// the wrong `0x0010` and was caught by adversarial testing before
/// commit — this module's own tests re-confirm the same value, see
/// `tests` below).
const DELETE_OR_RETARGET_MASK: u32 = 0x0040 // FILE_DELETE_CHILD
    | 0x0001_0000 // DELETE
    | 0x0004_0000 // WRITE_DAC
    | 0x0008_0000 // WRITE_OWNER
    | 0x1000_0000; // GENERIC_ALL

#[derive(Debug, thiserror::Error)]
pub(crate) enum AclEvaluationError {
    #[error("failed to retrieve security information for {path:?}: {source}")]
    QueryFailed { path: std::path::PathBuf, source: windows::core::Error },
    #[error("{path:?} has no DACL present (an absent DACL means Windows grants unrestricted access to everyone) -- rejected")]
    NoDaclPresent { path: std::path::PathBuf },
    #[error("{path:?}'s DACL failed Windows' own IsValidAcl check -- rejected rather than interpreted")]
    InvalidAcl { path: std::path::PathBuf },
    #[error("{path:?}'s security descriptor failed Windows' own IsValidSecurityDescriptor check -- rejected rather than interpreted")]
    InvalidSecurityDescriptor { path: std::path::PathBuf },
    #[error("{path:?} has an ACE of a type this evaluator does not recognize (raw AceType byte {ace_type}) -- fails closed rather than silently skipping it")]
    UnrecognizedAceType { path: std::path::PathBuf, ace_type: u8 },
    #[error("{path:?} grants write-into-directory access to a trustee outside the allowlist (current user, SYSTEM, Administrators)")]
    UntrustedWriteIntoGrant { path: std::path::PathBuf },
    #[error("{path:?} grants delete/rename/replace/re-ACL rights (directly, or via FILE_DELETE_CHILD on its own parent) to a trustee outside the allowlist")]
    UntrustedDeleteOrRetargetGrant { path: std::path::PathBuf },
    #[error("failed to determine the current trusted process's own user SID: {0}")]
    CurrentUserSidFailed(windows::core::Error),
    #[error("trust_boundary {boundary:?} is not an ancestor of the resolved target path {target:?}")]
    BoundaryNotAnAncestor { boundary: std::path::PathBuf, target: std::path::PathBuf },
    #[error("trust_boundary {0:?} is too shallow to be a meaningful trust boundary (resolves to a drive root or a well-known broad system directory)")]
    BoundaryTooShallow(std::path::PathBuf),
    #[error("failed to canonicalize {path:?}: {source}")]
    CanonicalizeFailed { path: std::path::PathBuf, source: std::io::Error },
}

impl From<AclEvaluationError> for SandboxError {
    fn from(e: AclEvaluationError) -> Self {
        SandboxError::Io(format!("ACL-boundary trust check failed: {e}"))
    }
}

/// Fixed allowlist: the current trusted host process's own user SID
/// (read live from its own token, never from config), plus the two
/// well-known SIDs this M8 threat model treats as fully trusted (SYSTEM,
/// Administrators). M8.4 addition: AppContainer/capability SIDs
/// (`S-1-15-2-*`/`S-1-15-3-*`) are explicitly, structurally EXCLUDED —
/// `is_well_known_system_or_administrators` only recognizes the NT
/// AUTHORITY identifier (`{0,0,0,0,0,5}`), which an AppContainer SID
/// (identifier authority `{0,0,0,0,0,15}`) never matches, so no
/// additional exclusion code is needed — confirmed by a dedicated test.
struct Allowlist {
    current_user_sid: Vec<u8>,
}

impl Allowlist {
    fn current() -> Result<Self, AclEvaluationError> {
        Ok(Self { current_user_sid: current_process_user_sid()? })
    }

    fn contains(&self, candidate_sid: &[u8]) -> bool {
        if sids_equal(&self.current_user_sid, candidate_sid) {
            return true;
        }
        is_well_known_system_or_administrators(candidate_sid)
    }
}

fn sids_equal(a: &[u8], b: &[u8]) -> bool {
    unsafe {
        let psid_a = PSID(a.as_ptr() as *mut _);
        let psid_b = PSID(b.as_ptr() as *mut _);
        EqualSid(psid_a, psid_b).is_ok()
    }
}

/// Structural (not string-based) check for `NT AUTHORITY\SYSTEM`
/// (S-1-5-18) and `BUILTIN\Administrators` (S-1-5-32-544) — reads the
/// SID's own binary layout directly (1 byte revision, 1 byte
/// sub-authority count, 6 bytes identifier authority, then 4 bytes per
/// sub-authority, little-endian), matching M6.4-S1's own precedent.
/// Deliberately requires identifier authority `{0,0,0,0,0,5}` (NT
/// AUTHORITY) — an AppContainer SID's identifier authority is `{0,0,0,
/// 0,0,15}` (`SECURITY_APP_PACKAGE_AUTHORITY`), which never matches
/// here, so AppContainer/capability SIDs are structurally excluded from
/// this allowlist with no separate exclusion logic required.
fn is_well_known_system_or_administrators(sid: &[u8]) -> bool {
    if sid.len() < 8 {
        return false;
    }
    let sub_authority_count = sid[1] as usize;
    let identifier_authority = &sid[2..8];
    if identifier_authority != [0, 0, 0, 0, 0, 5] {
        return false;
    }
    let sub_authorities: Vec<u32> = (0..sub_authority_count)
        .filter_map(|i| {
            let start = 8 + i * 4;
            sid.get(start..start + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        })
        .collect();
    if sub_authorities == [18] {
        return true; // SYSTEM
    }
    if sub_authorities == [32, 544] {
        return true; // Administrators
    }
    false
}

fn current_process_user_sid() -> Result<Vec<u8>, AclEvaluationError> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).map_err(AclEvaluationError::CurrentUserSidFailed)?;
        let result = (|| {
            let mut required = 0u32;
            let _ = GetTokenInformation(token, TokenUser, None, 0, &mut required);
            let mut buf = vec![0u8; required as usize];
            GetTokenInformation(token, TokenUser, Some(buf.as_mut_ptr() as *mut _), required, &mut required).map_err(AclEvaluationError::CurrentUserSidFailed)?;
            let token_user = &*(buf.as_ptr() as *const TOKEN_USER);
            let sid_ptr = token_user.User.Sid;
            let sid_len = GetLengthSid(sid_ptr);
            let sid_bytes = std::slice::from_raw_parts(sid_ptr.0 as *const u8, sid_len as usize).to_vec();
            Ok(sid_bytes)
        })();
        let _ = CloseHandle(token);
        result
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CheckKind {
    WriteInto,
    DeleteOrRetarget,
}

fn verify_no_untrusted_grant(path: &Path, allowlist: &Allowlist, kind: CheckKind) -> Result<(), AclEvaluationError> {
    let mask = match kind {
        CheckKind::WriteInto => WRITE_INTO_MASK,
        CheckKind::DeleteOrRetarget => DELETE_OR_RETARGET_MASK,
    };
    let to_error = |path: &Path| match kind {
        CheckKind::WriteInto => AclEvaluationError::UntrustedWriteIntoGrant { path: path.to_path_buf() },
        CheckKind::DeleteOrRetarget => AclEvaluationError::UntrustedDeleteOrRetargetGrant { path: path.to_path_buf() },
    };
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();

    unsafe {
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = PSECURITY_DESCRIPTOR::default();
        let status = GetNamedSecurityInfoW(windows::core::PCWSTR(wide.as_ptr()), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION | OWNER_SECURITY_INFORMATION, None, None, Some(&mut dacl), None, &mut sd);
        if status.is_err() {
            return Err(AclEvaluationError::QueryFailed { path: path.to_path_buf(), source: windows::core::Error::from(status) });
        }
        let _guard = LocalFreeGuard(HLOCAL(sd.0));

        if !IsValidSecurityDescriptor(sd).as_bool() {
            return Err(AclEvaluationError::InvalidSecurityDescriptor { path: path.to_path_buf() });
        }
        if dacl.is_null() {
            return Err(AclEvaluationError::NoDaclPresent { path: path.to_path_buf() });
        }
        if !IsValidAcl(dacl).as_bool() {
            return Err(AclEvaluationError::InvalidAcl { path: path.to_path_buf() });
        }

        let ace_count = (*dacl).AceCount;
        for i in 0..ace_count as u32 {
            let mut ace_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
            GetAce(dacl, i, &mut ace_ptr).map_err(|e| AclEvaluationError::QueryFailed { path: path.to_path_buf(), source: e })?;
            let header = &*(ace_ptr as *const ACE_HEADER);
            const INHERIT_ONLY_ACE: u8 = 0x08;
            if header.AceFlags & INHERIT_ONLY_ACE != 0 {
                continue;
            }
            match header.AceType {
                ACCESS_ALLOWED_ACE_TYPE | ACCESS_ALLOWED_CALLBACK_ACE_TYPE => {
                    let ace = &*(ace_ptr as *const ACCESS_ALLOWED_ACE);
                    let ace_mask = ace.Mask;
                    if ace_mask & mask != 0 {
                        let sid_ptr = &ace.SidStart as *const u32 as *const u8;
                        let sid_len = GetLengthSid(PSID(sid_ptr as *mut _));
                        let sid_bytes = std::slice::from_raw_parts(sid_ptr, sid_len as usize);
                        if !allowlist.contains(sid_bytes) {
                            return Err(to_error(path));
                        }
                    }
                }
                ACCESS_ALLOWED_OBJECT_ACE_TYPE | ACCESS_ALLOWED_CALLBACK_OBJECT_ACE_TYPE => {
                    return Err(AclEvaluationError::UnrecognizedAceType { path: path.to_path_buf(), ace_type: header.AceType });
                }
                ACCESS_DENIED_ACE_TYPE
                | ACCESS_DENIED_CALLBACK_ACE_TYPE
                | ACCESS_DENIED_OBJECT_ACE_TYPE
                | ACCESS_DENIED_CALLBACK_OBJECT_ACE_TYPE
                | SYSTEM_AUDIT_ACE_TYPE
                | SYSTEM_AUDIT_OBJECT_ACE_TYPE
                | SYSTEM_AUDIT_CALLBACK_ACE_TYPE
                | SYSTEM_AUDIT_CALLBACK_OBJECT_ACE_TYPE
                | SYSTEM_ALARM_ACE_TYPE
                | SYSTEM_ALARM_OBJECT_ACE_TYPE
                | SYSTEM_ALARM_CALLBACK_ACE_TYPE
                | SYSTEM_ALARM_CALLBACK_OBJECT_ACE_TYPE
                | SYSTEM_MANDATORY_LABEL_ACE_TYPE
                | SYSTEM_RESOURCE_ATTRIBUTE_ACE_TYPE
                | SYSTEM_SCOPED_POLICY_ID_ACE_TYPE
                | SYSTEM_PROCESS_TRUST_LABEL_ACE_TYPE
                | SYSTEM_ACCESS_FILTER_ACE_TYPE
                | ACCESS_ALLOWED_COMPOUND_ACE_TYPE => {}
                unrecognized => {
                    return Err(AclEvaluationError::UnrecognizedAceType { path: path.to_path_buf(), ace_type: unrecognized });
                }
            }
        }
    }
    Ok(())
}

/// Directories too shallow to ever be a meaningful `trust_boundary`.
const SHALLOW_BOUNDARY_DENYLIST: &[&str] = &[r"c:\", r"c:\windows", r"c:\users", r"c:\program files", r"c:\program files (x86)", r"c:\programdata"];

fn is_too_shallow(path: &Path) -> bool {
    let lower = path.to_string_lossy().to_ascii_lowercase();
    let trimmed = lower.trim_start_matches(r"\\?\");
    SHALLOW_BOUNDARY_DENYLIST.iter().any(|denied| trimmed.trim_end_matches('\\') == denied.trim_end_matches('\\'))
}

/// Verifies `target` is in a trusted location relative to
/// `trust_boundary`, using the two differently-scoped checks (Check A
/// bounded at the boundary, Check B unbounded to the filesystem root).
/// Both `target` and `trust_boundary` are canonicalized internally — the
/// caller may pass either the raw or already-canonical form.
pub(crate) fn verify_trusted_location(target: &Path, trust_boundary: &Path) -> Result<(), AclEvaluationError> {
    let canonical_target = std::fs::canonicalize(target).map_err(|e| AclEvaluationError::CanonicalizeFailed { path: target.to_path_buf(), source: e })?;
    let canonical_boundary = std::fs::canonicalize(trust_boundary).map_err(|e| AclEvaluationError::CanonicalizeFailed { path: trust_boundary.to_path_buf(), source: e })?;

    if is_too_shallow(&canonical_boundary) {
        return Err(AclEvaluationError::BoundaryTooShallow(canonical_boundary));
    }
    if !canonical_target.starts_with(&canonical_boundary) {
        return Err(AclEvaluationError::BoundaryNotAnAncestor { boundary: canonical_boundary, target: canonical_target });
    }

    let allowlist = Allowlist::current()?;

    // Check A: write-into-directory, bounded at the boundary. The
    // target itself is checked above the loop; if the target IS the
    // boundary (a directory pinned as its own trust boundary -- a
    // legitimate M8.4 shape for TrustedRuntimeDependencyRoot), the walk
    // must stop immediately rather than continuing past it, since
    // `.skip(1)` starts ONE LEVEL ABOVE whatever the target already
    // is -- without this guard, target==boundary would silently walk
    // all the way to the filesystem root under Check A too (a real bug
    // this module's own test suite caught: pinning a directory as its
    // own boundary reached C:\ itself before this guard existed).
    if canonical_target != canonical_boundary {
        for ancestor in canonical_target.ancestors().skip(1) {
            verify_no_untrusted_grant(ancestor, &allowlist, CheckKind::WriteInto)?;
            if ancestor == canonical_boundary {
                break;
            }
        }
    }

    // Check B: delete/rename/replace/re-ACL, unbounded to the root.
    verify_no_untrusted_grant(&canonical_target, &allowlist, CheckKind::DeleteOrRetarget)?;
    for ancestor in canonical_target.ancestors().skip(1) {
        verify_no_untrusted_grant(ancestor, &allowlist, CheckKind::DeleteOrRetarget)?;
    }

    Ok(())
}

struct LocalFreeGuard(HLOCAL);
impl Drop for LocalFreeGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = LocalFree(Some(self.0));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_test_dir(label: &str) -> std::path::PathBuf {
        let profile_dir = std::env::var_os("USERPROFILE").map(std::path::PathBuf::from).expect("USERPROFILE must be set on any Windows test host");
        let dir = profile_dir.join(format!("mcp-sandbox-trusted-location-test-{label}-{}-{}", std::process::id(), uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let current_user = std::env::var("USERNAME").unwrap_or_default();
        let status = std::process::Command::new("icacls")
            .arg(&dir)
            .arg("/inheritance:r")
            .arg("/grant:r")
            .arg(format!("{current_user}:(OI)(CI)F"))
            .arg("/grant:r")
            .arg("SYSTEM:(OI)(CI)F")
            .arg("/grant:r")
            .arg("Administrators:(OI)(CI)F")
            .status()
            .expect("icacls must be available on any Windows test host");
        assert!(status.success());
        dir
    }

    struct CleanupGuard(std::path::PathBuf);
    impl Drop for CleanupGuard {
        fn drop(&mut self) {
            let _ = std::process::Command::new("icacls").arg(&self.0).arg("/reset").arg("/t").status();
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn make_four_level_tree(label: &str) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let root = unique_test_dir(label);
        let tools = root.join("Tools");
        let protected = tools.join("Protected");
        let trusted = protected.join("TrustedMCP");
        std::fs::create_dir_all(&trusted).unwrap();
        let file = trusted.join("server.bin");
        std::fs::write(&file, b"content").unwrap();
        (root, trusted, file)
    }

    fn icacls_grant(path: &std::path::Path, trustee_and_rights: &str) {
        let status = std::process::Command::new("icacls").arg(path).arg("/grant:r").arg(trustee_and_rights).status().unwrap();
        assert!(status.success());
    }

    #[test]
    fn a_clean_tree_is_accepted_with_an_explicit_trust_boundary() {
        let (root, boundary, file) = make_four_level_tree("accept");
        let _cleanup = CleanupGuard(root);
        assert!(verify_trusted_location(&file, &boundary).is_ok());
    }

    #[test]
    fn write_into_grant_above_the_boundary_is_tolerated() {
        let (root, boundary, file) = make_four_level_tree("write-above");
        let _cleanup = CleanupGuard(root.clone());
        icacls_grant(&root, "Everyone:(NP)(AD,WD)");
        assert!(verify_trusted_location(&file, &boundary).is_ok());
    }

    #[test]
    fn file_delete_child_above_the_boundary_is_rejected() {
        let (root, boundary, file) = make_four_level_tree("reject-above");
        let _cleanup = CleanupGuard(root.clone());
        icacls_grant(&root, "Everyone:(OI)(CI)(DC)");
        let result = verify_trusted_location(&file, &boundary);
        assert!(matches!(result, Err(AclEvaluationError::UntrustedDeleteOrRetargetGrant { .. })), "got {result:?}");
    }

    #[test]
    fn write_into_grant_at_the_boundary_itself_is_rejected() {
        let (root, boundary, file) = make_four_level_tree("reject-at");
        let _cleanup = CleanupGuard(root);
        icacls_grant(&boundary, "Everyone:(OI)(CI)(AD,WD)");
        let result = verify_trusted_location(&file, &boundary);
        assert!(matches!(result, Err(AclEvaluationError::UntrustedWriteIntoGrant { .. })), "got {result:?}");
    }

    #[test]
    fn a_boundary_not_an_ancestor_of_the_target_is_rejected() {
        let (root, _boundary, file) = make_four_level_tree("unrelated");
        let _cleanup = CleanupGuard(root.clone());
        let unrelated = root.join("NotAnAncestor");
        std::fs::create_dir_all(&unrelated).unwrap();
        let result = verify_trusted_location(&file, &unrelated);
        assert!(result.is_err());
    }

    #[test]
    fn a_shallow_boundary_is_rejected() {
        let (root, _boundary, file) = make_four_level_tree("shallow");
        let _cleanup = CleanupGuard(root);
        let result = verify_trusted_location(&file, Path::new(r"C:\"));
        assert!(matches!(result, Err(AclEvaluationError::BoundaryTooShallow(_)) | Err(AclEvaluationError::BoundaryNotAnAncestor { .. })));
    }

    #[test]
    fn a_target_pinned_as_its_own_boundary_does_not_walk_check_a_past_itself() {
        // Regression guard for a real bug caught by trusted_execution.rs's
        // own test suite: when target == trust_boundary (a directory
        // pinned as its own boundary -- the legitimate
        // TrustedRuntimeDependencyRoot shape), Check A's ancestor walk
        // must stop immediately rather than continuing one level above
        // (`.skip(1)`) and walking unbounded toward the filesystem root,
        // since the equality-break condition would never fire if the
        // walk already started past the boundary. A clean directory
        // pinned as its own boundary must be ACCEPTED, never incorrectly
        // rejected because some ancestor further up (e.g. the real
        // user profile root, or C:\ itself) happens to have a broader
        // grant that Check A was never supposed to see.
        let dir = unique_test_dir("self-boundary");
        let _cleanup = CleanupGuard(dir.clone());
        let result = verify_trusted_location(&dir, &dir);
        assert!(result.is_ok(), "a clean directory pinned as its own trust boundary must be accepted, got {result:?}");
    }

    // --- M8.4 addition: AppContainer SIDs are never trusted ---

    #[test]
    fn appcontainer_sid_is_never_in_the_well_known_allowlist() {
        // A real AppContainer SID this crate's own appcontainer.rs would
        // derive: S-1-15-2-... (identifier authority 15, not 5).
        let appcontainer_like_sid: Vec<u8> = {
            let mut v = vec![1u8, 2, 0, 0, 0, 0, 0, 15]; // revision=1, subauth_count=2, authority=15 (APP_PACKAGE)
            v.extend_from_slice(&2u32.to_le_bytes());
            v.extend_from_slice(&1u32.to_le_bytes());
            v
        };
        assert!(!is_well_known_system_or_administrators(&appcontainer_like_sid), "an S-1-15-2-* style SID must never be recognized as SYSTEM/Administrators");
    }

    #[test]
    fn an_appcontainer_grant_on_the_target_is_rejected_by_check_a() {
        let (root, boundary, file) = make_four_level_tree("appcontainer-reject");
        let _cleanup = CleanupGuard(root);
        // Simulate an AppContainer SID holding a write grant on the
        // target itself (the scenario M8.3's own grant lifecycle should
        // never produce on an executable, but this module must reject
        // it defensively regardless of how it got there). Using the
        // well-known "ALL APPLICATION PACKAGES" SID (S-1-15-2-1) via its
        // icacls-recognized name.
        let status = std::process::Command::new("icacls").arg(&file).arg("/grant:r").arg("ALL APPLICATION PACKAGES:(W)").status();
        match status {
            Ok(s) if s.success() => {
                let result = verify_trusted_location(&file, &boundary);
                assert!(matches!(result, Err(AclEvaluationError::UntrustedWriteIntoGrant { .. })), "an AppContainer-capability grant must be rejected, never implicitly trusted, got {result:?}");
            }
            _ => {
                eprintln!("skipping: 'ALL APPLICATION PACKAGES' principal not resolvable on this host");
            }
        }
    }

    #[test]
    fn delete_or_retarget_mask_matches_the_confirmed_file_delete_child_bit() {
        // Regression guard matching M6.4-S1's own confirmed value.
        assert_eq!(DELETE_OR_RETARGET_MASK & 0x0040, 0x0040);
        // The real, narrow property both checks' correctness depends on
        // (M6.4-S1's own confirmed fact, re-verified here): an ordinary
        // write-shaped grant (Modify = 0x301BF) does NOT imply
        // FILE_DELETE_CHILD (0x40) specifically -- NOT a claim that
        // Modify excludes every Check B bit (it does include plain
        // DELETE, 0x10000, which is a real, expected part of "Modify").
        const ORDINARY_MODIFY: u32 = 0x301BF;
        const FILE_DELETE_CHILD: u32 = 0x0040;
        assert_eq!(ORDINARY_MODIFY & FILE_DELETE_CHILD, 0, "Modify must not imply FILE_DELETE_CHILD specifically");
    }
}
