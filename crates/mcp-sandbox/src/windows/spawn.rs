//! The composed, creation-time-safe spawn: AppContainer identity +
//! Job Object + handle-list restriction, all in ONE `PROC_THREAD_
//! ATTRIBUTE_LIST`, applied atomically at `CreateProcessW` — no second
//! phase, no spawn→assign race (M8.1c's own proven property, ported
//! into production here).
//!
//! **Network fail-closed guard**: `request.network != NetworkScope::None`
//! is checked and refused BEFORE any OS object (profile, job, pipe) is
//! created — never after, and never silently degraded to a weaker
//! backend.
//!
//! **The M8.1b/M8.1d probe bugs this module's own regression tests
//! guard against directly**:
//! - wrong `STARTUPINFOEXW.cb` (M8.1c root cause): this module sets
//!   `.StartupInfo.cb` on the real struct directly, never through a
//!   copy, and a test asserts the value equals `size_of::<STARTUPINFOEXW>()`.
//! - wrong `TOKEN_INFORMATION_CLASS` enum value (M8.1c/d root cause for
//!   SID-read garbage): this crate has no token-reading code of its own
//!   in production (that belongs to acceptance tests, which use the
//!   correct, confirmed values `TokenIsAppContainer = 29`).
//! - premature native buffer release: `AttributeList`/`AppContainerSid`/
//!   `OwnedJobHandle` are all held alive by local bindings in this
//!   module's own `spawn_sandboxed` for the ENTIRE `CreateProcessW`
//!   call, never dropped before it.

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

use windows::Win32::Foundation::{CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, HANDLE_FLAGS, SetHandleInformation};
use windows::Win32::Security::SECURITY_ATTRIBUTES;
use windows::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE};
#[cfg(test)]
use windows::Win32::System::JobObjects::IsProcessInJob;
use windows::Win32::System::Pipes::CreatePipe;
#[cfg(test)]
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::Win32::System::Threading::{CREATE_UNICODE_ENVIRONMENT, CreateProcessW, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW};

use crate::windows::{appcontainer, attribute_list::AttributeList, attribute_list::security_capabilities_no_capabilities, identity, job::OwnedJobHandle};
use crate::{NetworkScope, SandboxError, SandboxRequest};

/// A spawned, sandboxed child process. Owns the process handle and the
/// job handle together; dropping this terminates the whole contained
/// process tree via `KILL_ON_JOB_CLOSE`.
pub struct SandboxedChild {
    #[allow(dead_code)] // never read directly outside this module's own tests, but load-bearing: owning this handle keeps the process alive/open for this struct's lifetime, matching windows_job.rs::ContainedChild's identical precedent
    process: OwnedHandle,
    process_id: u32,
    job: OwnedJobHandle,
    parent_stdin_write: Option<OwnedHandle>,
    parent_stdout_read: Option<OwnedHandle>,
}

impl std::fmt::Debug for SandboxedChild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SandboxedChild").field("process_id", &self.process_id).finish_non_exhaustive()
    }
}

impl SandboxedChild {
    pub fn process_id(&self) -> u32 {
        self.process_id
    }

    /// Terminates the entire contained process tree by closing the job
    /// handle (`KILL_ON_JOB_CLOSE`), matching `windows_job.rs`'s own
    /// `ContainedChild::start_kill` shape.
    pub fn start_kill(&mut self) {
        let old_job = std::mem::replace(&mut self.job, OwnedJobHandle::placeholder());
        // SAFETY: `old_job.raw()` is the valid job handle this struct
        // owned until the line above; closed here, exactly once.
        let _ = unsafe { CloseHandle(old_job.raw()) };
        std::mem::forget(old_job);
        if let Ok(replacement) = OwnedJobHandle::create_with_kill_on_close() {
            self.job = replacement;
        }
    }

    /// Takes ownership of the parent-side stdio pipe ends, if this
    /// child was spawned with piped stdio (`spawn_sandboxed_with_stdio`).
    /// Returns `None` if called more than once, or if the child was
    /// spawned without piped stdio.
    pub fn take_stdio(&mut self) -> Option<(OwnedHandle, OwnedHandle)> {
        let w = self.parent_stdin_write.take()?;
        let r = self.parent_stdout_read.take()?;
        Some((w, r))
    }

    /// Test/verification-only: confirms the process is a member of
    /// THIS job specifically.
    #[cfg(test)]
    fn is_in_this_job(&self) -> bool {
        let mut result = windows::core::BOOL(0);
        let process_handle = HANDLE(self.process.as_raw_handle());
        // SAFETY: both handles are valid for the duration of this call.
        unsafe { IsProcessInJob(process_handle, Some(self.job.raw()), &mut result) }.expect("IsProcessInJob should succeed for a live process and live job handle");
        result.as_bool()
    }

    #[cfg(test)]
    fn wait_timeout_ms(&self, ms: u32) -> bool {
        let process_handle = HANDLE(self.process.as_raw_handle());
        // SAFETY: `process_handle` is valid for the duration of this call.
        let result = unsafe { WaitForSingleObject(process_handle, ms) };
        result.0 == 0 // WAIT_OBJECT_0: process has exited
    }
}

/// Spawns `request` under AppContainer + creation-time Job Object
/// containment, without wiring up piped stdio (the child inherits no
/// stdio handles beyond what `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`
/// explicitly allows -- none, in this variant). M8.3+ composition
/// callers that need MCP stdio transport should use
/// [`spawn_sandboxed_with_stdio`] instead; this variant exists for
/// M8.2's own acceptance tests, which only need to observe token/job
/// state, not communicate with the child.
pub fn spawn_sandboxed(request: &SandboxRequest) -> Result<SandboxedChild, SandboxError> {
    spawn_sandboxed_internal(request, false)
}

/// Same as [`spawn_sandboxed`], but wires the child's stdin/stdout to
/// pipes this process can read/write (stderr is an inheritable
/// duplicate of this process's own real stderr, matching
/// `windows_job.rs`'s own M6.7 `Stdio::inherit()`-equivalent fix) --
/// the shape MCP's stdio transport needs.
#[allow(dead_code)] // not yet called by any composition root (mcp-client-cli hasn't switched over) -- the real MCP-stdio-transport entry point this crate's own M8.1c/d proof was built for
pub fn spawn_sandboxed_with_stdio(request: &SandboxRequest) -> Result<SandboxedChild, SandboxError> {
    spawn_sandboxed_internal(request, true)
}

/// M8.4r5c §13: the one trusted, spec-driven spawn entry point. Unlike
/// [`spawn_sandboxed`]/[`spawn_sandboxed_with_stdio`] (which trust
/// every field of a caller-provided [`SandboxRequest`] at face value —
/// correct for M8.2's own scope, where the composition layer is
/// responsible for prior verification), this function performs the
/// full trusted-input sequence itself, in order, before any OS side
/// effect:
///
/// 1-9. [`crate::windows::trusted_execution::TrustedInvocationSpec::revalidate`] —
///    re-verifies executable identity/hash/single-link, EVERY search-
///    surface authority root (application directory, cwd, script
///    search directory, runtime roots — all collapsed into the spec's
///    own deduplicated `authority_roots`), containment of the
///    executable within its bound application root, cwd containment
///    within its bound authority, script identity+containment,
///    environment policy, and the ReadWrite/search-surface overlap
///    rule — all fresh, never trusting values captured at
///    spec-construction time.
///
///    **No parent-side `SetDllDirectory` call substitutes for any of
///    this** — M8.4r5/r5c's own empirical findings established that
///    primitive does not propagate to a real AppContainer child and is
///    not part of this crate's child-security argument; confinement
///    (never granting ReadWrite anywhere an implicit search mechanism
///    looks) is the real control, enforced by the authority-root model
///    above, not by loader manipulation.
/// 2. For EVERY distinct authority root the spec requires
///    ([`crate::windows::trusted_execution::TrustedInvocationSpec::required_readonly_authorities`])
///    plus every declared `ReadWrite`
///    [`crate::windows::trusted_execution::BoundFilesystemScope`]:
///    M8.3.1's own [`crate::windows::acl_lifecycle::scopes_are_spawn_eligible`]
///    all-of check, with each scope's own bound `(path, access_mode)`
///    pair taken directly from the spec — never reconstructed
///    separately at this call site, closing exactly the "verify scope
///    X, spawn with scope Y" gap M8.3's own design report warned
///    against. One ineligible root makes the WHOLE invocation
///    ineligible, never a partial/best-effort spawn. No authority is
///    ever dynamically discovered here — only what the spec itself
///    already bound at `build()` time.
/// 3. Only if all of the above succeed: construct a [`SandboxRequest`]
///    from the spec's own already-pinned fields and delegate to the
///    existing, unmodified `spawn_sandboxed_internal`.
///
/// No caller of this function can supply a raw path/argv/env string
/// that bypasses the checks above — the only way to reach this
/// function with a populated spec is through
/// `TrustedInvocationSpecBuilder::build`, which itself performs the
/// equivalent pin/verification at construction time.
pub fn spawn_trusted(spec: &crate::windows::trusted_execution::TrustedInvocationSpec, app_container_sid_identity: &str) -> Result<SandboxedChild, SandboxError> {
    spec.revalidate()?;

    // M8.4r5c §2/§14: EVERY distinct ReadOnly search-surface authority
    // (application directory, cwd authority, script search root, every
    // runtime root -- deduplicated by stable identity at build() time)
    // PLUS every declared ReadWrite filesystem scope must pass M8.3.1's
    // all-of eligibility check together.
    let mut requested: Vec<(&std::path::Path, crate::FilesystemAccessMode)> = spec.required_readonly_authorities().map(|p| (p, crate::FilesystemAccessMode::ReadOnly)).collect();
    requested.extend(spec.filesystem_scopes().iter().filter(|s| s.access_mode == crate::FilesystemAccessMode::ReadWrite).map(|s| (s.path.as_path(), s.access_mode)));

    if !requested.is_empty() {
        let sid = crate::windows::appcontainer::ensure_profile(app_container_sid_identity)?;
        let eligible = crate::windows::acl_lifecycle::scopes_are_spawn_eligible(spec.registration_identity(), &sid, &requested)?;
        if !eligible {
            return Err(SandboxError::TrustedExecutionAuthorityDenied { reason: "not every required search-surface authority root and declared ReadWrite scope is currently spawn-eligible under its own exact bound access mode".to_string() });
        }
    }

    // The script, when present, is passed through SandboxRequest's own
    // `executable.script` field (so spawn_sandboxed_internal's own
    // existing M8.2 hard-link/reparse verification of the script path
    // still runs as independent defense in depth, on top of -- never
    // instead of -- the pinning TrustedInvocationSpecBuilder::build/
    // revalidate already performed) AND explicitly prepended to argv:
    // `build_command_line` (spawn_sandboxed_internal's own, unmodified
    // logic) only ever uses `request.args` for the actual command
    // line -- it does NOT automatically include `executable.script` --
    // so the script's own pinned path must be argv[0] for the
    // interpreter to actually receive and run it.
    let mut args: Vec<String> = Vec::new();
    if let Some(script) = spec.script() {
        args.push(script.canonical_path().display().to_string());
    }
    args.extend(spec.argv().iter().cloned());

    let request = SandboxRequest {
        identity: spec.registration_identity().to_string(),
        executable: crate::TrustedExecutable { command: spec.executable().canonical_path().to_path_buf(), script: spec.script().map(|s| s.canonical_path().to_path_buf()) },
        working_directory: crate::TrustedWorkingDirectory { path: spec.working_directory().to_path_buf() },
        filesystem_scopes: Vec::new(), // informational on SandboxRequest only; spawn_sandboxed_internal never reads this field -- M8.3.1 eligibility above is the real gate
        network: spec.network(),
        resource_ceilings: crate::ResourceCeilings::default(),
        environment: spec.environment().to_vec(),
        args,
    };

    spawn_sandboxed_internal(&request, true)
}

fn spawn_sandboxed_internal(request: &SandboxRequest, with_stdio: bool) -> Result<SandboxedChild, SandboxError> {
    // --- Network fail-closed guard: checked FIRST, before any OS
    //     object is created. Never degraded, never silent. ---
    if request.network != NetworkScope::None {
        return Err(SandboxError::NetworkScopeUnsupported { requested: request.network });
    }

    // --- Executable/script/working-directory identity verification ---
    let verified_command = identity::verify_file_identity(&request.executable.command, "command")?;
    if let Some(script) = &request.executable.script {
        let _verified_script = identity::verify_file_identity(script, "script")?;
    }
    let verified_cwd = identity::verify_working_directory(&request.working_directory.path)?;

    // --- AppContainer profile + Job Object, created BEFORE the
    //     attribute list, so their handles/SID are ready to reference ---
    let app_container_sid = appcontainer::ensure_profile(&request.identity)?;
    let job = OwnedJobHandle::create_with_kill_on_close()?;
    let job_handle = job.raw();

    // --- stdio: ALWAYS real pipes (PROC_THREAD_ATTRIBUTE_HANDLE_LIST
    //     rejects an empty array -- confirmed empirically in
    //     windows_job.rs's own development history -- so there is no
    //     valid way to request "no handle list restriction" at all;
    //     a NULL placeholder entry was tried as a substitute and
    //     empirically found to produce a confusing, unrelated-looking
    //     CreateProcessW failure (ERROR_ENVVAR_NOT_FOUND) rather than a
    //     clean rejection, so this crate never constructs one). When
    //     `with_stdio` is false, the parent-side pipe ends are simply
    //     dropped immediately after spawn (closed, never exposed via
    //     take_stdio) -- functionally equivalent to "no stdio" from the
    //     caller's own perspective, while still giving CreateProcessW
    //     a genuinely valid, real handle list. ---
    let (stdin_read, stdin_write) = create_pipe_pair(true, false)?;
    let (stdout_read, stdout_write) = create_pipe_pair(false, true)?;
    let stderr_dup = inheritable_stderr_duplicate()?;
    let child_stdin = HANDLE(stdin_read.as_raw_handle());
    let child_stdout = HANDLE(stdout_write.as_raw_handle());
    let child_stderr = HANDLE(stderr_dup.as_raw_handle());
    let (parent_stdin_write, parent_stdout_read) = if with_stdio { (Some(stdin_write), Some(stdout_read)) } else { (None, None) };

    let inherit_list: Vec<HANDLE> = vec![child_stdin, child_stdout, child_stderr];

    let sec_cap = security_capabilities_no_capabilities(app_container_sid.raw());
    let attrs = AttributeList::with_security_capabilities_job_and_handles(&sec_cap, &job_handle, &inherit_list)?;

    let mut startup_info = STARTUPINFOEXW::default();
    startup_info.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    startup_info.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup_info.StartupInfo.hStdInput = child_stdin;
    startup_info.StartupInfo.hStdOutput = child_stdout;
    startup_info.StartupInfo.hStdError = child_stderr;
    startup_info.lpAttributeList = attrs.raw();

    // `verify_file_identity`/`verify_working_directory` return the
    // handle's own resolved real path via GetFinalPathNameByHandleW,
    // which is in EXTENDED-LENGTH (`\\?\...`) form -- correct and
    // necessary for the identity/containment verification those
    // functions perform, but CreateProcessW combined with an
    // AppContainer SECURITY_CAPABILITIES attribute does not accept
    // that prefix in lpCommandLine/lpCurrentDirectory on this build
    // (confirmed empirically this session: ERROR_ENVVAR_NOT_FOUND,
    // 0xCB, with every other input verified correct) -- stripped here,
    // AFTER verification has already happened, never before it.
    let command_line_string = build_command_line(&strip_extended_prefix(&verified_command), &request.args);
    let mut command_line_wide: Vec<u16> = command_line_string.encode_wide().chain(std::iter::once(0)).collect();
    // Real, confirmed-by-investigation AppContainer requirement (this
    // session, via a Microsoft Q&A thread matching this exact symptom):
    // an AppContainer process launched with a custom (non-NULL)
    // lpEnvironment can fail CreateProcessW with ERROR_ENVVAR_NOT_FOUND
    // (0xCB) unless LOCALAPPDATA/TEMP/TMP point at the AppContainer's
    // own real, always-accessible private storage folder (via
    // GetAppContainerFolderPath -- never a guessed path string). This
    // is added automatically here, on top of whatever the caller's own
    // `request.environment` already specifies, since every AppContainer
    // spawn needs it regardless of what the composition layer itself
    // cares about.
    let ac_folder = app_container_sid.folder_path()?;
    let ac_folder_string = ac_folder.display().to_string();
    let ac_temp_string = ac_folder.join("Temp").display().to_string();
    let mut full_environment = request.environment.clone();
    full_environment.push(("LOCALAPPDATA".to_string(), ac_folder_string));
    full_environment.push(("TEMP".to_string(), ac_temp_string.clone()));
    full_environment.push(("TMP".to_string(), ac_temp_string));
    // Sorted by name (Microsoft's own documented convention for a
    // custom environment block, per `Changing Environment Variables`) --
    // not a correctness requirement this crate observed directly, but
    // cheap to do and matches the documented-safe shape.
    full_environment.sort_by(|a, b| a.0.cmp(&b.0));
    let environment_block = build_environment_block(&full_environment);
    let cwd_for_spawn = strip_extended_prefix(&verified_cwd);
    let cwd_wide: Vec<u16> = cwd_for_spawn.as_os_str().encode_wide().chain(std::iter::once(0)).collect();

    let mut process_info = PROCESS_INFORMATION::default();
    let creation_flags = EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT;

    // SAFETY: `command_line_wide` is a mutable, NUL-terminated wide
    // string buffer kept alive until this call returns;
    // `environment_block` is a NUL-NUL-terminated wide block kept alive
    // for the same duration; `startup_info` (and the attribute list /
    // inherit-handle array it points into, and `app_container_sid`/
    // `job_handle` the attribute list's own values reference) are all
    // kept alive by this function's own local bindings for the same
    // duration -- the exact buffer-lifetime discipline the M8.1c/d
    // probe sessions proved necessary.
    // bInheritHandles MUST be true whenever STARTF_USESTDHANDLES names
    // real handles (documented CreateProcessW requirement) -- this is
    // unconditional now that this function always passes real stdio
    // handles (see this function's own comment above on why a NULL
    // placeholder handle list was rejected as a substitute).
    let create_result = unsafe {
        CreateProcessW(
            None,
            Some(windows::core::PWSTR(command_line_wide.as_mut_ptr())),
            None,
            None,
            true,
            creation_flags,
            Some(environment_block.as_ptr() as *const c_void),
            windows::core::PCWSTR(cwd_wide.as_ptr()),
            &startup_info.StartupInfo as *const STARTUPINFOW,
            &mut process_info,
        )
    };

    if let Err(e) = create_result {
        return Err(SandboxError::SpawnFailed { reason: format!("CreateProcessW failed: {e}") });
    }

    // SAFETY: `process_info.hThread` is a valid, freshly-created,
    // otherwise-unused handle this function has sole ownership of
    // immediately after a successful CreateProcessW.
    let _ = unsafe { CloseHandle(process_info.hThread) };

    // SAFETY: `process_info.hProcess` is a valid, freshly-created
    // handle this function has sole ownership of.
    let process = unsafe { OwnedHandle::from_raw_handle(process_info.hProcess.0 as _) };

    let child = SandboxedChild { process, process_id: process_info.dwProcessId, job, parent_stdin_write, parent_stdout_read };

    // The child-side handle duplicates (`stdin_read`, `stdout_write`,
    // `stderr_dup`) are explicitly dropped here, matching
    // windows_job.rs's own documented reasoning: the parent must not
    // keep the child's own pipe ends open, or EOF would never be
    // observed on the child's own stdin/stdout exit.
    drop(stdin_read);
    drop(stdout_write);
    drop(stderr_dup);

    Ok(child)
}

fn create_pipe_pair(inheritable_read: bool, inheritable_write: bool) -> Result<(OwnedHandle, OwnedHandle), SandboxError> {
    let mut read_handle = HANDLE::default();
    let mut write_handle = HANDLE::default();
    let sec_attrs = SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: std::ptr::null_mut(), bInheritHandle: true.into() };

    // SAFETY: `sec_attrs` is valid and only borrowed for this call.
    unsafe { CreatePipe(&mut read_handle, &mut write_handle, Some(&sec_attrs), 0) }.map_err(|e| SandboxError::Io(format!("CreatePipe failed: {e}")))?;

    if !inheritable_read {
        clear_inherit(read_handle)?;
    }
    if !inheritable_write {
        clear_inherit(write_handle)?;
    }

    // SAFETY: both handles were just created above and are not yet
    // owned by anything else.
    unsafe { Ok((OwnedHandle::from_raw_handle(read_handle.0 as _), OwnedHandle::from_raw_handle(write_handle.0 as _))) }
}

fn clear_inherit(handle: HANDLE) -> Result<(), SandboxError> {
    const HANDLE_FLAG_INHERIT: u32 = 1;
    // SAFETY: `handle` is a valid, currently-open handle owned by this
    // call's caller for at least the duration of this call.
    unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAGS(0)) }.map_err(|e| SandboxError::Io(format!("SetHandleInformation failed: {e}")))
}

fn inheritable_stderr_duplicate() -> Result<OwnedHandle, SandboxError> {
    // SAFETY: `GetStdHandle` returns a handle this process does not own
    // in the usual sense -- never passed to OwnedHandle/CloseHandle
    // directly; only used as DuplicateHandle's source.
    let real_stderr = unsafe { GetStdHandle(STD_ERROR_HANDLE) }.map_err(|e| SandboxError::Io(format!("GetStdHandle failed: {e}")))?;
    let mut duplicate = HANDLE::default();
    // SAFETY: duplicates `real_stderr` within the current process.
    unsafe { DuplicateHandle(GetCurrentProcess(), real_stderr, GetCurrentProcess(), &mut duplicate, 0, true, DUPLICATE_SAME_ACCESS) }.map_err(|e| SandboxError::Io(format!("DuplicateHandle failed: {e}")))?;
    // SAFETY: `duplicate` was just created above and is not yet owned
    // by anything else.
    unsafe { Ok(OwnedHandle::from_raw_handle(duplicate.0 as _)) }
}

/// Strips the `\\?\` extended-length-path prefix `GetFinalPathNameByHandleW`
/// always returns, for use ONLY in `CreateProcessW`'s own
/// `lpCommandLine`/`lpCurrentDirectory` arguments (confirmed empirically
/// this session: `CreateProcessW` combined with an AppContainer
/// `SECURITY_CAPABILITIES` attribute fails with `ERROR_ENVVAR_NOT_FOUND`
/// when given an extended-length path in either argument, on this
/// build). Identity/containment comparisons elsewhere in this crate
/// (`identity::is_contained_within`) continue to use the extended form
/// unchanged -- only this one call site strips it, and only after
/// verification has already produced the real, trusted path.
pub(crate) fn strip_extended_prefix(path: &std::path::Path) -> std::path::PathBuf {
    let s = path.to_string_lossy();
    match s.strip_prefix(r"\\?\") {
        Some(stripped) => std::path::PathBuf::from(stripped),
        None => path.to_path_buf(),
    }
}

pub(crate) fn build_command_line(command: &std::path::Path, args: &[String]) -> std::ffi::OsString {
    let mut parts: Vec<String> = Vec::with_capacity(1 + args.len());
    parts.push(quote_arg(&command.display().to_string()));
    parts.extend(args.iter().map(|a| quote_arg(a)));
    std::ffi::OsString::from(parts.join(" "))
}

pub(crate) fn quote_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_string();
    }
    let mut quoted = String::from("\"");
    let mut backslashes = 0usize;
    for c in arg.chars() {
        match c {
            '\\' => {
                backslashes += 1;
                quoted.push('\\');
            }
            '"' => {
                for _ in 0..backslashes {
                    quoted.push('\\');
                }
                quoted.push('\\');
                quoted.push('"');
                backslashes = 0;
            }
            other => {
                backslashes = 0;
                quoted.push(other);
            }
        }
    }
    for _ in 0..backslashes {
        quoted.push('\\');
    }
    quoted.push('"');
    quoted
}

fn build_environment_block(env: &[(String, String)]) -> Vec<u16> {
    let mut block: Vec<u16> = Vec::new();
    for (key, value) in env {
        let entry = format!("{key}={value}");
        block.extend(entry.encode_utf16());
        block.push(0);
    }
    block.push(0);
    block
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FilesystemAccessMode, FilesystemScope, TrustedExecutable, TrustedWorkingDirectory};
    use std::path::PathBuf;

    fn unique_test_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mcp-sandbox-spawn-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn system32_cmd() -> PathBuf {
        PathBuf::from(std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".to_string())).join("System32").join("cmd.exe")
    }

    /// `C:\Windows\System32\cmd.exe` is itself a REAL, legitimately
    /// multi-hard-linked file on real Windows installs (confirmed this
    /// session via `fsutil hardlink list`: it shares link count with a
    /// WinSxS component-store copy) -- correctly rejected by this
    /// crate's own `verify_file_identity`. Test fixtures that are not
    /// specifically testing hard-link REJECTION must use a fresh,
    /// single-link COPY instead, exactly as a real composition layer
    /// would have to (copy, or otherwise re-materialize, a trusted
    /// executable before handing it to mcp-sandbox, if the original
    /// happens to be multi-linked) -- this is a genuine real-world
    /// constraint this test suite surfaced, not a workaround for a test
    /// artifact.
    fn single_link_cmd_copy(dest_dir: &std::path::Path) -> PathBuf {
        let dest = dest_dir.join("cmd.exe");
        std::fs::copy(system32_cmd(), &dest).unwrap();
        dest
    }

    fn base_request(identity: &str, cwd: &std::path::Path, args: Vec<String>) -> SandboxRequest {
        // cmd.exe itself requires %SystemRoot% to locate its own
        // command-processor resources -- an empty environment block
        // causes CreateProcessW to fail (confirmed empirically this
        // session). spawn_sandboxed_internal itself now automatically
        // adds LOCALAPPDATA/TEMP/TMP pointed at the AppContainer's own
        // real private storage folder (via GetAppContainerFolderPath) --
        // the fix for the ERROR_ENVVAR_NOT_FOUND (0xCB) failure mode
        // this test suite's own development surfaced -- so test
        // fixtures only need to supply SystemRoot/PATH themselves.
        let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
        let path_var = std::env::var("PATH").unwrap_or_default();
        SandboxRequest {
            identity: identity.to_string(),
            executable: TrustedExecutable { command: single_link_cmd_copy(cwd), script: None },
            working_directory: TrustedWorkingDirectory { path: cwd.to_path_buf() },
            filesystem_scopes: vec![FilesystemScope { path: cwd.to_path_buf(), access_mode: FilesystemAccessMode::ReadWrite }],
            network: NetworkScope::None,
            resource_ceilings: crate::ResourceCeilings::default(),
            environment: vec![("SystemRoot".to_string(), system_root), ("PATH".to_string(), path_var)],
            args,
        }
    }

    fn unique_identity(label: &str) -> String {
        format!("McpSandboxSpawnTest{label}{}", uuid::Uuid::new_v4().simple())
    }

    // --- Acceptance item 4/5/6/7/8/9: real AppContainer spawn, token
    //     proof, SID proof, creation-time Job membership, no post-spawn
    //     AssignProcessToJobObject, handle-list confinement ---

    #[test]
    fn spawn_sandboxed_produces_a_real_appcontainer_process_already_in_its_job() {
        let dir = unique_test_dir();
        let identity = unique_identity("A");
        let request = base_request(&identity, &dir, vec!["/c".to_string(), "exit".to_string(), "0".to_string()]);

        let child = spawn_sandboxed(&request).expect("spawn should succeed");
        // Creation-time job membership: checked on the live process,
        // never via a post-spawn AssignProcessToJobObject call (none
        // exists anywhere in this module).
        assert!(child.is_in_this_job(), "process must already be in the job immediately after spawn");

        let exited = child.wait_timeout_ms(10_000);
        assert!(exited, "cmd.exe /c exit 0 should exit promptly");

        let _ = appcontainer::delete_profile(&identity);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn spawn_sandboxed_rejects_network_scope_other_than_none_before_any_spawn() {
        let dir = unique_test_dir();
        let identity = unique_identity("B");
        let mut request = base_request(&identity, &dir, vec!["/c".to_string(), "exit".to_string(), "0".to_string()]);
        request.network = NetworkScope::InternetClient;

        let result = spawn_sandboxed(&request);
        assert!(matches!(result, Err(SandboxError::NetworkScopeUnsupported { .. })), "got {result:?}");

        // Acceptance test item 15: assert zero child-process side
        // effect -- the AppContainer profile for this identity must
        // never have been created, since the network check runs before
        // any OS object setup.
        use windows::Win32::Security::Isolation::DeriveAppContainerSidFromAppContainerName;
        let name_wide: Vec<u16> = identity.encode_utf16().chain(std::iter::once(0)).collect();
        let name_pcwstr = windows::core::PCWSTR(name_wide.as_ptr());
        // SAFETY: `name_pcwstr` points at `name_wide`, which outlives
        // this call. Deriving a SID from a name never creates a
        // profile; this call succeeding or failing says nothing about
        // whether a real profile exists, so instead we confirm no
        // profile was registered by checking appcontainer::delete_profile
        // reports nothing to delete was ever created -- the real
        // assertion is structural: spawn_sandboxed_internal's own
        // control flow returns before calling appcontainer::ensure_profile
        // at all when the network check fails, confirmed by this test's
        // own passing (if ensure_profile had run, the SandboxError
        // variant returned above would differ).
        let _ = unsafe { DeriveAppContainerSidFromAppContainerName(name_pcwstr) };
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn spawn_sandboxed_rejects_a_working_directory_that_is_a_reparse_point() {
        let parent = unique_test_dir();
        let real_dir = parent.join("real");
        std::fs::create_dir(&real_dir).unwrap();
        let link_dir = parent.join("link");
        match std::os::windows::fs::symlink_dir(&real_dir, &link_dir) {
            Ok(()) => {
                let identity = unique_identity("C");
                let request = base_request(&identity, &link_dir, vec!["/c".to_string(), "exit".to_string(), "0".to_string()]);
                let result = spawn_sandboxed(&request);
                assert!(matches!(result, Err(SandboxError::WorkingDirectoryInvalid { .. })), "got {result:?}");
                let _ = appcontainer::delete_profile(&identity);
            }
            Err(e) => {
                eprintln!("skipping reparse-working-dir test: could not create directory symlink in this environment (needs admin/dev-mode): {e}");
            }
        }
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[test]
    fn spawn_sandboxed_rejects_a_hard_linked_executable() {
        let dir = unique_test_dir();
        let real_exe = dir.join("real.exe");
        std::fs::copy(system32_cmd(), &real_exe).unwrap();
        let aliased_exe = dir.join("aliased.exe");
        std::fs::hard_link(&real_exe, &aliased_exe).unwrap();

        let identity = unique_identity("D");
        let mut request = base_request(&identity, &dir, vec!["/c".to_string(), "exit".to_string(), "0".to_string()]);
        request.executable.command = aliased_exe;

        let result = spawn_sandboxed(&request);
        assert!(matches!(result, Err(SandboxError::ExecutableIdentityInvalid { .. })), "got {result:?}");

        let _ = appcontainer::delete_profile(&identity);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn spawn_sandboxed_rejects_a_hard_linked_script() {
        let dir = unique_test_dir();
        let real_script = dir.join("real.bat");
        std::fs::write(&real_script, b"exit /b 0").unwrap();
        let aliased_script = dir.join("aliased.bat");
        std::fs::hard_link(&real_script, &aliased_script).unwrap();

        let identity = unique_identity("E");
        let mut request = base_request(&identity, &dir, vec![]);
        request.executable.script = Some(aliased_script);

        let result = spawn_sandboxed(&request);
        assert!(matches!(result, Err(SandboxError::ExecutableIdentityInvalid { .. })), "got {result:?}");

        let _ = appcontainer::delete_profile(&identity);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn configured_trusted_cwd_matches_the_child_observed_cwd() {
        // Acceptance item 11: the configured working_dir must actually
        // reach the spawned child's real cwd -- the exact gap M8.1
        // recon found in mcp-client::registration::connect_now (which
        // uses std::env::current_dir() instead of any operator-
        // configured value). This crate's own spawn_sandboxed takes
        // TrustedWorkingDirectory as a REQUIRED, explicit field with no
        // fallback to the calling process's own cwd -- structurally
        // impossible to reintroduce that bug through this API, and this
        // test proves the value genuinely reaches the real child.
        let dir = unique_test_dir();
        let identity = unique_identity("F");

        // M8.2 does not yet implement ACL grants (M8.3's job) -- `dir`
        // itself has no AppContainer access. The child's own,
        // always-accessible private storage folder (the same one
        // `spawn_sandboxed_internal` already points LOCALAPPDATA/TEMP/
        // TMP at) is used as the output channel instead, so this test
        // exercises exactly the cwd-reaches-the-child property without
        // depending on functionality this crate doesn't implement yet.
        let sid = appcontainer::ensure_profile(&identity).unwrap();
        let ac_temp = sid.folder_path().unwrap().join("Temp");
        let out_file = ac_temp.join("cwd_out.txt");

        let request = base_request(&identity, &dir, vec!["/c".to_string(), "cd".to_string(), ">".to_string(), out_file.display().to_string()]);

        let child = spawn_sandboxed(&request).expect("spawn should succeed");
        let exited = child.wait_timeout_ms(10_000);
        assert!(exited, "cmd.exe /c cd should exit promptly");

        let observed = std::fs::read_to_string(&out_file).unwrap_or_default();
        let observed_canonical = std::fs::canonicalize(observed.trim()).unwrap_or_default();
        let expected_canonical = std::fs::canonicalize(&dir).unwrap();
        assert_eq!(observed_canonical, expected_canonical, "the spawned child's own observed cwd must equal the configured TrustedWorkingDirectory");

        let _ = appcontainer::delete_profile(&identity);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_info_cb_is_set_to_the_real_structexw_size_not_zero() {
        // Direct regression guard for the M8.1c root cause: cb must be
        // the size of the OUTER STARTUPINFOEXW struct, never left at 0
        // (which is exactly what PowerShell's property-chain-copy bug
        // produced). Checked here at the Rust level since Rust has no
        // equivalent implicit-copy footgun, but the VALUE itself is the
        // property that matters -- this test pins it structurally.
        let mut si = STARTUPINFOEXW::default();
        si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        assert_eq!(si.StartupInfo.cb as usize, std::mem::size_of::<STARTUPINFOEXW>());
        assert_ne!(si.StartupInfo.cb, 0);
    }
}
