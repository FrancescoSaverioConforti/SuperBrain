//! Shared helper for M8.4's DLL-planting adversarial probe (§12):
//! compiles a dedicated adversarial EXE/DLL pair at test time via raw
//! `rustc` invocations (never `cargo`, never a new workspace member --
//! this stays entirely self-contained within these two integration
//! test files, no permanent project footprint). Never uses an arbitrary
//! system DLL name -- the marker DLL's own basename is a fresh UUID
//! each run, and the probe EXE requests it by that exact uniquely-
//! generated basename, so a positive result can only mean "this
//! specific planted file was loaded," never an ambient system DLL that
//! happened to already be resolvable.

#[path = "identity_guard.rs"]
pub mod identity_guard;

use std::path::{Path, PathBuf};

pub fn rustc_path() -> String {
    std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string())
}

/// Compiles the marker DLL (`#[no_mangle] extern "C" fn marker_loaded() -> i32`)
/// at `dll_path` via a direct `rustc --crate-type cdylib` invocation.
pub fn compile_marker_dll(source_dir: &Path, dll_path: &Path) {
    let source = source_dir.join("marker.rs");
    std::fs::write(&source, "#[no_mangle]\npub extern \"C\" fn marker_loaded() -> i32 { 42 }\n").unwrap();
    let status = std::process::Command::new(rustc_path()).arg("--edition").arg("2021").arg("--crate-type").arg("cdylib").arg("-o").arg(dll_path).arg(&source).status().expect("rustc must be available to compile the adversarial marker DLL");
    assert!(status.success(), "failed to compile marker DLL");
}

/// Compiles the probe EXE at `exe_path`: takes `(dll_basename, out_file)`
/// as argv, calls `LoadLibraryW` on `dll_basename` BY BASENAME ONLY (no
/// path -- the exact implicit-resolution shape M8.4's design report
/// analyzed), and writes `"loaded_with_marker"` / `"loaded_but_no_marker"` /
/// `"not_loaded"` to `out_file` depending on the result.
pub fn compile_probe_exe(source_dir: &Path, exe_path: &Path) {
    let source = source_dir.join("probe.rs");
    let code = r#"
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;

#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryW(lpLibFileName: *const u16) -> *mut core::ffi::c_void;
    fn GetProcAddress(hModule: *mut core::ffi::c_void, lpProcName: *const u8) -> *mut core::ffi::c_void;
    fn FreeLibrary(hModule: *mut core::ffi::c_void) -> i32;
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let dll_basename = &args[1];
    let out_file = &args[2];
    let wide: Vec<u16> = OsStr::new(dll_basename).encode_wide().chain(std::iter::once(0)).collect();
    let handle = unsafe { LoadLibraryW(wide.as_ptr()) };
    let result = if handle.is_null() {
        "not_loaded".to_string()
    } else {
        let proc_name = b"marker_loaded\0";
        let proc = unsafe { GetProcAddress(handle, proc_name.as_ptr()) };
        let r = if proc.is_null() { "loaded_but_no_marker".to_string() } else { "loaded_with_marker".to_string() };
        unsafe { FreeLibrary(handle); }
        r
    };
    std::fs::write(out_file, result).unwrap();
}
"#;
    std::fs::write(&source, code).unwrap();
    let status = std::process::Command::new(rustc_path()).arg("--edition").arg("2021").arg("-o").arg(exe_path).arg(&source).status().expect("rustc must be available to compile the adversarial probe EXE");
    assert!(status.success(), "failed to compile probe EXE");
}

pub fn unique_scratch_dir(label: &str) -> PathBuf {
    identity_guard::assert_running_under_isolated_test_account();
    let profile_dir = std::env::var_os("USERPROFILE").map(PathBuf::from).expect("USERPROFILE must be set");
    let dir = profile_dir.join(format!("mcp-sandbox-dllplant-{label}-{}-{}", std::process::id(), uuid::Uuid::new_v4()));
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
        .expect("icacls must be available");
    assert!(status.success());
    dir
}

