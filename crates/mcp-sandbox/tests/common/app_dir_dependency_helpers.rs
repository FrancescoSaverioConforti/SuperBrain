//! M8.4r5c §9/§15: shared helper for the application-directory
//! load-bearing dependency probe (permanent regression, kept — not a
//! throwaway recon fixture). Builds a REAL dependent-DLL pair: the
//! probe EXE's own import table references the dependency DLL by name
//! (`#[link(name = "...")]`), resolved by the OS loader automatically
//! at process startup, before `main` ever runs — distinct in kind from
//! `dll_planting_helpers.rs`'s probe EXE, which calls `LoadLibraryW`
//! explicitly from application code.

#[path = "identity_guard.rs"]
mod identity_guard;

use std::path::{Path, PathBuf};

pub fn rustc_path() -> String {
    std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string())
}

/// Compiles a dependency DLL exporting a uniquely-named marker
/// function at `dll_path`.
pub fn compile_dependency_dll(source_dir: &Path, dll_path: &Path, export_name: &str) {
    let source = source_dir.join(format!("{export_name}.rs"));
    std::fs::write(&source, format!("#[no_mangle]\npub extern \"C\" fn {export_name}() -> i32 {{ 99 }}\n")).unwrap();
    let status = std::process::Command::new(rustc_path()).arg("--edition").arg("2021").arg("--crate-type").arg("cdylib").arg("-o").arg(dll_path).arg(&source).status().expect("rustc must be available");
    assert!(status.success(), "failed to compile dependency DLL");
}

/// Compiles an EXE at `exe_path` whose OWN IMPORT TABLE references
/// `dll_basename` (no `.dll` extension). The OS loader resolves this
/// automatically at process startup. Writes `"started_ok:<value>"` to
/// the file named by argv[1] if `main` is ever reached — on Windows,
/// only possible if the load-time import dependency resolved.
pub fn compile_dependent_exe(source_dir: &Path, exe_path: &Path, dll_basename: &str, export_name: &str) {
    let source = source_dir.join("dependent_probe.rs");
    let code = format!(
        r#"
#[link(name = "{dll_basename}")]
extern "system" {{
    fn {export_name}() -> i32;
}}

fn main() {{
    let args: Vec<String> = std::env::args().collect();
    let out_file = &args[1];
    let value = unsafe {{ {export_name}() }};
    std::fs::write(out_file, format!("started_ok:{{value}}")).unwrap();
}}
"#
    );
    std::fs::write(&source, code).unwrap();

    // Synthesize the import .lib from a .def file via lib.exe (the same
    // MSVC toolchain rustc itself already uses on this host) -- a
    // `rustc --crate-type cdylib` output has no .lib by default.
    let def_path = source_dir.join(format!("{export_name}.def"));
    std::fs::write(&def_path, format!("LIBRARY {dll_basename}\nEXPORTS\n    {export_name}\n")).unwrap();
    let lib_path = source_dir.join(format!("{dll_basename}.lib"));
    let lib_tool = find_lib_exe();
    let status = std::process::Command::new(&lib_tool).arg(format!("/DEF:{}", def_path.display())).arg(format!("/OUT:{}", lib_path.display())).arg("/MACHINE:X64").current_dir(source_dir).status().unwrap_or_else(|e| panic!("failed to invoke {lib_tool}: {e}"));
    assert!(status.success(), "lib.exe failed to synthesize the import library");

    let status = std::process::Command::new(rustc_path()).arg("--edition").arg("2021").arg("-o").arg(exe_path).arg("-L").arg(source_dir).arg(&source).status().expect("rustc must be available");
    assert!(status.success(), "failed to compile dependent probe EXE");
}

fn find_lib_exe() -> String {
    if let Ok(link_path) = which_on_path("link.exe") {
        let candidate = link_path.with_file_name("lib.exe");
        if candidate.exists() {
            return candidate.display().to_string();
        }
    }
    let vswhere = PathBuf::from(r"C:\Program Files (x86)\Microsoft Visual Studio\Installer\vswhere.exe");
    if vswhere.exists() {
        if let Ok(output) = std::process::Command::new(&vswhere).arg("-latest").arg("-products").arg("*").arg("-find").arg(r"VC\Tools\MSVC\*\bin\Hostx64\x64\link.exe").output() {
            if let Some(first_line) = String::from_utf8_lossy(&output.stdout).lines().next() {
                let link_path = PathBuf::from(first_line.trim());
                let candidate = link_path.with_file_name("lib.exe");
                if candidate.exists() {
                    return candidate.display().to_string();
                }
            }
        }
    }
    "lib.exe".to_string()
}

fn which_on_path(name: &str) -> Result<PathBuf, ()> {
    let path_var = std::env::var_os("PATH").ok_or(())?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.exists() {
            return Ok(candidate);
        }
    }
    Err(())
}

pub fn unique_dir(label: &str) -> PathBuf {
    identity_guard::assert_running_under_isolated_test_account();
    let profile_dir = std::env::var_os("USERPROFILE").map(PathBuf::from).expect("USERPROFILE must be set");
    let dir = profile_dir.join(format!("mcp-sandbox-appdirdep-{label}-{}-{}", std::process::id(), uuid::Uuid::new_v4()));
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
