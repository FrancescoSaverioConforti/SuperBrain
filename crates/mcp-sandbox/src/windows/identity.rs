//! File and directory identity verification, reimplemented locally for
//! this crate (M8.1c/M8.1b explicit instruction: do NOT refactor
//! `storage::handle_safety` for this — it is a closed, `compile_fail`-
//! doctest-guarded boundary, and `mcp-sandbox` must never depend on
//! `storage` at all). This module is a deliberate re-derivation of the
//! same pattern against the same Win32 APIs, not a copy of
//! `storage`'s code — adversarial equivalence tests in this module's
//! own `#[cfg(test)]` block assert the same accept/reject behavior for
//! the same fixture shapes `storage::handle_safety`'s tests use (clean
//! file, hard-linked file, reparse point, directory).
//!
//! **File identity** (executable/script): open without following a
//! reparse point at the final component, inspect the open handle via
//! `GetFileInformationByHandle`, reject a reparse point, reject
//! `nNumberOfLinks != 1`.
//!
//! **Directory identity** (working directory): same open-without-
//! following-reparse-points + handle-inspection pattern, but
//! deliberately WITHOUT a hard-link check — NTFS hard links are a
//! file-data-stream concept; a directory entry cannot have multiple
//! hard links to the same directory, so `nNumberOfLinks` is not a
//! meaningful adversarial-aliasing signal for a directory the way it is
//! for a file (M8.1b §8's own correction of an earlier, wrong design
//! that tried to model `TrustedWorkingDirectory` as a hashable
//! executable-like thing). Opening a directory handle at all requires
//! `FILE_FLAG_BACKUP_SEMANTICS`, which `open_verified_file` below does
//! not set (a file does not need it) — this is the one structural
//! difference between the two verification paths, not an oversight.

use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{HANDLE, MAX_PATH};
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, GETFINALPATHNAMEBYHANDLE_FLAGS,
    GetFileInformationByHandle, GetFinalPathNameByHandleW,
};

use crate::SandboxError;

/// Opens `path` without following a reparse point at the final
/// component, verifies it is a regular file with exactly one hard
/// link, and returns the handle's own resolved real path (never the
/// caller-supplied string) for the caller to perform containment
/// checks against. Rejects a reparse point and `nNumberOfLinks != 1`
/// identically — both mean "this is not a trustworthy, single-identity
/// file," and the caller (executable/script verification) does not
/// need to distinguish them.
pub(crate) fn verify_file_identity(path: &Path, component: &'static str) -> Result<PathBuf, SandboxError> {
    let invalid = |reason: String| SandboxError::ExecutableIdentityInvalid { component, reason };

    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0);
    let file = opts.open(path).map_err(|e| invalid(format!("failed to open: {e}")))?;

    let raw_handle = HANDLE(file.as_raw_handle());
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `raw_handle` is a valid, currently-open handle owned by
    // `file` for at least the duration of this call; `info` receives a
    // fully-initialized struct on success.
    unsafe {
        GetFileInformationByHandle(raw_handle, &mut info).map_err(|e| invalid(format!("GetFileInformationByHandle failed: {e}")))?;
    }

    if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        return Err(invalid("path is a symlink/junction/reparse point, not a regular file".to_string()));
    }
    if info.nNumberOfLinks != 1 {
        return Err(invalid(format!("path has {} hard links, expected exactly 1", info.nNumberOfLinks)));
    }

    resolve_real_path(raw_handle).map_err(invalid)
}

/// Opens `path` as a directory (never following a reparse point at the
/// final component), verifies it is genuinely a directory, and returns
/// its own resolved real path. No hard-link check — see this module's
/// own doc comment for why that check does not apply to directories.
pub(crate) fn verify_working_directory(path: &Path) -> Result<PathBuf, SandboxError> {
    let invalid = |reason: String| SandboxError::WorkingDirectoryInvalid { reason };

    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    // FILE_FLAG_BACKUP_SEMANTICS is required to open a directory handle
    // at all via CreateFileW (the underlying call `std::fs::OpenOptions`
    // makes on Windows) — a file does not need this flag.
    // FILE_FLAG_OPEN_REPARSE_POINT: do not follow a junction/symlink at
    // the final component, matching the file-identity path's own
    // discipline.
    opts.custom_flags((FILE_FLAG_BACKUP_SEMANTICS.0) | (FILE_FLAG_OPEN_REPARSE_POINT.0));
    let dir = opts.open(path).map_err(|e| invalid(format!("failed to open: {e}")))?;

    let raw_handle = HANDLE(dir.as_raw_handle());
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `raw_handle` is a valid, currently-open handle owned by
    // `dir` for at least the duration of this call.
    unsafe {
        GetFileInformationByHandle(raw_handle, &mut info).map_err(|e| invalid(format!("GetFileInformationByHandle failed: {e}")))?;
    }

    if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        return Err(invalid("path is a symlink/junction/reparse point, not a trusted working directory".to_string()));
    }
    if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) == 0 {
        return Err(invalid("path is not a directory".to_string()));
    }

    resolve_real_path(raw_handle).map_err(invalid)
}

/// Resolves a handle's own real, final path via `GetFinalPathNameByHandleW`
/// — never re-derived from the caller-supplied path string, matching
/// `storage::handle_safety`'s own established precedent for closing the
/// check-then-use (TOCTOU) gap: whatever this returns is the handle's
/// OWN truth, not what the caller claimed to open.
fn resolve_real_path(handle: HANDLE) -> Result<PathBuf, String> {
    let mut buf = vec![0u16; MAX_PATH as usize];
    // SAFETY: `handle` is valid for the duration of this call; `buf` is
    // sized and its length passed together.
    let len = unsafe { GetFinalPathNameByHandleW(handle, &mut buf, GETFINALPATHNAMEBYHANDLE_FLAGS(0)) };
    if len == 0 || (len as usize) > buf.len() {
        return Err("GetFinalPathNameByHandleW failed or path too long".to_string());
    }
    Ok(PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])))
}

/// Verifies `path` (whatever the caller is about to trust as a
/// containment boundary) resolves, via its own canonical form, to be an
/// ancestor of or equal to `candidate`'s own verified real path. Both
/// paths must already be in extended-length (`\\?\...`) form (as
/// `resolve_real_path`/`std::fs::canonicalize` both produce on this
/// platform) for `starts_with` to compare like-for-like.
#[allow(dead_code)] // used by this module's own tests today; M8.3's filesystem-scope realization will use this for containment checks against operator-declared fs_read_write/fs_read_only roots
pub(crate) fn is_contained_within(candidate_real_path: &Path, boundary: &Path) -> bool {
    candidate_real_path.starts_with(boundary)
}

/// Re-opens `path` (already assumed to exist, e.g. right after
/// `verify_file_identity` succeeded) just to confirm a given
/// `File` can still be constructed from it — used by this module's own
/// tests only, to build fixtures without duplicating `std::fs::File::open`
/// boilerplate.
#[cfg(test)]
fn open_plain(path: &Path) -> std::fs::File {
    std::fs::File::open(path).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_test_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mcp-sandbox-identity-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    // --- verify_file_identity: parity with storage::handle_safety's own
    //     fixture shapes (clean file, hard-linked file, reparse point) ---

    #[test]
    fn verify_file_identity_accepts_a_plain_single_link_file() {
        let dir = unique_test_dir();
        let target = dir.join("real.exe");
        std::fs::write(&target, b"content").unwrap();
        let result = verify_file_identity(&target, "<test>");
        assert!(result.is_ok(), "expected Ok, got {:?}", result.err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_file_identity_rejects_a_file_with_more_than_one_hard_link() {
        let dir = unique_test_dir();
        let target = dir.join("real.exe");
        std::fs::write(&target, b"content").unwrap();
        let alias = dir.join("alias.exe");
        std::fs::hard_link(&target, &alias).unwrap();
        let result = verify_file_identity(&alias, "<test>");
        assert!(matches!(result, Err(SandboxError::ExecutableIdentityInvalid { .. })), "got {result:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_file_identity_rejects_a_symlink_at_the_final_component() {
        let dir = unique_test_dir();
        let target = dir.join("real.exe");
        std::fs::write(&target, b"content").unwrap();
        let alias = dir.join("alias.exe");
        match std::os::windows::fs::symlink_file(&target, &alias) {
            Ok(()) => {
                let result = verify_file_identity(&alias, "<test>");
                assert!(matches!(result, Err(SandboxError::ExecutableIdentityInvalid { .. })), "got {result:?}");
            }
            Err(e) => {
                eprintln!("skipping symlink test: could not create symlink in this environment (needs admin/dev-mode): {e}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_file_identity_returns_the_real_resolved_path_not_the_caller_supplied_string() {
        let dir = unique_test_dir();
        let target = dir.join("real.exe");
        std::fs::write(&target, b"content").unwrap();
        let result = verify_file_identity(&target, "<test>").unwrap();
        // GetFinalPathNameByHandleW returns the extended-length
        // (\\?\...) form; confirm the file name itself round-trips.
        assert!(result.to_string_lossy().ends_with("real.exe"), "got {result:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_file_identity_rejects_a_nonexistent_path() {
        let dir = unique_test_dir();
        let missing = dir.join("does-not-exist.exe");
        let result = verify_file_identity(&missing, "<test>");
        assert!(matches!(result, Err(SandboxError::ExecutableIdentityInvalid { .. })), "got {result:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- verify_working_directory: directory-specific semantics ---

    #[test]
    fn verify_working_directory_accepts_a_plain_directory() {
        let dir = unique_test_dir();
        let result = verify_working_directory(&dir);
        assert!(result.is_ok(), "expected Ok, got {:?}", result.err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_working_directory_rejects_a_plain_file() {
        let dir = unique_test_dir();
        let file_path = dir.join("not-a-directory.txt");
        std::fs::write(&file_path, b"content").unwrap();
        let result = verify_working_directory(&file_path);
        assert!(matches!(result, Err(SandboxError::WorkingDirectoryInvalid { .. })), "got {result:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_working_directory_rejects_a_symlinked_directory_at_the_final_component() {
        let parent = unique_test_dir();
        let real_dir = parent.join("real");
        std::fs::create_dir(&real_dir).unwrap();
        let link_dir = parent.join("link");
        match std::os::windows::fs::symlink_dir(&real_dir, &link_dir) {
            Ok(()) => {
                let result = verify_working_directory(&link_dir);
                assert!(matches!(result, Err(SandboxError::WorkingDirectoryInvalid { .. })), "got {result:?}");
            }
            Err(e) => {
                eprintln!("skipping symlinked-directory test: could not create directory symlink in this environment (needs admin/dev-mode): {e}");
            }
        }
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[test]
    fn verify_working_directory_rejects_a_nonexistent_path() {
        let dir = unique_test_dir();
        let missing = dir.join("does-not-exist-dir");
        let result = verify_working_directory(&missing);
        assert!(matches!(result, Err(SandboxError::WorkingDirectoryInvalid { .. })), "got {result:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- is_contained_within ---

    #[test]
    fn is_contained_within_accepts_a_real_descendant() {
        let root = Path::new(r"\\?\C:\Users\fsave\trusted-root");
        let candidate = Path::new(r"\\?\C:\Users\fsave\trusted-root\sub\file.exe");
        assert!(is_contained_within(candidate, root));
    }

    #[test]
    fn is_contained_within_rejects_a_sibling_path() {
        let root = Path::new(r"\\?\C:\Users\fsave\trusted-root");
        let candidate = Path::new(r"\\?\C:\Users\fsave\other-root\file.exe");
        assert!(!is_contained_within(candidate, root));
    }

    #[test]
    fn open_plain_helper_round_trips_for_a_written_file() {
        let dir = unique_test_dir();
        let target = dir.join("x.txt");
        std::fs::write(&target, b"y").unwrap();
        let _f = open_plain(&target);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
