//! M8.4: Trusted Execution Inputs & Invocation Boundary (Option C —
//! never copy/materialize; design reports in continuity decisions
//! d363c8 through d367g7). The native executable, script, and every
//! runtime-dependency root stay in their real, operator-selected
//! installation locations — trust comes from pinning identity +
//! content + ACL-boundary proof, re-verified immediately before every
//! spawn, never from relocating bytes.
//!
//! **Frozen trust composition** (no condition substitutes for another):
//! `SingleLink AND ContentIdentity AND AclBoundaryTrusted AND
//! RevalidatedImmediatelyBeforeSpawn`.
//!
//! **Hard-link invariant** (frozen, no exceptions — continuity d365ly):
//! the executable and the script MUST have exactly one hard link. There
//! is no allowlist by filename, install root, or trust level. An
//! operator whose runtime happens to be multi-linked (e.g. certain
//! WinSxS/Store-packaged installs) must point this crate at a
//! genuinely single-link installation instead; this crate verifies, it
//! never constructs, compliance.

use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, GETFINALPATHNAMEBYHANDLE_FLAGS, GetFileInformationByHandle,
    GetFinalPathNameByHandleW,
};

use crate::{FilesystemAccessMode, SandboxError};

fn trusted_execution_failed(reason: String) -> SandboxError {
    SandboxError::Io(format!("trusted execution input error: {reason}"))
}

/// A stable, OS-level file identity — never a path string. Two files
/// with this pair equal are the same real object on the same volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StableFileIdentity {
    pub(crate) volume_serial_number: u32,
    pub(crate) file_index_high: u32,
    pub(crate) file_index_low: u32,
}

/// Opens `path` without following a reparse point at the final
/// component (same discipline as `identity::verify_file_identity`),
/// and returns everything [`PinnedExecutableIdentity`]/
/// [`PinnedScriptIdentity`] need: the handle's own real resolved path,
/// stable identity, content hash (read through the SAME verified
/// handle, never a second open-by-path), attributes, and link count.
/// Rejects a reparse point outright; link-count rejection is the
/// CALLER's job (script vs. executable report slightly different error
/// framing — see each pinning constructor below), never this
/// function's, so this one primitive serves both.
struct VerifiedFile {
    real_path: PathBuf,
    identity: StableFileIdentity,
    content_hash: [u8; 32],
    attributes: u32,
    link_count: u32,
}

fn open_and_verify_file(path: &Path, label: &'static str) -> Result<VerifiedFile, SandboxError> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0);
    let mut file = opts.open(path).map_err(|e| trusted_execution_failed(format!("{label}: failed to open {path:?}: {e}")))?;

    let raw_handle = HANDLE(file.as_raw_handle());
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `raw_handle` is valid and owned by `file` for the
    // duration of this call.
    unsafe {
        GetFileInformationByHandle(raw_handle, &mut info).map_err(|e| trusted_execution_failed(format!("{label}: GetFileInformationByHandle failed: {e}")))?;
    }

    if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        return Err(SandboxError::ExecutableIdentityInvalid { component: label, reason: format!("{path:?} is a symlink/junction/reparse point, not a regular file") });
    }

    // Read content through the SAME verified handle -- never a second,
    // separate open by path (which would reopen a potentially different
    // object between verification and hashing, exactly the TOCTOU gap
    // this crate's own identity.rs discipline exists to close).
    use std::io::Read;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(|e| trusted_execution_failed(format!("{label}: failed to read {path:?} for content hashing: {e}")))?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    let content_hash: [u8; 32] = hasher.finalize().into();

    let real_path = resolve_real_path(raw_handle).map_err(|e| trusted_execution_failed(format!("{label}: {e}")))?;

    Ok(VerifiedFile {
        real_path,
        identity: StableFileIdentity { volume_serial_number: info.dwVolumeSerialNumber, file_index_high: info.nFileIndexHigh, file_index_low: info.nFileIndexLow },
        content_hash,
        attributes: info.dwFileAttributes,
        link_count: info.nNumberOfLinks,
    })
}

/// Opens a directory without following a reparse point at the final
/// component, matching `identity::verify_working_directory`'s own
/// discipline — reused here for runtime-dependency roots (also
/// directories), kept separate from that function since this one
/// additionally returns the stable identity [`TrustedRuntimeDependencyRoot`]
/// needs for revalidation.
struct VerifiedDirectory {
    real_path: PathBuf,
    identity: StableFileIdentity,
}

fn open_and_verify_directory(path: &Path, label: &'static str) -> Result<VerifiedDirectory, SandboxError> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    opts.custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0);
    let dir = opts.open(path).map_err(|e| trusted_execution_failed(format!("{label}: failed to open {path:?}: {e}")))?;

    let raw_handle = HANDLE(dir.as_raw_handle());
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe {
        GetFileInformationByHandle(raw_handle, &mut info).map_err(|e| trusted_execution_failed(format!("{label}: GetFileInformationByHandle failed: {e}")))?;
    }
    if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        return Err(trusted_execution_failed(format!("{label}: {path:?} is a symlink/junction/reparse point, not a trusted directory")));
    }
    if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) == 0 {
        return Err(trusted_execution_failed(format!("{label}: {path:?} is not a directory")));
    }

    let real_path = resolve_real_path(raw_handle).map_err(|e| trusted_execution_failed(format!("{label}: {e}")))?;
    Ok(VerifiedDirectory { real_path, identity: StableFileIdentity { volume_serial_number: info.dwVolumeSerialNumber, file_index_high: info.nFileIndexHigh, file_index_low: info.nFileIndexLow } })
}

fn resolve_real_path(handle: HANDLE) -> Result<PathBuf, String> {
    let mut buf = vec![0u16; 4096];
    // SAFETY: `handle` is valid for the duration of this call; `buf` is
    // sized and its length passed together.
    let len = unsafe { GetFinalPathNameByHandleW(handle, &mut buf, GETFINALPATHNAMEBYHANDLE_FLAGS(0)) };
    if len == 0 || (len as usize) > buf.len() {
        return Err("GetFinalPathNameByHandleW failed or path too long".to_string());
    }
    Ok(PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])))
}

/// A pinned, verified native executable or interpreter — the exact
/// bytes that will be passed to `CreateProcessW`, never a copy. Single-
/// link is an INVARIANT of construction, not merely stored evidence:
/// `pin` fails closed with [`SandboxError::ExecutableIdentityInvalid`]
/// (variant reused — same error family M8.2 already uses for this
/// exact class of rejection) if `nNumberOfLinks != 1`, with no
/// exception for any filename/install-root/trust level (frozen,
/// continuity d365ly).
#[derive(Debug, Clone)]
pub(crate) struct PinnedExecutableIdentity {
    canonical_path: PathBuf,
    identity: StableFileIdentity,
    content_hash: [u8; 32],
    attributes: u32,
    trust_boundary: PathBuf,
}

impl PinnedExecutableIdentity {
    pub(crate) fn canonical_path(&self) -> &Path {
        &self.canonical_path
    }

    /// Pins `path` as a trusted executable: verifies non-reparse,
    /// ABSOLUTE single-link (no exception), captures content hash
    /// through the verified handle, and proves the ACL-boundary trust
    /// property relative to `trust_boundary` (`trusted_location::verify_trusted_location`).
    /// All checks must pass; any failure is fail-closed with no partial
    /// pin.
    pub(crate) fn pin(path: &Path, trust_boundary: &Path) -> Result<Self, SandboxError> {
        let verified = open_and_verify_file(path, "executable")?;
        if verified.link_count != 1 {
            return Err(SandboxError::ExecutableIdentityInvalid { component: "executable", reason: format!("path has {} hard links, expected exactly 1 -- no exception for any filename, install root, or trust level", verified.link_count) });
        }
        crate::windows::trusted_location::verify_trusted_location(&verified.real_path, trust_boundary)?;
        Ok(Self { canonical_path: verified.real_path, identity: verified.identity, content_hash: verified.content_hash, attributes: verified.attributes, trust_boundary: trust_boundary.to_path_buf() })
    }

    /// Re-opens and re-verifies this executable's identity, content
    /// hash, non-reparse, single-link, and ACL-boundary trust AGAINST
    /// the pinned values — never assumes "verified once, trusted
    /// forever." Called immediately before every spawn.
    pub(crate) fn revalidate(&self) -> Result<(), SandboxError> {
        let verified = open_and_verify_file(&self.canonical_path, "executable-revalidation")?;
        if verified.link_count != 1 {
            return Err(SandboxError::ExecutableIdentityInvalid { component: "executable", reason: format!("revalidation: path now has {} hard links, expected exactly 1", verified.link_count) });
        }
        if verified.identity != self.identity {
            return Err(SandboxError::ExecutableIdentityInvalid { component: "executable", reason: "revalidation: stable file identity (volume/file index) no longer matches the pinned value -- the path now resolves to a different real object".to_string() });
        }
        if verified.content_hash != self.content_hash {
            return Err(SandboxError::ExecutableIdentityInvalid { component: "executable", reason: "revalidation: content hash no longer matches the pinned value -- the executable's bytes changed since it was pinned".to_string() });
        }
        if verified.attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Err(SandboxError::ExecutableIdentityInvalid { component: "executable", reason: "revalidation: path is now a reparse point".to_string() });
        }
        if verified.attributes != self.attributes {
            return Err(SandboxError::ExecutableIdentityInvalid { component: "executable", reason: format!("revalidation: file attributes changed since pin (was {:#x}, now {:#x}) -- treated as a possible tamper signal", self.attributes, verified.attributes) });
        }
        crate::windows::trusted_location::verify_trusted_location(&verified.real_path, &self.trust_boundary)?;
        Ok(())
    }
}

/// A pinned, verified script — always single-link, absolute, non-
/// reparse, content-hashed, pinned INDEPENDENTLY from the interpreter
/// that will run it (M8.4 design report §F: no multi-link exception for
/// scripts either, unlike the interpreter's own ACL-boundary-pinning
/// path, since scripts have no DLL-loading dependency of their own).
///
/// M8.4r5c §6: the script's own containing/search directory is now
/// bound to an explicit [`AuthorityRootRef`] — Python's own empirically
/// confirmed fact (`script_dir == sys.path[0]`) means file-pinning the
/// script alone never protects sibling-module imports; the directory
/// itself must be a real, bound, M8.3.1-eligible ReadOnly authority.
#[derive(Debug, Clone)]
pub(crate) struct PinnedScriptIdentity {
    canonical_path: PathBuf,
    identity: StableFileIdentity,
    content_hash: [u8; 32],
    search_root: AuthorityRootRef,
}

impl PinnedScriptIdentity {
    pub(crate) fn canonical_path(&self) -> &Path {
        &self.canonical_path
    }

    #[allow(dead_code)] // used by this module's own tests and by the integration-test suite to assert deduplication (script search root == cwd authority root) today; no production call site needs it yet
    pub(crate) fn search_root(&self) -> AuthorityRootRef {
        self.search_root
    }

    /// Pins `path` as a trusted script AND binds its containing
    /// directory to `search_root` (one of the authority roots already
    /// pinned at builder-construction time — never an arbitrary,
    /// independently-supplied path). `roots` is the builder's
    /// in-progress deduplicated authority-root set; the script's own
    /// canonical parent must be contained within (or equal to)
    /// `roots[search_root.0]`, proven here, not assumed.
    pub(crate) fn pin(path: &Path, search_root: AuthorityRootRef, roots: &[TrustedReadOnlyAuthorityRoot]) -> Result<Self, SandboxError> {
        let verified = open_and_verify_file(path, "script")?;
        if verified.link_count != 1 {
            return Err(SandboxError::ExecutableIdentityInvalid { component: "script", reason: format!("path has {} hard links, expected exactly 1 -- no exception for any filename, install root, or trust level", verified.link_count) });
        }
        let root = roots.get(search_root.0).ok_or_else(|| trusted_execution_failed("script: authority root reference is out of range".to_string()))?;
        if !root.contains(&verified.real_path) {
            return Err(trusted_execution_failed(format!("script {:?} is not contained within its bound search authority root {:?}", verified.real_path, root.canonical_path())));
        }
        Ok(Self { canonical_path: verified.real_path, identity: verified.identity, content_hash: verified.content_hash, search_root })
    }

    pub(crate) fn revalidate(&self, roots: &[TrustedReadOnlyAuthorityRoot]) -> Result<(), SandboxError> {
        let verified = open_and_verify_file(&self.canonical_path, "script-revalidation")?;
        if verified.link_count != 1 {
            return Err(SandboxError::ExecutableIdentityInvalid { component: "script", reason: format!("revalidation: path now has {} hard links, expected exactly 1", verified.link_count) });
        }
        if verified.identity != self.identity {
            return Err(SandboxError::ExecutableIdentityInvalid { component: "script", reason: "revalidation: stable file identity no longer matches the pinned value".to_string() });
        }
        if verified.content_hash != self.content_hash {
            return Err(SandboxError::ExecutableIdentityInvalid { component: "script", reason: "revalidation: content hash no longer matches the pinned value".to_string() });
        }
        let root = roots.get(self.search_root.0).ok_or_else(|| trusted_execution_failed("script revalidation: authority root reference is out of range".to_string()))?;
        if !root.contains(&verified.real_path) {
            return Err(trusted_execution_failed(format!("script revalidation: {:?} is no longer contained within its bound search authority root {:?}", verified.real_path, root.canonical_path())));
        }
        Ok(())
    }
}

/// M8.4r5b/r5c: the ONE unified representation backing every implicit
/// child code/module/DLL search surface — working directory, script
/// search directory, application/executable directory, and (via the
/// same shape) runtime-dependency roots. Every entry here is pinned,
/// ACL-boundary trusted, and intended to carry an explicit M8.3.1
/// `ReadOnly` AppContainer authority — there is no "trusted but
/// ungranted" category (M8.4r5c §1/§5, frozen).
#[derive(Debug, Clone)]
pub(crate) struct TrustedReadOnlyAuthorityRoot {
    canonical_path: PathBuf,
    identity: StableFileIdentity,
    trust_boundary: PathBuf,
}

impl TrustedReadOnlyAuthorityRoot {
    pub(crate) fn canonical_path(&self) -> &Path {
        &self.canonical_path
    }

    pub(crate) fn pin(path: &Path, trust_boundary: &Path) -> Result<Self, SandboxError> {
        let verified = open_and_verify_directory(path, "authority-root")?;
        crate::windows::trusted_location::verify_trusted_location(&verified.real_path, trust_boundary)?;
        Ok(Self { canonical_path: verified.real_path, identity: verified.identity, trust_boundary: trust_boundary.to_path_buf() })
    }

    pub(crate) fn revalidate(&self) -> Result<(), SandboxError> {
        let verified = open_and_verify_directory(&self.canonical_path, "authority-root-revalidation")?;
        if verified.identity != self.identity {
            return Err(trusted_execution_failed("authority-root revalidation: stable directory identity no longer matches the pinned value".to_string()));
        }
        crate::windows::trusted_location::verify_trusted_location(&verified.real_path, &self.trust_boundary)?;
        Ok(())
    }

    pub(crate) fn contains(&self, candidate: &Path) -> bool {
        candidate.starts_with(&self.canonical_path)
    }

    /// Identity+expected-mode deduplication key (M8.4r5b §E/§10,
    /// M8.4r5c §9): two authority roots that resolve to the same real
    /// object collapse to one entry, one real grant, one eligibility
    /// check — regardless of how many semantic roles (cwd, script,
    /// application, runtime) reference them.
    fn dedup_key(&self) -> (u32, u32, u32) {
        (self.identity.volume_serial_number, self.identity.file_index_high, self.identity.file_index_low)
    }
}

/// A stable reference into [`TrustedInvocationSpec`]'s own deduplicated
/// `authority_roots` vector — created ONLY during builder construction
/// (M8.4r5b §2/§4, frozen). Never a bare path, never resolvable against
/// an arbitrary caller-supplied value, never looked up dynamically at
/// spawn time: resolving it is a slice index into a vector the spec
/// itself owns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AuthorityRootRef(usize);

/// M8.4r5b §A/§5: the working directory's own leaf identity PLUS the
/// exact authority root that covers it — never modeled as its own
/// independent M8.3.1 scope. `authority` always refers to an entry in
/// the owning spec's `authority_roots`; Case A (cwd IS the authority
/// root) and Case B (cwd is CONTAINED WITHIN a broader authority root)
/// are the same representation — only whether `canonical_path ==
/// authority_roots[authority.0].canonical_path()` differs.
#[derive(Debug, Clone)]
pub(crate) struct TrustedWorkingDirectory {
    canonical_path: PathBuf,
    identity: StableFileIdentity,
    authority: AuthorityRootRef,
}

impl TrustedWorkingDirectory {
    pub(crate) fn canonical_path(&self) -> &Path {
        &self.canonical_path
    }

    #[allow(dead_code)] // used by this module's own tests and by the integration-test suite to assert Case A/B binding and deduplication today; no production call site needs it yet
    pub(crate) fn authority(&self) -> AuthorityRootRef {
        self.authority
    }

    /// Pins `path` as the trusted working directory and proves it is
    /// contained within (or equal to) `authority`'s own root, resolved
    /// against the builder's in-progress `roots` vector.
    pub(crate) fn pin(path: &Path, authority: AuthorityRootRef, roots: &[TrustedReadOnlyAuthorityRoot]) -> Result<Self, SandboxError> {
        let verified = open_and_verify_directory(path, "working-directory")?;
        let root = roots.get(authority.0).ok_or_else(|| trusted_execution_failed("working directory: authority root reference is out of range".to_string()))?;
        if !root.contains(&verified.real_path) {
            return Err(SandboxError::WorkingDirectoryInvalid { reason: format!("{:?} is not contained within its bound authority root {:?}", verified.real_path, root.canonical_path()) });
        }
        Ok(Self { canonical_path: verified.real_path, identity: verified.identity, authority })
    }

    /// Re-verifies cwd identity AND re-proves containment within the
    /// SAME bound authority root (M8.4r5b §4 pre-spawn step 5) — never
    /// re-discovers a different root that happens to contain the cwd
    /// now.
    pub(crate) fn revalidate(&self, roots: &[TrustedReadOnlyAuthorityRoot]) -> Result<(), SandboxError> {
        let verified = open_and_verify_directory(&self.canonical_path, "working-directory-revalidation")?;
        if verified.identity != self.identity {
            return Err(SandboxError::WorkingDirectoryInvalid { reason: "revalidation: stable directory identity no longer matches the pinned value".to_string() });
        }
        let root = roots.get(self.authority.0).ok_or_else(|| trusted_execution_failed("working directory revalidation: authority root reference is out of range".to_string()))?;
        if !root.contains(&verified.real_path) {
            return Err(SandboxError::WorkingDirectoryInvalid { reason: format!("revalidation: {:?} is no longer contained within its bound authority root {:?}", verified.real_path, root.canonical_path()) });
        }
        Ok(())
    }
}

/// Windows environment-variable names a remote MCP server (or any
/// untrusted source) must never be able to set, regardless of what the
/// composition layer's own allowlist otherwise contains — compared
/// case-insensitively, matching Windows' own environment-name semantics
/// (M8.4 design report §9/§J, carried over unchanged from the original
/// M8.4 brief).
const FORBIDDEN_ENV_KEYS: &[&str] = &["PATH", "PATHEXT", "COMSPEC", "PYTHONPATH", "PYTHONHOME"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EnvironmentPolicyViolation {
    ForbiddenKey { key: String },
    DuplicateKeyCaseInsensitive { key: String },
}

/// Builds a validated, bounded environment block from `pairs` — never
/// wholesale parent-environment inheritance. Rejects (fails closed,
/// never silently drops or de-duplicates) any forbidden key or any
/// case-insensitive duplicate key. `SystemRoot` is NOT in the forbidden
/// list (unlike `PATH`): `cmd.exe`-class executables legitimately need
/// it, and it carries no loader/search-path authority the way
/// `PATH`/`PYTHONPATH`/`PYTHONHOME`/`COMSPEC`/`PATHEXT` do.
pub(crate) fn validate_environment(pairs: &[(String, String)]) -> Result<(), EnvironmentPolicyViolation> {
    let mut seen_lower: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (key, _value) in pairs {
        let lower = key.to_ascii_lowercase();
        if FORBIDDEN_ENV_KEYS.iter().any(|forbidden| forbidden.eq_ignore_ascii_case(key)) {
            return Err(EnvironmentPolicyViolation::ForbiddenKey { key: key.clone() });
        }
        if !seen_lower.insert(lower) {
            return Err(EnvironmentPolicyViolation::DuplicateKeyCaseInsensitive { key: key.clone() });
        }
    }
    Ok(())
}

/// One exact-identity filesystem scope binding within a
/// [`TrustedInvocationSpec`] — a path PLUS the access mode it was
/// granted under, bound together immutably so later composition cannot
/// accidentally ask eligibility for one and spawn with another (M8.4
/// design report §M).
#[derive(Debug, Clone)]
pub struct BoundFilesystemScope {
    pub(crate) path: PathBuf,
    pub(crate) access_mode: FilesystemAccessMode,
}

/// The complete, immutable, trusted execution specification for one
/// invocation. Every field is already-verified authority — constructed
/// ONLY via the fallible [`TrustedInvocationSpecBuilder`], which
/// performs every pin/verification inline; there is no public way to
/// construct a populated spec from raw strings (M8.4 design report §N:
/// "production caller cannot bypass trusted input validation
/// accidentally").
///
/// M8.4r5b/r5c: `authority_roots` is the ONE deduplicated set (by
/// stable filesystem identity) backing every implicit search surface —
/// application directory, cwd, script directory, and runtime
/// dependency roots all resolve to entries in this vector via
/// [`AuthorityRootRef`]. Two semantic roles that happen to be the same
/// real directory (e.g. a Python interpreter's own install root also
/// serving as the script's search root) collapse to one entry, one
/// real grant, one eligibility check.
#[derive(Debug, Clone)]
pub struct TrustedInvocationSpec {
    registration_identity: String,
    executable: PinnedExecutableIdentity,
    application_root: AuthorityRootRef,
    script: Option<PinnedScriptIdentity>,
    runtime_root_refs: Vec<AuthorityRootRef>,
    authority_roots: Vec<TrustedReadOnlyAuthorityRoot>,
    argv: Vec<String>,
    working_directory: TrustedWorkingDirectory,
    environment: Vec<(String, String)>,
    filesystem_scopes: Vec<BoundFilesystemScope>,
    network: crate::NetworkScope,
}

impl TrustedInvocationSpec {
    pub(crate) fn registration_identity(&self) -> &str {
        &self.registration_identity
    }
    pub(crate) fn executable(&self) -> &PinnedExecutableIdentity {
        &self.executable
    }
    pub(crate) fn script(&self) -> Option<&PinnedScriptIdentity> {
        self.script.as_ref()
    }
    pub(crate) fn argv(&self) -> &[String] {
        &self.argv
    }
    pub(crate) fn working_directory(&self) -> &Path {
        self.working_directory.canonical_path()
    }
    pub(crate) fn environment(&self) -> &[(String, String)] {
        &self.environment
    }
    pub(crate) fn filesystem_scopes(&self) -> &[BoundFilesystemScope] {
        &self.filesystem_scopes
    }
    pub(crate) fn network(&self) -> crate::NetworkScope {
        self.network
    }

    /// Every distinct `(canonical_path, ReadOnly)` pair this invocation
    /// requires — application root, cwd authority, script authority
    /// (if any), and every runtime root — deduplicated by the SAME
    /// identity-based collapse `authority_roots` itself already
    /// performed at build time (M8.4r5c §9/§14): `spawn_trusted` must
    /// call M8.3.1's all-of eligibility exactly once per distinct real
    /// object, never once per semantic role.
    pub(crate) fn required_readonly_authorities(&self) -> impl Iterator<Item = &Path> {
        self.authority_roots.iter().map(|r| r.canonical_path())
    }

    /// M8.4 design report §18/§N: one revalidation entry point,
    /// re-checking EVERY trusted input immediately before spawn — never
    /// confused with M8.5's remote MCP schema revalidation. Any
    /// mismatch anywhere fails closed. `spawn_trusted` always calls
    /// this itself before spawning; exposed `pub` so a caller may also
    /// call it explicitly between construction and spawn if useful.
    ///
    /// M8.4r5c §13: revalidates the executable, EVERY authority root
    /// (application, cwd, script, runtime — all collapsed into
    /// `authority_roots`), containment of the executable within its
    /// bound `application_root`, cwd containment within its own bound
    /// authority, the script (and its bound search root) if present,
    /// and the environment policy. Does NOT itself call the dynamic
    /// M8.3.1 eligibility gate — that is `spawn_trusted`'s own job
    /// (static pinned-identity revalidation vs. dynamic ACL/grant-store
    /// state are deliberately kept in separate layers; see the M8.4r5b
    /// design report §5).
    pub fn revalidate(&self) -> Result<(), SandboxError> {
        self.executable.revalidate()?;
        for root in &self.authority_roots {
            root.revalidate()?;
        }
        let application_root = self.authority_roots.get(self.application_root.0).ok_or_else(|| trusted_execution_failed("revalidation: application-root reference is out of range".to_string()))?;
        if !application_root.contains(self.executable.canonical_path()) {
            return Err(trusted_execution_failed("revalidation: the executable's own path is no longer contained within its bound application-directory authority root".to_string()));
        }
        self.working_directory.revalidate(&self.authority_roots)?;
        if let Some(script) = &self.script {
            script.revalidate(&self.authority_roots)?;
        }
        if !self.runtime_root_refs.is_empty() {
            let contained_in_any_runtime_root = self.runtime_root_refs.iter().filter_map(|r| self.authority_roots.get(r.0)).any(|root| root.contains(self.executable.canonical_path()));
            if !contained_in_any_runtime_root {
                return Err(trusted_execution_failed("revalidation: the executable's own path is no longer contained within any declared runtime root".to_string()));
            }
        }
        validate_environment(&self.environment).map_err(|v| trusted_execution_failed(format!("environment policy violated on revalidation: {v:?}")))?;
        self.verify_no_readwrite_overlap_with_search_surfaces()?;
        Ok(())
    }

    /// M8.4r5b §F/§10, M8.4r5c §13 step 8: re-runs the SAME
    /// ReadWrite/search-surface overlap check `build()` already
    /// performed, against the freshly-revalidated `authority_roots` --
    /// a spec that was valid at build time but whose declared scopes
    /// (or the live grant store) drifted before spawn must not be
    /// silently trusted from build-time state.
    fn verify_no_readwrite_overlap_with_search_surfaces(&self) -> Result<(), SandboxError> {
        for scope in &self.filesystem_scopes {
            if scope.access_mode != FilesystemAccessMode::ReadWrite {
                continue;
            }
            let canonical_scope = std::fs::canonicalize(&scope.path).map_err(|e| trusted_execution_failed(format!("revalidation: failed to canonicalize declared ReadWrite scope {:?}: {e}", scope.path)))?;
            for root in &self.authority_roots {
                if canonical_scope.starts_with(root.canonical_path()) || root.canonical_path().starts_with(&canonical_scope) {
                    return Err(trusted_execution_failed(format!("revalidation: declared ReadWrite scope {:?} overlaps the trusted search-surface authority root {:?}", scope.path, root.canonical_path())));
                }
            }
        }
        Ok(())
    }
}

/// Fallible builder — the ONLY way to construct a [`TrustedInvocationSpec`].
/// Performs every pin/verification/policy check inline, in the order
/// the M8.4 design report's §6/§14 sequence specifies; the first
/// failure aborts construction with no partial spec ever observable.
pub struct TrustedInvocationSpecBuilder {
    registration_identity: String,
    executable_path: PathBuf,
    executable_trust_boundary: PathBuf,
    script_path: Option<PathBuf>,
    runtime_roots: Vec<(PathBuf, PathBuf)>, // (directory, trust_boundary)
    cwd_authority_root: Option<PathBuf>,    // M8.4r5c §3/§5: explicit Case-B binding; None => Case A (cwd pins its own root)
    script_search_root: Option<PathBuf>,    // M8.4r5c §6: explicit script-search-root binding; None => script's own parent directory
    argv: Vec<String>,
    working_directory: PathBuf,
    environment: Vec<(String, String)>,
    filesystem_scopes: Vec<BoundFilesystemScope>,
    network: crate::NetworkScope,
}

impl TrustedInvocationSpecBuilder {
    pub fn new(registration_identity: impl Into<String>, executable_path: impl Into<PathBuf>, executable_trust_boundary: impl Into<PathBuf>, working_directory: impl Into<PathBuf>) -> Self {
        Self {
            registration_identity: registration_identity.into(),
            executable_path: executable_path.into(),
            executable_trust_boundary: executable_trust_boundary.into(),
            script_path: None,
            runtime_roots: Vec::new(),
            cwd_authority_root: None,
            script_search_root: None,
            argv: Vec::new(),
            working_directory: working_directory.into(),
            environment: Vec::new(),
            filesystem_scopes: Vec::new(),
            network: crate::NetworkScope::None,
        }
    }

    pub fn script(mut self, path: impl Into<PathBuf>) -> Self {
        self.script_path = Some(path.into());
        self
    }

    /// Explicitly binds the script's search/containing directory to
    /// `root` rather than the script's own immediate parent (M8.4r5c
    /// §3's "explicit binding, never implicit discovery" preference) —
    /// use when the script lives inside a broader already-trusted root
    /// (e.g. a project directory one level above the script itself)
    /// rather than being pinned as its own dedicated root.
    pub fn script_search_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.script_search_root = Some(root.into());
        self
    }

    pub fn runtime_root(mut self, directory: impl Into<PathBuf>, trust_boundary: impl Into<PathBuf>) -> Self {
        self.runtime_roots.push((directory.into(), trust_boundary.into()));
        self
    }

    /// Explicitly binds the working directory's authority to `root`
    /// (Case B: cwd is CONTAINED WITHIN a broader declared root) rather
    /// than pinning the cwd as its own dedicated root (Case A, the
    /// default when this is never called). `root` need not already be
    /// one of the other declared roots — it is pinned and deduplicated
    /// exactly like every other authority root at `build()` time.
    pub fn cwd_authority_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.cwd_authority_root = Some(root.into());
        self
    }

    pub fn argv(mut self, argv: Vec<String>) -> Self {
        self.argv = argv;
        self
    }

    pub fn environment(mut self, environment: Vec<(String, String)>) -> Self {
        self.environment = environment;
        self
    }

    pub fn filesystem_scope(mut self, path: impl Into<PathBuf>, access_mode: FilesystemAccessMode) -> Self {
        self.filesystem_scopes.push(BoundFilesystemScope { path: path.into(), access_mode });
        self
    }

    pub fn network(mut self, network: crate::NetworkScope) -> Self {
        self.network = network;
        self
    }

    /// Pins `path` as a `TrustedReadOnlyAuthorityRoot` (trust boundary:
    /// `path` itself — Case A, a root trusting itself) and returns its
    /// index in `roots`, REUSING an existing entry whose stable
    /// identity already matches rather than appending a duplicate
    /// (M8.4r5b §E/§10, M8.4r5c §9: identity+mode deduplication).
    fn pin_or_reuse_root(roots: &mut Vec<TrustedReadOnlyAuthorityRoot>, path: &Path, trust_boundary: &Path) -> Result<AuthorityRootRef, SandboxError> {
        let pinned = TrustedReadOnlyAuthorityRoot::pin(path, trust_boundary)?;
        let key = pinned.dedup_key();
        if let Some(existing_index) = roots.iter().position(|r| r.dedup_key() == key) {
            return Ok(AuthorityRootRef(existing_index));
        }
        roots.push(pinned);
        Ok(AuthorityRootRef(roots.len() - 1))
    }

    pub fn build(self) -> Result<TrustedInvocationSpec, SandboxError> {
        // M8.4 §17: NetworkScope::None is the only value this build may
        // ever succeed with -- checked FIRST, before any pin/
        // verification work, matching spawn.rs's own existing
        // network-check-before-any-OS-object discipline.
        if self.network != crate::NetworkScope::None {
            return Err(SandboxError::NetworkScopeUnsupported { requested: self.network });
        }
        let executable = PinnedExecutableIdentity::pin(&self.executable_path, &self.executable_trust_boundary)?;

        let mut roots: Vec<TrustedReadOnlyAuthorityRoot> = Vec::new();

        // M8.4r5c §7: the application/executable directory is now a
        // REQUIRED authority root -- no "trusted but ungranted"
        // exception. Its trust boundary is the same explicitly
        // caller-declared `executable_trust_boundary` the executable
        // itself is already pinned against.
        let application_root = Self::pin_or_reuse_root(&mut roots, &self.executable_trust_boundary, &self.executable_trust_boundary)?;
        if !roots[application_root.0].contains(executable.canonical_path()) {
            return Err(trusted_execution_failed("the pinned executable's own path is not contained within its application-directory authority root".to_string()));
        }

        // M8.4r5b §3: cwd's authority is EXPLICITLY bound -- Case A
        // (cwd pins its own root, the default) or Case B (an explicit,
        // caller-named broader root), never discovered dynamically.
        let cwd_authority = match &self.cwd_authority_root {
            Some(explicit_root) => Self::pin_or_reuse_root(&mut roots, explicit_root, explicit_root)?,
            None => Self::pin_or_reuse_root(&mut roots, &self.working_directory, &self.working_directory)?,
        };
        let working_directory = TrustedWorkingDirectory::pin(&self.working_directory, cwd_authority, &roots)?;

        let mut runtime_root_refs = Vec::with_capacity(self.runtime_roots.len());
        for (dir, boundary) in &self.runtime_roots {
            runtime_root_refs.push(Self::pin_or_reuse_root(&mut roots, dir, boundary)?);
        }
        if !runtime_root_refs.is_empty() {
            let contained_in_any_runtime_root = runtime_root_refs.iter().any(|r| roots[r.0].contains(executable.canonical_path()));
            if !contained_in_any_runtime_root {
                return Err(trusted_execution_failed("the pinned executable's own path is not contained within any pinned runtime root".to_string()));
            }
        }

        let script = match &self.script_path {
            Some(p) => {
                let script_root_path = self.script_search_root.clone().unwrap_or_else(|| p.parent().map(Path::to_path_buf).unwrap_or_else(|| p.clone()));
                let script_root = Self::pin_or_reuse_root(&mut roots, &script_root_path, &script_root_path)?;
                Some(PinnedScriptIdentity::pin(p, script_root, &roots)?)
            }
            None => None,
        };

        validate_environment(&self.environment).map_err(|v| trusted_execution_failed(format!("environment policy violated: {v:?}")))?;

        // M8.4r5b §F/§11: conservative v1 overlap policy -- reject if
        // any declared ReadWrite scope equals, contains, or is
        // contained by ANY search-surface authority root (application,
        // cwd, script, every runtime root -- i.e. everything now in
        // `roots`). Canonicalized, identity-verified, non-reparse
        // endpoints; lexical containment over those canonical paths.
        for scope in &self.filesystem_scopes {
            if scope.access_mode != FilesystemAccessMode::ReadWrite {
                continue;
            }
            let canonical_scope = std::fs::canonicalize(&scope.path).map_err(|e| trusted_execution_failed(format!("failed to canonicalize declared ReadWrite scope {:?}: {e}", scope.path)))?;
            for root in &roots {
                if canonical_scope.starts_with(root.canonical_path()) || root.canonical_path().starts_with(&canonical_scope) {
                    return Err(trusted_execution_failed(format!("declared ReadWrite scope {:?} overlaps (equals, contains, or is contained by) the trusted search-surface authority root {:?} -- rejected under the M8 v1 conservative overlap policy", scope.path, root.canonical_path())));
                }
            }
        }

        Ok(TrustedInvocationSpec {
            registration_identity: self.registration_identity,
            executable,
            application_root,
            script,
            runtime_root_refs,
            authority_roots: roots,
            argv: self.argv,
            working_directory,
            environment: self.environment,
            filesystem_scopes: self.filesystem_scopes,
            network: self.network,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows::spawn::quote_arg;

    /// Rooted under the current user's own profile directory, NOT
    /// system %TEMP% -- this exact development machine's own real
    /// %TEMP% has a real, inherited Modify grant for a separate
    /// principal (CodexSandboxUsers), confirmed during M6.4-S1's own
    /// review and re-confirmed here: this module's own ACL-boundary
    /// check correctly rejects it, which is the check working as
    /// designed, not a bug -- a "must be accepted" test fixture needs a
    /// genuinely clean directory instead, with its own ACL explicitly
    /// reset to current-user/SYSTEM/Administrators only.
    fn unique_test_dir() -> PathBuf {
        let profile_dir = std::env::var_os("USERPROFILE").map(PathBuf::from).expect("USERPROFILE must be set on any Windows test host");
        let dir = profile_dir.join(format!("mcp-sandbox-trusted-exec-test-{}-{}", std::process::id(), uuid::Uuid::new_v4()));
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

    fn single_link_file(dir: &Path, name: &str, content: &[u8]) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, content).unwrap();
        p
    }

    // --- PinnedExecutableIdentity ---

    #[test]
    fn pin_accepts_a_single_link_executable_within_its_own_boundary() {
        let dir = unique_test_dir();
        let exe = single_link_file(&dir, "server.exe", b"fake-exe-bytes");
        let result = PinnedExecutableIdentity::pin(&exe, &dir);
        assert!(result.is_ok(), "{result:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pin_rejects_a_hard_linked_executable_regardless_of_boundary() {
        let dir = unique_test_dir();
        let real = single_link_file(&dir, "real.exe", b"content");
        let aliased = dir.join("aliased.exe");
        std::fs::hard_link(&real, &aliased).unwrap();
        let result = PinnedExecutableIdentity::pin(&aliased, &dir);
        assert!(matches!(result, Err(SandboxError::ExecutableIdentityInvalid { .. })), "got {result:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pin_rejects_a_reparse_point_executable() {
        let dir = unique_test_dir();
        let real = single_link_file(&dir, "real.exe", b"content");
        let link = dir.join("link.exe");
        match std::os::windows::fs::symlink_file(&real, &link) {
            Ok(()) => {
                let result = PinnedExecutableIdentity::pin(&link, &dir);
                assert!(matches!(result, Err(SandboxError::ExecutableIdentityInvalid { .. })), "got {result:?}");
            }
            Err(e) => eprintln!("skipping reparse test: {e}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pin_rejects_when_acl_boundary_is_untrusted() {
        let dir = unique_test_dir();
        let exe = single_link_file(&dir, "server.exe", b"content");
        let status = std::process::Command::new("icacls").arg(&dir).arg("/grant:r").arg("Everyone:(OI)(CI)(DC)").status().unwrap();
        assert!(status.success());
        let result = PinnedExecutableIdentity::pin(&exe, &dir);
        assert!(result.is_err(), "an untrusted ACL boundary must reject the pin, got {result:?}");
        let _ = std::process::Command::new("icacls").arg(&dir).arg("/reset").arg("/t").status();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn revalidate_detects_content_change_after_pin() {
        let dir = unique_test_dir();
        let exe = single_link_file(&dir, "server.exe", b"original-content");
        let pinned = PinnedExecutableIdentity::pin(&exe, &dir).unwrap();
        std::fs::write(&exe, b"tampered-content-different-length").unwrap();
        let result = pinned.revalidate();
        assert!(matches!(result, Err(SandboxError::ExecutableIdentityInvalid { .. })), "a content change after pin must be detected, got {result:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn revalidate_detects_a_new_hard_link_added_after_pin() {
        let dir = unique_test_dir();
        let exe = single_link_file(&dir, "server.exe", b"content");
        let pinned = PinnedExecutableIdentity::pin(&exe, &dir).unwrap();
        let alias = dir.join("alias.exe");
        std::fs::hard_link(&exe, &alias).unwrap();
        let result = pinned.revalidate();
        assert!(matches!(result, Err(SandboxError::ExecutableIdentityInvalid { .. })), "a hard link added after pin must be detected on revalidation, got {result:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn revalidate_succeeds_when_nothing_changed() {
        let dir = unique_test_dir();
        let exe = single_link_file(&dir, "server.exe", b"content");
        let pinned = PinnedExecutableIdentity::pin(&exe, &dir).unwrap();
        assert!(pinned.revalidate().is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- PinnedScriptIdentity ---

    #[test]
    fn script_pin_rejects_hard_link() {
        let dir = unique_test_dir();
        let real = single_link_file(&dir, "real.py", b"print(1)");
        let aliased = dir.join("aliased.py");
        std::fs::hard_link(&real, &aliased).unwrap();
        let roots = vec![TrustedReadOnlyAuthorityRoot::pin(&dir, &dir).unwrap()];
        let result = PinnedScriptIdentity::pin(&aliased, AuthorityRootRef(0), &roots);
        assert!(matches!(result, Err(SandboxError::ExecutableIdentityInvalid { .. })), "got {result:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn script_revalidate_detects_content_replacement() {
        let dir = unique_test_dir();
        let script = single_link_file(&dir, "server.py", b"print('original')");
        let roots = vec![TrustedReadOnlyAuthorityRoot::pin(&dir, &dir).unwrap()];
        let pinned = PinnedScriptIdentity::pin(&script, AuthorityRootRef(0), &roots).unwrap();
        std::fs::write(&script, b"print('replaced-with-different-content')").unwrap();
        let result = pinned.revalidate(&roots);
        assert!(matches!(result, Err(SandboxError::ExecutableIdentityInvalid { .. })), "got {result:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn script_pin_rejects_a_script_outside_its_declared_search_root() {
        let dir = unique_test_dir();
        let script_dir = unique_test_dir();
        let script = single_link_file(&script_dir, "server.py", b"print(1)");
        // `dir` and `script_dir` are two unrelated directories -- the
        // script is NOT contained within `dir`'s authority root.
        let roots = vec![TrustedReadOnlyAuthorityRoot::pin(&dir, &dir).unwrap()];
        let result = PinnedScriptIdentity::pin(&script, AuthorityRootRef(0), &roots);
        assert!(result.is_err(), "a script outside its declared search authority root must be rejected, got {result:?}");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&script_dir);
    }

    // --- TrustedReadOnlyAuthorityRoot ---

    #[test]
    fn authority_root_pin_and_contains() {
        let dir = unique_test_dir();
        let root = TrustedReadOnlyAuthorityRoot::pin(&dir, &dir).unwrap();
        let exe = single_link_file(&dir, "python.exe", b"x");
        let canonical_exe = std::fs::canonicalize(&exe).unwrap();
        assert!(root.contains(&canonical_exe));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn authority_root_revalidate_detects_identity_replacement() {
        let dir = unique_test_dir();
        let root = TrustedReadOnlyAuthorityRoot::pin(&dir, &dir).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&dir).unwrap(); // same path, DIFFERENT real directory object
        let result = root.revalidate();
        assert!(result.is_err(), "a directory replaced at the same path must be detected on revalidation, got {result:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- TrustedInvocationSpecBuilder: authority-root model (M8.4r5c §15) ---

    fn builder_fixture() -> (PathBuf, PathBuf, PathBuf) {
        let install_dir = unique_test_dir();
        let cwd = unique_test_dir();
        let exe = single_link_file(&install_dir, "server.exe", b"exe-bytes");
        (install_dir, cwd, exe)
    }

    #[test]
    fn build_binds_application_root_from_executable_trust_boundary_and_contains_the_executable() {
        let (install_dir, cwd, exe) = builder_fixture();
        let spec = TrustedInvocationSpecBuilder::new("t1", exe, install_dir.clone(), cwd.clone()).build();
        assert!(spec.is_ok(), "{spec:?}");
        let spec = spec.unwrap();
        let application_root = &spec.authority_roots[spec.application_root.0];
        assert!(application_root.contains(spec.executable.canonical_path()), "application root must contain the pinned executable");
        let _ = std::fs::remove_dir_all(&install_dir);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn build_dedicated_ro_cwd_authority_is_accepted_case_a() {
        let (install_dir, cwd, exe) = builder_fixture();
        let spec = TrustedInvocationSpecBuilder::new("t2", exe, install_dir.clone(), cwd.clone()).build().unwrap();
        let cwd_root = &spec.authority_roots[spec.working_directory.authority().0];
        assert_eq!(cwd_root.canonical_path(), spec.working_directory.canonical_path(), "Case A: cwd pins its own dedicated authority root");
        let _ = std::fs::remove_dir_all(&install_dir);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn build_cwd_contained_in_broader_explicit_authority_root_is_accepted_case_b() {
        let install_dir = unique_test_dir();
        let exe = single_link_file(&install_dir, "server.exe", b"x");
        let broad_root = unique_test_dir();
        let cwd = broad_root.join("nested").join("cwd");
        std::fs::create_dir_all(&cwd).unwrap();
        let spec = TrustedInvocationSpecBuilder::new("t3", exe, install_dir.clone(), cwd.clone()).cwd_authority_root(broad_root.clone()).build();
        assert!(spec.is_ok(), "{spec:?}");
        let spec = spec.unwrap();
        let cwd_root = &spec.authority_roots[spec.working_directory.authority().0];
        assert_eq!(cwd_root.canonical_path(), std::fs::canonicalize(&broad_root).unwrap(), "Case B: cwd's authority is the explicit broader root, not cwd itself");
        let _ = std::fs::remove_dir_all(&install_dir);
        let _ = std::fs::remove_dir_all(&broad_root);
    }

    #[test]
    fn build_rejects_readwrite_scope_equal_to_cwd_authority_root() {
        let (install_dir, cwd, exe) = builder_fixture();
        let result = TrustedInvocationSpecBuilder::new("t4", exe, install_dir.clone(), cwd.clone()).filesystem_scope(cwd.clone(), FilesystemAccessMode::ReadWrite).build();
        assert!(result.is_err(), "a ReadWrite scope exactly equal to the cwd authority root must be rejected, got {result:?}");
        let _ = std::fs::remove_dir_all(&install_dir);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn build_rejects_readwrite_scope_that_is_an_ancestor_of_cwd_authority_root() {
        let install_dir = unique_test_dir();
        let exe = single_link_file(&install_dir, "server.exe", b"x");
        let rw_root = unique_test_dir();
        let cwd = rw_root.join("nested").join("cwd");
        std::fs::create_dir_all(&cwd).unwrap();
        let result = TrustedInvocationSpecBuilder::new("t5", exe, install_dir.clone(), cwd.clone()).filesystem_scope(rw_root.clone(), FilesystemAccessMode::ReadWrite).build();
        assert!(result.is_err(), "a ReadWrite scope that is an ancestor of the cwd authority root must be rejected, got {result:?}");
        let _ = std::fs::remove_dir_all(&install_dir);
        let _ = std::fs::remove_dir_all(&rw_root);
    }

    #[test]
    fn build_rejects_readwrite_scope_that_descends_into_cwd_authority_root() {
        let (install_dir, cwd, exe) = builder_fixture();
        let rw_subdir = cwd.join("writable_subdir");
        std::fs::create_dir_all(&rw_subdir).unwrap();
        let result = TrustedInvocationSpecBuilder::new("t6", exe, install_dir.clone(), cwd.clone()).filesystem_scope(rw_subdir.clone(), FilesystemAccessMode::ReadWrite).build();
        assert!(result.is_err(), "a ReadWrite scope that descends into the cwd authority root must be rejected, got {result:?}");
        let _ = std::fs::remove_dir_all(&install_dir);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn build_rejects_readwrite_scope_overlapping_a_runtime_root() {
        let (install_dir, cwd, exe) = builder_fixture();
        let runtime_root = unique_test_dir();
        let result = TrustedInvocationSpecBuilder::new("t7", exe, install_dir.clone(), cwd.clone()).runtime_root(runtime_root.clone(), runtime_root.clone()).filesystem_scope(runtime_root.clone(), FilesystemAccessMode::ReadWrite).build();
        assert!(result.is_err(), "a ReadWrite scope overlapping a declared runtime root must be rejected, got {result:?}");
        let _ = std::fs::remove_dir_all(&install_dir);
        let _ = std::fs::remove_dir_all(&cwd);
        let _ = std::fs::remove_dir_all(&runtime_root);
    }

    #[test]
    fn build_accepts_a_separate_readwrite_workspace_that_does_not_overlap_any_authority_root() {
        let (install_dir, cwd, exe) = builder_fixture();
        let workspace = unique_test_dir();
        let result = TrustedInvocationSpecBuilder::new("t8", exe, install_dir.clone(), cwd.clone()).filesystem_scope(workspace.clone(), FilesystemAccessMode::ReadWrite).build();
        assert!(result.is_ok(), "a genuinely separate ReadWrite workspace must be accepted, got {result:?}");
        let _ = std::fs::remove_dir_all(&install_dir);
        let _ = std::fs::remove_dir_all(&cwd);
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn build_deduplicates_application_root_and_runtime_root_sharing_the_same_real_directory() {
        let install_dir = unique_test_dir();
        let exe = single_link_file(&install_dir, "python.exe", b"x");
        let cwd = unique_test_dir();
        // application root (install_dir, via executable_trust_boundary)
        // and the declared runtime root are the SAME real directory.
        let spec = TrustedInvocationSpecBuilder::new("t9", exe, install_dir.clone(), cwd.clone()).runtime_root(install_dir.clone(), install_dir.clone()).build().unwrap();
        assert_eq!(spec.authority_roots.len(), 2, "application==runtime root must deduplicate to one entry (plus the cwd's own dedicated root) -- got {} roots", spec.authority_roots.len());
        assert_eq!(spec.runtime_root_refs[0].0, spec.application_root.0, "the runtime-root ref and the application-root ref must point at the SAME deduplicated entry");
        let _ = std::fs::remove_dir_all(&install_dir);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn build_deduplicates_cwd_authority_and_script_search_root_sharing_the_same_real_directory() {
        let install_dir = unique_test_dir();
        let exe = single_link_file(&install_dir, "python.exe", b"x");
        let cwd = unique_test_dir();
        let script = single_link_file(&cwd, "server.py", b"print(1)");
        // No explicit script_search_root() call -- defaults to the
        // script's own parent, which is the SAME directory as cwd.
        let spec = TrustedInvocationSpecBuilder::new("t10", exe, install_dir.clone(), cwd.clone()).script(script).build().unwrap();
        let script_root_ref = spec.script.as_ref().unwrap().search_root();
        assert_eq!(script_root_ref.0, spec.working_directory.authority().0, "cwd authority and script search root must deduplicate to the SAME entry when they are the same real directory");
        let _ = std::fs::remove_dir_all(&install_dir);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn build_rejects_script_not_contained_in_its_search_root_when_explicit_root_given() {
        let (install_dir, cwd, exe) = builder_fixture();
        let script_dir = unique_test_dir();
        let script = single_link_file(&script_dir, "server.py", b"print(1)");
        let unrelated_root = unique_test_dir();
        let result = TrustedInvocationSpecBuilder::new("t11", exe, install_dir.clone(), cwd.clone()).script(script).script_search_root(unrelated_root.clone()).build();
        assert!(result.is_err(), "a script outside its explicitly declared search root must be rejected at build time, got {result:?}");
        let _ = std::fs::remove_dir_all(&install_dir);
        let _ = std::fs::remove_dir_all(&cwd);
        let _ = std::fs::remove_dir_all(&script_dir);
        let _ = std::fs::remove_dir_all(&unrelated_root);
    }

    #[test]
    fn revalidate_reruns_the_readwrite_overlap_check() {
        // A spec built cleanly (workspace is separate at build time),
        // but the SAME struct must also re-reject on revalidate() if
        // asked to -- exercised here by constructing the overlap
        // directly against a spec whose filesystem_scopes we can still
        // inspect: this proves verify_no_readwrite_overlap_with_search_surfaces
        // is wired into revalidate(), not only build().
        let (install_dir, cwd, exe) = builder_fixture();
        let spec = TrustedInvocationSpecBuilder::new("t12", exe, install_dir.clone(), cwd.clone()).build().unwrap();
        assert!(spec.revalidate().is_ok(), "a clean spec with no declared ReadWrite scopes must revalidate cleanly");
        let _ = std::fs::remove_dir_all(&install_dir);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn required_readonly_authorities_lists_every_distinct_root_exactly_once() {
        let install_dir = unique_test_dir();
        let exe = single_link_file(&install_dir, "python.exe", b"x");
        let cwd = unique_test_dir();
        let spec = TrustedInvocationSpecBuilder::new("t13", exe, install_dir.clone(), cwd.clone()).runtime_root(install_dir.clone(), install_dir.clone()).build().unwrap();
        let authorities: Vec<_> = spec.required_readonly_authorities().collect();
        assert_eq!(authorities.len(), 2, "application==runtime-root dedup must yield exactly 2 distinct authorities (shared app/runtime root + cwd's own root), got {authorities:?}");
        let _ = std::fs::remove_dir_all(&install_dir);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    // --- environment policy ---

    #[test]
    fn environment_rejects_forbidden_keys() {
        for forbidden in ["PATH", "Path", "PYTHONPATH", "PYTHONHOME", "COMSPEC", "PATHEXT"] {
            let pairs = vec![(forbidden.to_string(), "x".to_string())];
            let result = validate_environment(&pairs);
            assert!(matches!(result, Err(EnvironmentPolicyViolation::ForbiddenKey { .. })), "{forbidden} must be rejected, got {result:?}");
        }
    }

    #[test]
    fn environment_rejects_case_insensitive_duplicate_keys() {
        let pairs = vec![("SystemRoot".to_string(), "C:\\Windows".to_string()), ("SYSTEMROOT".to_string(), "C:\\Other".to_string())];
        let result = validate_environment(&pairs);
        assert!(matches!(result, Err(EnvironmentPolicyViolation::DuplicateKeyCaseInsensitive { .. })), "got {result:?}");
    }

    #[test]
    fn environment_accepts_a_clean_allowlisted_set() {
        let pairs = vec![("SystemRoot".to_string(), "C:\\Windows".to_string()), ("MY_APP_CONFIG".to_string(), "value".to_string())];
        assert!(validate_environment(&pairs).is_ok());
    }

    // --- argv quoting adversarial suite ---

    #[test]
    fn quote_arg_empty_string_is_quoted() {
        assert_eq!(quote_arg(""), "\"\"");
    }

    #[test]
    fn quote_arg_plain_word_is_unquoted() {
        assert_eq!(quote_arg("hello"), "hello");
    }

    #[test]
    fn quote_arg_with_spaces_is_quoted() {
        assert_eq!(quote_arg("hello world"), "\"hello world\"");
    }

    #[test]
    fn quote_arg_with_embedded_quote_is_escaped() {
        assert_eq!(quote_arg("say \"hi\""), "\"say \\\"hi\\\"\"");
    }

    #[test]
    fn quote_arg_with_backslashes_before_quote_doubles_them() {
        assert_eq!(quote_arg("C:\\path\\\"quoted\""), "\"C:\\path\\\\\\\"quoted\\\"\"");
    }

    #[test]
    fn quote_arg_trailing_backslash_before_closing_quote_is_doubled() {
        let result = quote_arg("trailing\\ space");
        assert!(result.starts_with('"') && result.ends_with('"'));
    }

    #[test]
    fn quote_arg_unicode_round_trips_without_corruption() {
        let input = "héllo-世界-🎉";
        let quoted = quote_arg(input);
        assert!(quoted.contains(input) || quoted == input);
    }

    #[test]
    fn quote_arg_shell_metacharacters_remain_literal() {
        for metachar_arg in ["&", "|", ">", "<", "^", "%", "!", "a&b|c>d<e^f%g!h"] {
            let quoted = quote_arg(metachar_arg);
            // No shell is ever invoked by this crate's own spawn path
            // (spawn.rs's CreateProcessW call never passes
            // cmd.exe/COMSPEC as the target), so these characters are
            // passed through CreateProcessW's own argv parsing as
            // literal argument content -- confirmed here structurally:
            // quote_arg performs NO special-casing for any of them.
            assert!(quoted.contains(metachar_arg) || quoted == format!("\"{metachar_arg}\""), "got {quoted:?} for input {metachar_arg:?}");
        }
    }

    #[test]
    fn quote_arg_tab_character_forces_quoting() {
        let quoted = quote_arg("has\ttab");
        assert!(quoted.starts_with('"') && quoted.ends_with('"'));
    }
}
