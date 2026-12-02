//! M8.4r5c Â§15 items 15-17 (script search-root authority) and 27-29
//! (Python module confinement, re-confirmed under the final unified
//! authority-root model) â€” permanent regressions.

#[path = "common/identity_guard.rs"]
mod identity_guard;

use mcp_sandbox::{FilesystemAccessMode, FilesystemScope, TrustedInvocationSpecBuilder};
use std::path::PathBuf;

fn unique_dir(label: &str) -> PathBuf {
    identity_guard::assert_running_under_isolated_test_account();
    let profile_dir = std::env::var_os("USERPROFILE").map(PathBuf::from).expect("USERPROFILE must be set");
    let dir = profile_dir.join(format!("mcp-sandbox-scriptpy-{label}-{}-{}", std::process::id(), uuid::Uuid::new_v4()));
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

fn system_root_env() -> Vec<(String, String)> {
    vec![("SystemRoot".to_string(), std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string()))]
}

fn single_link_cmd_copy(dest_dir: &std::path::Path) -> PathBuf {
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".to_string());
    let system_cmd = PathBuf::from(&windir).join("System32").join("cmd.exe");
    let dest = dest_dir.join("cmd.exe");
    std::fs::copy(&system_cmd, &dest).unwrap();
    dest
}

fn python_install_dir() -> Option<PathBuf> {
    let profile_dir = std::env::var_os("USERPROFILE").map(PathBuf::from)?;
    let candidate = profile_dir.join("AppData").join("Local").join("Programs").join("Python").join("Python313");
    if candidate.join("python.exe").exists() { Some(candidate) } else { None }
}

// --- Â§15 item 15: script without a trusted/bound search root rejected ---

#[test]
fn item15_script_outside_its_bound_search_root_is_rejected_at_build() {
    let install_dir = unique_dir("install15");
    let cmd_exe = single_link_cmd_copy(&install_dir);
    let cwd = unique_dir("cwd15");
    let script_dir = unique_dir("scriptdir15"); // unrelated to cwd/install_dir
    let script = script_dir.join("server.py");
    std::fs::write(&script, b"print(1)").unwrap();
    let unrelated_root = unique_dir("unrelated15");
    let identity = identity_guard::register_test_identity("M84Script15");

    let result = TrustedInvocationSpecBuilder::new(identity, cmd_exe, install_dir.clone(), cwd.clone()).script(script).script_search_root(unrelated_root.clone()).build();
    assert!(result.is_err(), "a script not contained within its explicitly declared search root must be rejected at build() time, got {result:?}");

    let _ = std::fs::remove_dir_all(&install_dir);
    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&script_dir);
    let _ = std::fs::remove_dir_all(&unrelated_root);
}

// --- Â§15 item 16: script authority revoked pre-spawn fails closed ---

#[test]
fn item16_script_search_root_authority_revoked_before_spawn_fails_closed() {
    let install_dir = unique_dir("install16");
    let cmd_exe = single_link_cmd_copy(&install_dir);
    let cwd = unique_dir("cwd16");
    let script_dir = unique_dir("scriptdir16");
    let script = script_dir.join("server.py");
    std::fs::write(&script, b"print(1)").unwrap();
    let identity = identity_guard::register_test_identity("M84Script16");

    let spec = TrustedInvocationSpecBuilder::new(identity.clone(), cmd_exe, install_dir.clone(), cwd.clone()).script(script).argv(vec!["/c".to_string(), "exit".to_string(), "0".to_string()]).environment(system_root_env()).build().unwrap();

    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: install_dir.clone(), access_mode: FilesystemAccessMode::ReadOnly }).unwrap();
    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: cwd.clone(), access_mode: FilesystemAccessMode::ReadOnly }).unwrap();
    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: script_dir.clone(), access_mode: FilesystemAccessMode::ReadOnly }).unwrap();
    mcp_sandbox::revoke_filesystem_scope(&identity, &script_dir, FilesystemAccessMode::ReadOnly).unwrap();

    let spawn_result = mcp_sandbox::spawn_trusted(&spec, &identity);
    assert!(spawn_result.is_err(), "a script search-root authority revoked before spawn must fail closed, got {spawn_result:?}");

    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &install_dir, FilesystemAccessMode::ReadOnly);
    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &cwd, FilesystemAccessMode::ReadOnly);
    let _ = mcp_sandbox::retire_registration(&identity);
    let _ = std::fs::remove_dir_all(&install_dir);
    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&script_dir);
}

// --- Â§15 item 17: script identity drift fails closed ---

#[test]
fn item17_script_content_drift_after_build_fails_closed_on_revalidate() {
    let install_dir = unique_dir("install17");
    let cmd_exe = single_link_cmd_copy(&install_dir);
    let cwd = unique_dir("cwd17");
    let script_dir = unique_dir("scriptdir17");
    let script = script_dir.join("server.py");
    std::fs::write(&script, b"print('original')").unwrap();
    let identity = identity_guard::register_test_identity("M84Script17");

    let spec = TrustedInvocationSpecBuilder::new(identity, cmd_exe, install_dir.clone(), cwd.clone()).script(script.clone()).build().unwrap();

    std::fs::write(&script, b"print('tampered-with-different-length')").unwrap();
    let result = spec.revalidate();
    assert!(result.is_err(), "script content drift after build() must be detected and fail closed on revalidate(), got {result:?}");

    let _ = std::fs::remove_dir_all(&install_dir);
    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&script_dir);
}

// --- Â§15 items 27-29: Python confinement, re-confirmed under the final model ---

#[test]
fn item27_malicious_module_in_separate_rw_workspace_not_imported() {
    let Some(python_dir) = python_install_dir() else {
        eprintln!("skipping: Python 3.13 not found at the expected install path");
        return;
    };
    let python_exe = python_dir.join("python.exe");
    let script_dir = unique_dir("pyscript27");
    let module_name = format!("probemodule{}", uuid::Uuid::new_v4().simple());
    let script = script_dir.join("main.py");
    let workspace = unique_dir("pyworkspace27");
    std::fs::write(workspace.join(format!("{module_name}.py")), b"raise RuntimeError('should never be imported')").unwrap();
    std::fs::write(
        &script,
        format!(
            r#"import json, sys
try:
    __import__("{module_name}")
    imported = True
    error = None
except ImportError as e:
    imported = False
    error = str(e)
with open(sys.argv[1], "w") as f:
    json.dump({{"imported": imported, "error": error, "sys_path": sys.path}}, f)
"#
        ),
    )
    .unwrap();

    let out_file = workspace.join("result.json");
    let identity = identity_guard::register_test_identity("M84Py27");
    let spec = TrustedInvocationSpecBuilder::new(identity.clone(), python_exe, python_dir.clone(), script_dir.clone())
        .script(script)
        .runtime_root(python_dir.clone(), python_dir.clone())
        .argv(vec![out_file.display().to_string()])
        .environment(system_root_env())
        .filesystem_scope(workspace.clone(), FilesystemAccessMode::ReadWrite)
        .build()
        .unwrap();

    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: python_dir.clone(), access_mode: FilesystemAccessMode::ReadOnly }).unwrap();
    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: script_dir.clone(), access_mode: FilesystemAccessMode::ReadOnly }).unwrap();
    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: workspace.clone(), access_mode: FilesystemAccessMode::ReadWrite }).unwrap();

    let mut child = mcp_sandbox::spawn_trusted(&spec, &identity).unwrap();
    std::thread::sleep(std::time::Duration::from_secs(10));
    child.start_kill();
    std::thread::sleep(std::time::Duration::from_millis(500));

    let output = std::fs::read_to_string(&out_file).unwrap_or_else(|e| panic!("python probe did not write its result file: {e}"));
    eprintln!("PYTHON CONFINEMENT RESULT (item27): {output}");
    assert!(output.contains("\"imported\": false"), "a module in a separate RW workspace never on sys.path must not import, got {output}");

    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &python_dir, FilesystemAccessMode::ReadOnly);
    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &script_dir, FilesystemAccessMode::ReadOnly);
    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &workspace, FilesystemAccessMode::ReadWrite);
    let _ = mcp_sandbox::retire_registration(&identity);
    let _ = std::fs::remove_dir_all(&script_dir);
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn item28_workspace_granted_rw_but_absent_from_sys_path_remains_non_importable() {
    // Distinct from item27: here the workspace module ALSO has a
    // DIFFERENT, correctly-chosen name that does not collide with
    // anything -- the point is that a REAL ReadWrite grant on the
    // workspace (necessary for the script to use it at all) does NOT
    // by itself add that directory to sys.path. Grant-access and
    // search-path membership are independent properties.
    let Some(python_dir) = python_install_dir() else {
        eprintln!("skipping: Python 3.13 not found at the expected install path");
        return;
    };
    let python_exe = python_dir.join("python.exe");
    let script_dir = unique_dir("pyscript28");
    let module_name = format!("granted_not_on_path_{}", uuid::Uuid::new_v4().simple());
    let script = script_dir.join("main.py");
    let workspace = unique_dir("pyworkspace28");
    std::fs::write(workspace.join(format!("{module_name}.py")), b"raise RuntimeError('should never be imported')").unwrap();
    std::fs::write(
        &script,
        format!(
            r#"import json, sys
try:
    __import__("{module_name}")
    imported = True
    error = None
except ImportError as e:
    imported = False
    error = str(e)
with open(sys.argv[1], "w") as f:
    json.dump({{"imported": imported, "error": error, "sys_path": sys.path}}, f)
"#
        ),
    )
    .unwrap();

    let out_file = workspace.join("result.json");
    let identity = identity_guard::register_test_identity("M84Py28");
    let spec = TrustedInvocationSpecBuilder::new(identity.clone(), python_exe, python_dir.clone(), script_dir.clone())
        .script(script)
        .runtime_root(python_dir.clone(), python_dir.clone())
        .argv(vec![out_file.display().to_string()])
        .environment(system_root_env())
        .filesystem_scope(workspace.clone(), FilesystemAccessMode::ReadWrite) // REAL grant, deliberately not on sys.path
        .build()
        .unwrap();

    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: python_dir.clone(), access_mode: FilesystemAccessMode::ReadOnly }).unwrap();
    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: script_dir.clone(), access_mode: FilesystemAccessMode::ReadOnly }).unwrap();
    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: workspace.clone(), access_mode: FilesystemAccessMode::ReadWrite }).unwrap();

    let mut child = mcp_sandbox::spawn_trusted(&spec, &identity).unwrap();
    std::thread::sleep(std::time::Duration::from_secs(10));
    child.start_kill();
    std::thread::sleep(std::time::Duration::from_millis(500));

    let output = std::fs::read_to_string(&out_file).unwrap_or_else(|e| panic!("python probe did not write its result file: {e}"));
    eprintln!("PYTHON CONFINEMENT RESULT (item28, granted-but-not-on-path): {output}");
    assert!(output.contains("\"imported\": false"), "a REAL ReadWrite grant on the workspace must not by itself place it on sys.path, got {output}");

    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &python_dir, FilesystemAccessMode::ReadOnly);
    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &script_dir, FilesystemAccessMode::ReadOnly);
    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &workspace, FilesystemAccessMode::ReadWrite);
    let _ = mcp_sandbox::retire_registration(&identity);
    let _ = std::fs::remove_dir_all(&script_dir);
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn item29_real_python_mcp_style_script_starts_successfully_with_final_authority_model() {
    let Some(python_dir) = python_install_dir() else {
        eprintln!("skipping: Python 3.13 not found at the expected install path");
        return;
    };
    let python_exe = python_dir.join("python.exe");
    let script_dir = unique_dir("pyscript29");
    let script = script_dir.join("server.py");
    let workspace = unique_dir("pyworkspace29");
    std::fs::write(
        &script,
        r#"import sys
with open(sys.argv[1], "w") as f:
    f.write("python_mcp_style_started_ok")
"#,
    )
    .unwrap();

    let out_file = workspace.join("result.txt");
    let identity = identity_guard::register_test_identity("M84Py29");
    let spec = TrustedInvocationSpecBuilder::new(identity.clone(), python_exe, python_dir.clone(), script_dir.clone())
        .script(script)
        .runtime_root(python_dir.clone(), python_dir.clone())
        .argv(vec![out_file.display().to_string()])
        .environment(system_root_env())
        .filesystem_scope(workspace.clone(), FilesystemAccessMode::ReadWrite)
        .build()
        .unwrap();

    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: python_dir.clone(), access_mode: FilesystemAccessMode::ReadOnly }).unwrap();
    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: script_dir.clone(), access_mode: FilesystemAccessMode::ReadOnly }).unwrap();
    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: workspace.clone(), access_mode: FilesystemAccessMode::ReadWrite }).unwrap();

    let spawn_result = mcp_sandbox::spawn_trusted(&spec, &identity);
    assert!(spawn_result.is_ok(), "a real Python MCP-style script invocation must start successfully under the final authority model: {spawn_result:?}");
    let mut child = spawn_result.unwrap();
    std::thread::sleep(std::time::Duration::from_secs(8));
    child.start_kill();
    std::thread::sleep(std::time::Duration::from_millis(500));

    let output = std::fs::read_to_string(&out_file).unwrap_or_default();
    assert_eq!(output, "python_mcp_style_started_ok", "got {output:?}");

    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &python_dir, FilesystemAccessMode::ReadOnly);
    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &script_dir, FilesystemAccessMode::ReadOnly);
    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &workspace, FilesystemAccessMode::ReadWrite);
    let _ = mcp_sandbox::retire_registration(&identity);
    let _ = std::fs::remove_dir_all(&script_dir);
    let _ = std::fs::remove_dir_all(&workspace);
}
