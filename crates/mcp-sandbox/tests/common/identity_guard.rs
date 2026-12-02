//! M8.6b.2: real Windows process-token identity verification for the 4
//! integration-test files that exercise `mcp-sandbox`'s actual public
//! API against the CURRENT user's real `%LOCALAPPDATA%` (there is
//! deliberately no override seam -- see `windows/trusted_paths.rs`'s
//! own doc comment). A `USERNAME` environment-variable string check is
//! NOT a security-meaningful identity check: that variable is ordinary,
//! unprivileged process state, trivially overridable by anything that
//! can set an env var for the test process, which would make the guard
//! itself bypassable by exactly the kind of mistake it exists to catch
//! (a test run under the wrong real account, with its real environment
//! merely edited to claim otherwise). This module instead resolves the
//! CURRENT PROCESS TOKEN's own user SID (`OpenProcessToken` +
//! `GetTokenInformation(TokenUser)`, the same real OS-enforced identity
//! `mcp-sandbox`'s own production code and DACLs are built on) and
//! compares it, via `EqualSid` (never a raw byte/string compare of a
//! name, which could differ by case or domain-qualification across
//! locales/configurations), against the expected account's OWN SID,
//! resolved fresh via `LookupAccountNameW` (never a cached/assumed
//! value) -- this also naturally fails closed if the expected account
//! does not exist yet. A second, independent check confirms the real
//! known-folder resolution (`SHGetKnownFolderPath(FOLDERID_LocalAppData)`,
//! the exact API `mcp-sandbox` itself calls) actually lands under that
//! account's own profile path, so a SID match alone is never the only
//! evidence relied on.

use windows::Win32::Foundation::{CloseHandle, ERROR_INSUFFICIENT_BUFFER, HANDLE, LocalFree, HLOCAL};
use windows::Win32::Security::{EqualSid, GetTokenInformation, LookupAccountNameW, PSID, SID_NAME_USE, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::Shell::{FOLDERID_LocalAppData, KF_FLAG_CREATE, SHGetKnownFolderPath};

/// The one account every M8.6b.2 isolated acceptance test must be
/// running as. A constant, not a parameter -- this guard has exactly
/// one legitimate target, by design.
pub const REQUIRED_ACCOUNT_NAME: &str = "McpSandboxTest";

fn current_process_user_sid() -> Vec<u8> {
    let mut token = HANDLE::default();
    // SAFETY: `GetCurrentProcess()` is always a valid pseudo-handle;
    // `token` receives a real handle on success, closed below.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.expect("OpenProcessToken must succeed for this process's own token");

    let mut needed: u32 = 0;
    // SAFETY: sizing call -- documented to fail with
    // ERROR_INSUFFICIENT_BUFFER while writing the required size to
    // `needed`; any other failure is a real, unexpected error.
    let sizing = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
    if let Err(e) = sizing {
        assert_eq!(e.code(), windows::core::HRESULT::from_win32(ERROR_INSUFFICIENT_BUFFER.0), "unexpected GetTokenInformation sizing failure: {e}");
    }
    assert!(needed > 0, "GetTokenInformation(TokenUser) sizing call returned 0");

    let mut buf = vec![0u8; needed as usize];
    // SAFETY: `buf` is sized to exactly `needed` bytes per the sizing
    // call above; `token` is a valid, open handle.
    let result = unsafe { GetTokenInformation(token, TokenUser, Some(buf.as_mut_ptr() as *mut _), needed, &mut needed) };
    unsafe {
        let _ = CloseHandle(token);
    }
    result.expect("GetTokenInformation(TokenUser) must succeed with a correctly-sized buffer");

    // SAFETY: `buf` holds a fully-initialized TOKEN_USER struct per the
    // successful call above; `User.Sid` points within/alongside this
    // same buffer (Win32's documented variable-length layout).
    let token_user = unsafe { &*(buf.as_ptr() as *const TOKEN_USER) };
    let sid = token_user.User.Sid;
    let len = unsafe { windows::Win32::Security::GetLengthSid(sid) } as usize;
    // SAFETY: `sid` points at `len` valid bytes within `buf`'s own
    // still-alive allocation.
    unsafe { std::slice::from_raw_parts(sid.0 as *const u8, len).to_vec() }
}

/// Resolves `account_name`'s OWN real SID fresh, via `LookupAccountNameW`
/// -- never cached, never assumed, and fails closed (panics with a
/// clear message) if the account does not exist, which is itself a
/// correct refusal: an isolated acceptance run against a nonexistent
/// target account must not silently proceed as if it were fine.
fn resolve_account_sid(account_name: &str) -> Vec<u8> {
    let name_wide: Vec<u16> = account_name.encode_utf16().chain(std::iter::once(0)).collect();
    let mut sid_len: u32 = 0;
    let mut domain_len: u32 = 0;
    let mut use_: SID_NAME_USE = SID_NAME_USE(0);

    // SAFETY: sizing call -- `None`/0-length buffers, OS writes the
    // required sizes; the expected failure here is
    // ERROR_INSUFFICIENT_BUFFER, asserted below.
    let sizing = unsafe { LookupAccountNameW(windows::core::PCWSTR::null(), windows::core::PCWSTR(name_wide.as_ptr()), None, &mut sid_len, None, &mut domain_len, &mut use_) };
    if let Err(e) = sizing {
        assert_eq!(
            e.code(),
            windows::core::HRESULT::from_win32(ERROR_INSUFFICIENT_BUFFER.0),
            "LookupAccountNameW({account_name:?}) failed in an unexpected way -- does this account genuinely not exist yet? {e}"
        );
    }
    assert!(sid_len > 0, "LookupAccountNameW({account_name:?}) sizing call returned a zero-length SID -- account likely does not exist");

    let mut sid_buf = vec![0u8; sid_len as usize];
    let mut domain_buf = vec![0u16; domain_len as usize];
    let sid_ptr = PSID(sid_buf.as_mut_ptr() as *mut _);
    // SAFETY: `sid_buf`/`domain_buf` are sized to exactly the values
    // the sizing call above reported are required.
    unsafe {
        LookupAccountNameW(
            windows::core::PCWSTR::null(),
            windows::core::PCWSTR(name_wide.as_ptr()),
            Some(sid_ptr),
            &mut sid_len,
            Some(windows::core::PWSTR(domain_buf.as_mut_ptr())),
            &mut domain_len,
            &mut use_,
        )
    }
    .unwrap_or_else(|e| panic!("LookupAccountNameW({account_name:?}) failed to resolve a real SID: {e}. Has the account actually been created (provision-mcpsandboxtest.ps1)?"));

    sid_buf
}

/// Panics (never silently skips/returns) unless:
/// 1. the CURRENT process token's own user SID equals
///    [`REQUIRED_ACCOUNT_NAME`]'s own real SID (resolved fresh), via
///    `EqualSid`, never a name/string comparison; and
/// 2. the real `SHGetKnownFolderPath(FOLDERID_LocalAppData)` resolution
///    (the exact call `mcp-sandbox`'s own `trusted_paths.rs` makes)
///    genuinely lands under that account's own profile path --
///    independent corroborating evidence, not derived from the SID
///    check above.
///
/// Called before ANY call into `mcp-sandbox`'s real public API, by
/// every one of this crate's 23 production-API integration tests (via
/// each file's own `unique_dir`/`unique_scratch_dir` helper, which is
/// every one of those tests' own first real action).
pub fn assert_running_under_isolated_test_account() {
    let actual_sid = current_process_user_sid();
    let expected_sid = resolve_account_sid(REQUIRED_ACCOUNT_NAME);

    let actual_ptr = PSID(actual_sid.as_ptr() as *mut _);
    let expected_ptr = PSID(expected_sid.as_ptr() as *mut _);
    // SAFETY: both `actual_sid`/`expected_sid` are valid, well-formed
    // SID buffers (one from a real token, one from a real
    // LookupAccountNameW resolution), alive for the duration of this
    // call.
    let sids_equal = unsafe { EqualSid(actual_ptr, expected_ptr) }.is_ok();
    assert!(
        sids_equal,
        "this test calls mcp-sandbox's real public API against the CURRENT process token's real identity, which is NOT {:?}'s own real SID -- running under the wrong account would read/mutate that account's genuine production ACL journal. See crates/mcp-sandbox/tests/ISOLATED_ACCEPTANCE.md.",
        REQUIRED_ACCOUNT_NAME
    );

    // SAFETY: `None` requests the known folder without impersonating
    // any other token -- this reads the CURRENT process's own known
    // folder, exactly as `trusted_paths::known_local_app_data` does.
    let pwstr = unsafe { SHGetKnownFolderPath(&FOLDERID_LocalAppData, KF_FLAG_CREATE, None) }.expect("SHGetKnownFolderPath(FOLDERID_LocalAppData) must succeed for the current user session");
    let resolved = unsafe { pwstr.to_string() }.expect("known folder path must be valid UTF-16");
    unsafe {
        let _ = LocalFree(Some(HLOCAL(pwstr.0 as *mut _)));
    }
    let expected_profile_fragment = format!("\\{}\\", REQUIRED_ACCOUNT_NAME);
    assert!(
        resolved.contains(&expected_profile_fragment),
        "the real known-folder resolution for %LOCALAPPDATA% is {resolved:?}, which does not appear to be under {:?}'s own profile -- refusing to proceed even though the process token's SID matched, since this is independent corroborating evidence the token check alone does not provide.",
        REQUIRED_ACCOUNT_NAME
    );
}

/// The append-only, plaintext identity log every adversarial test
/// writes its own freshly-generated identity string to, via
/// [`register_test_identity`] -- BEFORE that identity's AppContainer
/// profile is created or any grant is applied. Lives only under THIS
/// account's own profile (`%LOCALAPPDATA%`, i.e. McpSandboxTest's own
/// tree once run under that account), never the repo, never the
/// invoking developer's own profile. The cleanup script reads this log
/// to call `retire_registration` for every identity a run created,
/// including ones an interrupted/panicked test never got to retire
/// itself -- recovering the raw identity string is otherwise
/// impossible, since every on-disk per-registration file is named by
/// `sha256(identity)`, an irreversible hash.
#[allow(dead_code)] // unused when this file is included only transitively (e.g. via dll_planting_helpers::identity_guard in a binary that calls the top-level identity_guard module directly instead) -- both copies compile identically, this is not a logic bug
fn identity_log_path() -> std::path::PathBuf {
    let local_app_data = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from).expect("LOCALAPPDATA must be set");
    let dir = local_app_data.join("SuperBrain").join("mcp-sandbox-test-harness");
    std::fs::create_dir_all(&dir).expect("must be able to create the test-identity-log directory under this account's own LOCALAPPDATA");
    dir.join("test-identities.log")
}

/// Generates a fresh, unique test identity (`{prefix}{uuid}`) and
/// durably appends it to [`identity_log_path`] BEFORE returning it --
/// every call site in these 23 adversarial tests uses this instead of
/// constructing its own identity string inline, so no identity this
/// harness ever creates can go unlogged.
#[allow(dead_code)] // see identity_log_path's own #[allow(dead_code)] note just above
pub fn register_test_identity(prefix: &str) -> String {
    assert_running_under_isolated_test_account();
    let identity = format!("{prefix}{}", uuid::Uuid::new_v4().simple());
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(identity_log_path()).expect("must be able to open the test-identity log for append");
    writeln!(file, "{identity}").expect("must be able to append to the test-identity log");
    file.sync_all().expect("must be able to flush the test-identity log durably");
    identity
}

/// Preflight check: confirms `rustc` (and, transitively, a working
/// linker -- a `cdylib`/EXE build fails closed if the linker is
/// missing, so a successful full build-and-link IS the actual
/// linker-availability proof, not a separate check) can genuinely
/// compile and link a trivial program under the CURRENT process's own
/// identity/environment. Intended to run once, fast, before the real
/// adversarial tests attempt their own first real `rustc` invocation --
/// failing here with a clear message is far more diagnosable than a
/// bare `rustc` "command not found" deep inside an adversarial test's
/// own assertion.
pub fn assert_rustc_and_linker_available() {
    let dir = std::env::temp_dir().join(format!("mcp-sandbox-rustc-preflight-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("must be able to create a scratch dir under the current user's own TEMP");
    let source = dir.join("preflight.rs");
    std::fs::write(&source, "fn main() {}\n").expect("must be able to write a trivial source file");
    let exe = dir.join("preflight.exe");
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
    let status = std::process::Command::new(&rustc).arg("--edition").arg("2021").arg("-o").arg(&exe).arg(&source).status();
    let _ = std::fs::remove_dir_all(&dir);
    match status {
        Ok(s) if s.success() => {}
        Ok(s) => panic!("rustc ({rustc:?}) ran but failed to compile+link a trivial program (exit {s:?}) -- confirm a working linker (e.g. the MSVC Build Tools) is available to this account/session before running the isolated acceptance suite."),
        Err(e) => panic!("rustc ({rustc:?}) could not even be launched: {e} -- confirm Rust's toolchain is on PATH for this account/session before running the isolated acceptance suite."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run first (alphabetically before the real adversarial tests in
    /// every file that includes this module), so a missing/broken
    /// toolchain under the isolated account fails here, with a clear
    /// message, rather than deep inside an adversarial test's own
    /// assertion.
    #[test]
    fn a_preflight_rustc_and_linker_are_available() {
        assert_rustc_and_linker_available();
    }

    /// Proves the real SID-MISMATCH branch specifically (distinct from
    /// "the expected account does not exist yet," which
    /// `resolve_account_sid`'s own panic already covers): resolves a
    /// real, definitely-existing-on-any-Windows-install account
    /// ("Administrator") and confirms `EqualSid` correctly reports it
    /// as NOT equal to this process's own current token SID (this
    /// process is essentially never actually running as the built-in
    /// Administrator account in a normal dev/CI session).
    #[test]
    fn a_genuinely_different_real_accounts_sid_is_detected_as_unequal() {
        let actual = current_process_user_sid();
        let other_real_account_sid = resolve_account_sid("Administrator");
        let actual_ptr = PSID(actual.as_ptr() as *mut _);
        let other_ptr = PSID(other_real_account_sid.as_ptr() as *mut _);
        // SAFETY: both are valid, well-formed SID buffers from real
        // resolutions, alive for the duration of this call.
        let equal = unsafe { EqualSid(actual_ptr, other_ptr) }.is_ok();
        assert!(!equal, "this process's own token SID must not equal the built-in Administrator account's SID in a normal test session -- if it does, this test environment is unusual and the guard's mismatch detection cannot be validated here");
    }

    /// M8.6b.2 negative test: proves the identity guard is NOT a
    /// `USERNAME` string check in disguise -- setting that env var to
    /// claim the CURRENT real account's own name (so the test is
    /// meaningful whether or not `McpSandboxTest` happens to exist on
    /// this machine) is a no-op, and setting it to an ARBITRARY,
    /// unrelated string the guard has never heard of must not crash or
    /// silently pass either -- both cases must still resolve the guard
    /// from the REAL process token, never from this variable. If this
    /// test ever fails, the guard has regressed back to a bypassable
    /// environment-variable check.
    #[test]
    fn setting_username_env_var_does_not_change_the_guards_real_identity_resolution() {
        let real_token_sid = current_process_user_sid();
        let original = std::env::var_os("USERNAME");

        for claimed_username in ["TotallyUnrelatedClaimedIdentity", REQUIRED_ACCOUNT_NAME, "Administrator"] {
            // SAFETY: test-only env mutation, reverted immediately
            // after each iteration; this test does not run
            // concurrently with any other test that reads/writes the
            // process-wide USERNAME variable.
            unsafe {
                std::env::set_var("USERNAME", claimed_username);
            }
            // The guard's OWN resolution of the current process's
            // identity must be byte-identical to the real token SID
            // captured before any USERNAME mutation, regardless of
            // what USERNAME now claims.
            let resolved_after_mutation = current_process_user_sid();
            assert_eq!(resolved_after_mutation, real_token_sid, "claiming USERNAME={claimed_username:?} must not change the guard's own real process-token SID resolution");
        }

        unsafe {
            match &original {
                Some(v) => std::env::set_var("USERNAME", v),
                None => std::env::remove_var("USERNAME"),
            }
        }
    }
}
