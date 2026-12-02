//! M8.4r5c Â§15: permanent adversarial/regression suite for the unified
//! `TrustedReadOnlyAuthorityRoot`/`AuthorityRootRef` model, exercised
//! end-to-end through `TrustedInvocationSpecBuilder` + `spawn_trusted`
//! (never the lower-level `spawn_sandboxed`, except where a test
//! deliberately needs to bypass the builder to prove a spawn_trusted-
//! level gate independently).

#[path = "common/app_dir_dependency_helpers.rs"]
mod app_dep;
#[path = "common/dll_planting_helpers.rs"]
mod dll_helpers;
#[path = "common/identity_guard.rs"]
mod identity_guard;

use mcp_sandbox::{FilesystemAccessMode, FilesystemScope, TrustedInvocationSpecBuilder};
use std::path::PathBuf;

fn unique_dir(label: &str) -> PathBuf {
    identity_guard::assert_running_under_isolated_test_account();
    let profile_dir = std::env::var_os("USERPROFILE").map(PathBuf::from).expect("USERPROFILE must be set");
    let dir = profile_dir.join(format!("mcp-sandbox-authrootreg-{label}-{}-{}", std::process::id(), uuid::Uuid::new_v4()));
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

fn single_link_cmd_copy(dest_dir: &std::path::Path) -> PathBuf {
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".to_string());
    let system_cmd = PathBuf::from(&windir).join("System32").join("cmd.exe");
    let dest = dest_dir.join("cmd.exe");
    std::fs::copy(&system_cmd, &dest).unwrap();
    dest
}

fn system_root_env() -> Vec<(String, String)> {
    vec![("SystemRoot".to_string(), std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string()))]
}

// --- Â§15 items 1-2: application root necessity/sufficiency for a real load-time dependency ---

#[test]
fn item1_application_root_without_grant_prevents_private_load_time_dependency_from_resolving() {
    let install_dir = app_dep::unique_dir("install1");
    let dll_basename = format!("appdirdep{}", uuid::Uuid::new_v4().simple());
    let export_name = format!("dep_marker_{}", uuid::Uuid::new_v4().simple());
    let dll_path = install_dir.join(format!("{dll_basename}.dll"));
    let exe_path = install_dir.join("dependent_probe.exe");
    app_dep::compile_dependency_dll(&install_dir, &dll_path, &export_name);
    app_dep::compile_dependent_exe(&install_dir, &exe_path, &dll_basename, &export_name);

    let cwd = unique_dir("cwd1");
    let out_dir = unique_dir("out1");
    let out_file = out_dir.join("result.txt");
    let identity = identity_guard::register_test_identity("M84AppNoGrant");

    let spec = TrustedInvocationSpecBuilder::new(identity.clone(), exe_path.clone(), install_dir.clone(), cwd.clone()).argv(vec![out_file.display().to_string()]).environment(system_root_env()).filesystem_scope(out_dir.clone(), FilesystemAccessMode::ReadWrite).build().unwrap();

    // Grant cwd and the output workspace, but deliberately WITHHOLD
    // the application root (install_dir) grant.
    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: cwd.clone(), access_mode: FilesystemAccessMode::ReadOnly }).unwrap();
    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: out_dir.clone(), access_mode: FilesystemAccessMode::ReadWrite }).unwrap();

    let spawn_result = mcp_sandbox::spawn_trusted(&spec, &identity);
    eprintln!("spawn_trusted without application-root grant: {spawn_result:?}");
    assert!(spawn_result.is_err(), "spawn_trusted must refuse (M8.3.1 eligibility gate) when the application root has no grant, got {spawn_result:?}");

    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &cwd, FilesystemAccessMode::ReadOnly);
    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &out_dir, FilesystemAccessMode::ReadWrite);
    let _ = mcp_sandbox::retire_registration(&identity);
    let _ = std::fs::remove_dir_all(&install_dir);
    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&out_dir);
}

#[test]
fn item2_application_root_with_grant_allows_private_load_time_dependency_to_resolve_and_run() {
    let install_dir = app_dep::unique_dir("install2");
    let dll_basename = format!("appdirdep{}", uuid::Uuid::new_v4().simple());
    let export_name = format!("dep_marker_{}", uuid::Uuid::new_v4().simple());
    let dll_path = install_dir.join(format!("{dll_basename}.dll"));
    let exe_path = install_dir.join("dependent_probe.exe");
    app_dep::compile_dependency_dll(&install_dir, &dll_path, &export_name);
    app_dep::compile_dependent_exe(&install_dir, &exe_path, &dll_basename, &export_name);

    let cwd = unique_dir("cwd2");
    let out_dir = unique_dir("out2");
    let out_file = out_dir.join("result.txt");
    let identity = identity_guard::register_test_identity("M84AppGrant");

    let spec = TrustedInvocationSpecBuilder::new(identity.clone(), exe_path.clone(), install_dir.clone(), cwd.clone()).argv(vec![out_file.display().to_string()]).environment(system_root_env()).filesystem_scope(out_dir.clone(), FilesystemAccessMode::ReadWrite).build().unwrap();

    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: install_dir.clone(), access_mode: FilesystemAccessMode::ReadOnly }).unwrap();
    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: cwd.clone(), access_mode: FilesystemAccessMode::ReadOnly }).unwrap();
    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: out_dir.clone(), access_mode: FilesystemAccessMode::ReadWrite }).unwrap();

    let spawn_result = mcp_sandbox::spawn_trusted(&spec, &identity);
    assert!(spawn_result.is_ok(), "{spawn_result:?}");
    let mut child = spawn_result.unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2500));
    child.start_kill();
    std::thread::sleep(std::time::Duration::from_millis(400));

    let output = std::fs::read_to_string(&out_file).unwrap_or_default();
    assert_eq!(output, "started_ok:99", "with the application root granted ReadOnly, the real load-time import dependency must resolve and run, got {output:?}");

    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &install_dir, FilesystemAccessMode::ReadOnly);
    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &cwd, FilesystemAccessMode::ReadOnly);
    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &out_dir, FilesystemAccessMode::ReadWrite);
    let _ = mcp_sandbox::retire_registration(&identity);
    let _ = std::fs::remove_dir_all(&install_dir);
    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&out_dir);
}

// --- Â§15 items 3-5: application root write denial ---

#[test]
fn items3to5_application_root_granted_readonly_denies_create_and_overwrite() {
    let install_dir = unique_dir("approot345");
    std::fs::write(install_dir.join("existing.txt"), b"app root content").unwrap();
    let cmd_exe = single_link_cmd_copy(&install_dir);
    let workspace = unique_dir("workspace345");
    let identity = identity_guard::register_test_identity("M84AppWrite");

    let spec_builder = || TrustedInvocationSpecBuilder::new(identity.clone(), cmd_exe.clone(), install_dir.clone(), install_dir.clone()).environment(system_root_env()).filesystem_scope(workspace.clone(), FilesystemAccessMode::ReadWrite);

    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: install_dir.clone(), access_mode: FilesystemAccessMode::ReadOnly }).unwrap();
    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: workspace.clone(), access_mode: FilesystemAccessMode::ReadWrite }).unwrap();

    let run = |args: Vec<String>| {
        let spec = spec_builder().argv(args).build().unwrap();
        let mut child = mcp_sandbox::spawn_trusted(&spec, &identity).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1800));
        child.start_kill();
        std::thread::sleep(std::time::Duration::from_millis(400));
    };

    let read_out = workspace.join("read_out.txt");
    run(vec!["/c".to_string(), "type".to_string(), "existing.txt".to_string(), ">".to_string(), read_out.display().to_string()]);
    assert_eq!(std::fs::read_to_string(&read_out).unwrap_or_default().trim(), "app root content");

    let new_file = install_dir.join("new_file.txt");
    run(vec!["/c".to_string(), "echo".to_string(), "x".to_string(), ">".to_string(), "new_file.txt".to_string()]);
    assert!(!new_file.exists(), "create in the ReadOnly application root must be denied");

    run(vec!["/c".to_string(), "echo".to_string(), "overwritten".to_string(), ">".to_string(), "existing.txt".to_string()]);
    assert_eq!(std::fs::read_to_string(install_dir.join("existing.txt")).unwrap().trim(), "app root content", "overwrite in the ReadOnly application root must be denied");

    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &install_dir, FilesystemAccessMode::ReadOnly);
    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &workspace, FilesystemAccessMode::ReadWrite);
    let _ = mcp_sandbox::retire_registration(&identity);
    let _ = std::fs::remove_dir_all(&install_dir);
    let _ = std::fs::remove_dir_all(&workspace);
}

// --- Â§15 items 6-10: cwd authority ---

#[test]
fn item6_dedicated_ro_cwd_works() {
    let install_dir = unique_dir("install6");
    let cmd_exe = single_link_cmd_copy(&install_dir);
    let cwd = unique_dir("cwd6");
    std::fs::write(cwd.join("existing.txt"), b"cwd content").unwrap();
    let workspace = unique_dir("workspace6");
    let identity = identity_guard::register_test_identity("M84Cwd6");

    let spec = TrustedInvocationSpecBuilder::new(identity.clone(), cmd_exe, install_dir.clone(), cwd.clone())
        .argv(vec!["/c".to_string(), "type".to_string(), "existing.txt".to_string(), ">".to_string(), workspace.join("out.txt").display().to_string()])
        .environment(system_root_env())
        .filesystem_scope(workspace.clone(), FilesystemAccessMode::ReadWrite)
        .build()
        .unwrap();

    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: install_dir.clone(), access_mode: FilesystemAccessMode::ReadOnly }).unwrap();
    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: cwd.clone(), access_mode: FilesystemAccessMode::ReadOnly }).unwrap();
    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: workspace.clone(), access_mode: FilesystemAccessMode::ReadWrite }).unwrap();

    let mut child = mcp_sandbox::spawn_trusted(&spec, &identity).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1800));
    child.start_kill();
    std::thread::sleep(std::time::Duration::from_millis(400));
    assert_eq!(std::fs::read_to_string(workspace.join("out.txt")).unwrap_or_default().trim(), "cwd content");

    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &install_dir, FilesystemAccessMode::ReadOnly);
    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &cwd, FilesystemAccessMode::ReadOnly);
    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &workspace, FilesystemAccessMode::ReadWrite);
    let _ = mcp_sandbox::retire_registration(&identity);
    let _ = std::fs::remove_dir_all(&install_dir);
    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn item7_cwd_contained_in_broader_ro_root_works() {
    let install_dir = unique_dir("install7");
    let cmd_exe = single_link_cmd_copy(&install_dir);
    let broad_root = unique_dir("broadroot7");
    let cwd = broad_root.join("nested").join("cwd");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::write(cwd.join("existing.txt"), b"nested content").unwrap();
    let workspace = unique_dir("workspace7");
    let identity = identity_guard::register_test_identity("M84Cwd7");

    let spec = TrustedInvocationSpecBuilder::new(identity.clone(), cmd_exe, install_dir.clone(), cwd.clone())
        .cwd_authority_root(broad_root.clone())
        .argv(vec!["/c".to_string(), "type".to_string(), "existing.txt".to_string(), ">".to_string(), workspace.join("out.txt").display().to_string()])
        .environment(system_root_env())
        .filesystem_scope(workspace.clone(), FilesystemAccessMode::ReadWrite)
        .build()
        .unwrap();

    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: install_dir.clone(), access_mode: FilesystemAccessMode::ReadOnly }).unwrap();
    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: broad_root.clone(), access_mode: FilesystemAccessMode::ReadOnly }).unwrap();
    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: workspace.clone(), access_mode: FilesystemAccessMode::ReadWrite }).unwrap();

    let mut child = mcp_sandbox::spawn_trusted(&spec, &identity).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1800));
    child.start_kill();
    std::thread::sleep(std::time::Duration::from_millis(400));
    assert_eq!(std::fs::read_to_string(workspace.join("out.txt")).unwrap_or_default().trim(), "nested content");

    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &install_dir, FilesystemAccessMode::ReadOnly);
    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &broad_root, FilesystemAccessMode::ReadOnly);
    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &workspace, FilesystemAccessMode::ReadWrite);
    let _ = mcp_sandbox::retire_registration(&identity);
    let _ = std::fs::remove_dir_all(&install_dir);
    let _ = std::fs::remove_dir_all(&broad_root);
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn item8_cwd_authority_revoked_before_spawn_fails_closed() {
    let install_dir = unique_dir("install8");
    let cmd_exe = single_link_cmd_copy(&install_dir);
    let cwd = unique_dir("cwd8");
    let identity = identity_guard::register_test_identity("M84Cwd8");

    let spec = TrustedInvocationSpecBuilder::new(identity.clone(), cmd_exe, install_dir.clone(), cwd.clone()).argv(vec!["/c".to_string(), "exit".to_string(), "0".to_string()]).environment(system_root_env()).build().unwrap();

    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: install_dir.clone(), access_mode: FilesystemAccessMode::ReadOnly }).unwrap();
    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: cwd.clone(), access_mode: FilesystemAccessMode::ReadOnly }).unwrap();
    mcp_sandbox::revoke_filesystem_scope(&identity, &cwd, FilesystemAccessMode::ReadOnly).unwrap();

    let spawn_result = mcp_sandbox::spawn_trusted(&spec, &identity);
    assert!(spawn_result.is_err(), "spawn_trusted must fail closed when the cwd authority root's grant was revoked before spawn, got {spawn_result:?}");

    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &install_dir, FilesystemAccessMode::ReadOnly);
    let _ = mcp_sandbox::retire_registration(&identity);
    let _ = std::fs::remove_dir_all(&install_dir);
    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn item9_ambient_readable_cwd_without_explicit_binding_is_rejected() {
    // An ambiently-readable (normal, non-restrictive ACL) directory
    // the composition layer never granted at all -- spawn_trusted's
    // own M8.3.1 eligibility gate must refuse regardless of host-level
    // readability.
    let install_dir = unique_dir("install9");
    let cmd_exe = single_link_cmd_copy(&install_dir);
    let profile_dir = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap();
    let ambient_cwd = profile_dir.join(format!("mcp-sandbox-authrootreg-ambient9-{}-{}", std::process::id(), uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&ambient_cwd).unwrap();
    let identity = identity_guard::register_test_identity("M84Cwd9");

    let spec = TrustedInvocationSpecBuilder::new(identity.clone(), cmd_exe, install_dir.clone(), ambient_cwd.clone()).argv(vec!["/c".to_string(), "exit".to_string(), "0".to_string()]).environment(system_root_env()).build().unwrap();

    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: install_dir.clone(), access_mode: FilesystemAccessMode::ReadOnly }).unwrap();
    // Deliberately NEVER grant ambient_cwd.

    let spawn_result = mcp_sandbox::spawn_trusted(&spec, &identity);
    assert!(spawn_result.is_err(), "spawn_trusted must refuse an ambiently-readable but never-granted cwd authority root, got {spawn_result:?}");

    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &install_dir, FilesystemAccessMode::ReadOnly);
    let _ = mcp_sandbox::retire_registration(&identity);
    let _ = std::fs::remove_dir_all(&install_dir);
    let _ = std::fs::remove_dir_all(&ambient_cwd);
}

#[test]
fn item10_cwd_create_and_overwrite_denied() {
    let install_dir = unique_dir("install10");
    let cmd_exe = single_link_cmd_copy(&install_dir);
    let cwd = unique_dir("cwd10");
    std::fs::write(cwd.join("existing.txt"), b"original").unwrap();
    let workspace = unique_dir("workspace10");
    let identity = identity_guard::register_test_identity("M84Cwd10");

    let spec_builder = || TrustedInvocationSpecBuilder::new(identity.clone(), cmd_exe.clone(), install_dir.clone(), cwd.clone()).environment(system_root_env()).filesystem_scope(workspace.clone(), FilesystemAccessMode::ReadWrite);

    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: install_dir.clone(), access_mode: FilesystemAccessMode::ReadOnly }).unwrap();
    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: cwd.clone(), access_mode: FilesystemAccessMode::ReadOnly }).unwrap();
    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: workspace.clone(), access_mode: FilesystemAccessMode::ReadWrite }).unwrap();

    let run = |args: Vec<String>| {
        let spec = spec_builder().argv(args).build().unwrap();
        let mut child = mcp_sandbox::spawn_trusted(&spec, &identity).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1800));
        child.start_kill();
        std::thread::sleep(std::time::Duration::from_millis(400));
    };

    let new_file = cwd.join("new.txt");
    run(vec!["/c".to_string(), "echo".to_string(), "x".to_string(), ">".to_string(), "new.txt".to_string()]);
    assert!(!new_file.exists());

    run(vec!["/c".to_string(), "echo".to_string(), "overwritten".to_string(), ">".to_string(), "existing.txt".to_string()]);
    assert_eq!(std::fs::read_to_string(cwd.join("existing.txt")).unwrap().trim(), "original");

    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &install_dir, FilesystemAccessMode::ReadOnly);
    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &cwd, FilesystemAccessMode::ReadOnly);
    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &workspace, FilesystemAccessMode::ReadWrite);
    let _ = mcp_sandbox::retire_registration(&identity);
    let _ = std::fs::remove_dir_all(&install_dir);
    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&workspace);
}

// --- Â§15 item 11: separate RW workspace write succeeds ---

#[test]
fn item11_separate_rw_workspace_write_succeeds() {
    let install_dir = unique_dir("install11");
    let cmd_exe = single_link_cmd_copy(&install_dir);
    let cwd = unique_dir("cwd11");
    let workspace = unique_dir("workspace11");
    let identity = identity_guard::register_test_identity("M84Workspace11");

    let target = workspace.join("written.txt");
    let spec = TrustedInvocationSpecBuilder::new(identity.clone(), cmd_exe, install_dir.clone(), cwd.clone())
        .argv(vec!["/c".to_string(), "echo".to_string(), "hello".to_string(), ">".to_string(), target.display().to_string()])
        .environment(system_root_env())
        .filesystem_scope(workspace.clone(), FilesystemAccessMode::ReadWrite)
        .build()
        .unwrap();

    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: install_dir.clone(), access_mode: FilesystemAccessMode::ReadOnly }).unwrap();
    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: cwd.clone(), access_mode: FilesystemAccessMode::ReadOnly }).unwrap();
    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: workspace.clone(), access_mode: FilesystemAccessMode::ReadWrite }).unwrap();

    let mut child = mcp_sandbox::spawn_trusted(&spec, &identity).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1800));
    child.start_kill();
    std::thread::sleep(std::time::Duration::from_millis(400));
    assert!(target.exists(), "writing into the separate RW workspace must succeed");

    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &install_dir, FilesystemAccessMode::ReadOnly);
    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &cwd, FilesystemAccessMode::ReadOnly);
    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &workspace, FilesystemAccessMode::ReadWrite);
    let _ = mcp_sandbox::retire_registration(&identity);
    let _ = std::fs::remove_dir_all(&install_dir);
    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&workspace);
}

// --- Â§15 items 18-20: runtime roots ---

#[test]
fn item18_multiple_runtime_roots_supported() {
    let install_dir = unique_dir("install18");
    let cmd_exe = single_link_cmd_copy(&install_dir);
    let cwd = unique_dir("cwd18");
    // `install_dir` itself is one of the declared runtime roots (the
    // executable must live inside AT LEAST ONE declared root when any
    // are declared -- a real, common shape: the interpreter's own
    // install dir doubles as a runtime root) plus a second,
    // independent runtime root the executable need not be inside.
    let runtime_root_b = unique_dir("runtimeb18");
    let identity = identity_guard::register_test_identity("M84Runtime18");

    let spec = TrustedInvocationSpecBuilder::new(identity.clone(), cmd_exe, install_dir.clone(), cwd.clone())
        .runtime_root(install_dir.clone(), install_dir.clone())
        .runtime_root(runtime_root_b.clone(), runtime_root_b.clone())
        .argv(vec!["/c".to_string(), "exit".to_string(), "0".to_string()])
        .environment(system_root_env())
        .build()
        .unwrap();

    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: install_dir.clone(), access_mode: FilesystemAccessMode::ReadOnly }).unwrap();
    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: cwd.clone(), access_mode: FilesystemAccessMode::ReadOnly }).unwrap();
    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: runtime_root_b.clone(), access_mode: FilesystemAccessMode::ReadOnly }).unwrap();

    let spawn_result = mcp_sandbox::spawn_trusted(&spec, &identity);
    assert!(spawn_result.is_ok(), "multiple runtime roots, all granted, must spawn successfully: {spawn_result:?}");
    let mut child = spawn_result.unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1000));
    child.start_kill();

    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &install_dir, FilesystemAccessMode::ReadOnly);
    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &cwd, FilesystemAccessMode::ReadOnly);
    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &runtime_root_b, FilesystemAccessMode::ReadOnly);
    let _ = mcp_sandbox::retire_registration(&identity);
    let _ = std::fs::remove_dir_all(&install_dir);
    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&runtime_root_b);
}

#[test]
fn item19_revoked_runtime_root_fails_closed() {
    let install_dir = unique_dir("install19");
    let cmd_exe = single_link_cmd_copy(&install_dir);
    let cwd = unique_dir("cwd19");
    let identity = identity_guard::register_test_identity("M84Runtime19");

    // `install_dir` doubles as the declared runtime root -- the
    // executable must live inside it, which it genuinely does here.
    let spec = TrustedInvocationSpecBuilder::new(identity.clone(), cmd_exe, install_dir.clone(), cwd.clone()).runtime_root(install_dir.clone(), install_dir.clone()).argv(vec!["/c".to_string(), "exit".to_string(), "0".to_string()]).environment(system_root_env()).build().unwrap();

    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: install_dir.clone(), access_mode: FilesystemAccessMode::ReadOnly }).unwrap();
    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: cwd.clone(), access_mode: FilesystemAccessMode::ReadOnly }).unwrap();
    mcp_sandbox::revoke_filesystem_scope(&identity, &install_dir, FilesystemAccessMode::ReadOnly).unwrap();

    let spawn_result = mcp_sandbox::spawn_trusted(&spec, &identity);
    assert!(spawn_result.is_err(), "a revoked runtime root must fail closed at spawn, got {spawn_result:?}");

    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &install_dir, FilesystemAccessMode::ReadOnly);
    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &cwd, FilesystemAccessMode::ReadOnly);
    let _ = mcp_sandbox::retire_registration(&identity);
    let _ = std::fs::remove_dir_all(&install_dir);
    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn item20_readwrite_overlap_with_runtime_root_rejected_at_build() {
    let install_dir = unique_dir("install20");
    let cmd_exe = single_link_cmd_copy(&install_dir);
    let cwd = unique_dir("cwd20");
    // A SEPARATE runtime root the executable does NOT need to live
    // inside (install_dir already covers that requirement via the
    // application root, so this runtime root exists purely to be
    // overlap-tested).
    let runtime_root = unique_dir("runtime20");
    let identity = identity_guard::register_test_identity("M84Runtime20");

    let result = TrustedInvocationSpecBuilder::new(identity, cmd_exe, install_dir.clone(), cwd.clone()).runtime_root(install_dir.clone(), install_dir.clone()).runtime_root(runtime_root.clone(), runtime_root.clone()).filesystem_scope(runtime_root.clone(), FilesystemAccessMode::ReadWrite).build();
    let err = result.unwrap_err();
    let message = err.to_string();
    assert!(message.contains("overlaps"), "a ReadWrite scope overlapping a runtime root must be rejected specifically for the overlap reason at build() time, got {message:?}");

    let _ = std::fs::remove_dir_all(&install_dir);
    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&runtime_root);
}

// --- Â§15 items 24-26: DLL confinement ---

#[test]
fn item24_writable_cwd_positive_control_still_demonstrates_the_vulnerability() {
    // Unchanged in spirit from the existing dll_planting_positive_control.rs
    // (kept separate deliberately -- see that file's own doc comment
    // for why it must run in its OWN process). This item re-confirms
    // the same property inline via spawn_sandboxed directly (no
    // confinement at all), proving the underlying vulnerability this
    // crate's confinement model defends against is real.
    let scratch = dll_helpers::unique_scratch_dir("item24-positive");
    let dll_basename = format!("dllplantmarker{}.dll", uuid::Uuid::new_v4().simple());
    let dll_path = scratch.join(&dll_basename);
    let exe_path = scratch.join("probe.exe");
    dll_helpers::compile_marker_dll(&scratch, &dll_path);
    dll_helpers::compile_probe_exe(&scratch, &exe_path);
    let out_file = scratch.join("result.txt");
    let identity = identity_guard::register_test_identity("M84Item24");

    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: scratch.clone(), access_mode: FilesystemAccessMode::ReadWrite }).unwrap();

    let request = mcp_sandbox::SandboxRequest {
        identity: identity.clone(),
        executable: mcp_sandbox::TrustedExecutable { command: exe_path, script: None },
        working_directory: mcp_sandbox::TrustedWorkingDirectory { path: scratch.clone() },
        filesystem_scopes: vec![],
        network: mcp_sandbox::NetworkScope::None,
        resource_ceilings: mcp_sandbox::ResourceCeilings::default(),
        environment: system_root_env(),
        args: vec![dll_basename, out_file.display().to_string()],
    };
    let mut child = mcp_sandbox::spawn_sandboxed(&request).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(3000));
    child.start_kill();
    std::thread::sleep(std::time::Duration::from_millis(500));

    let result = std::fs::read_to_string(&out_file).unwrap_or_default();
    assert_eq!(result, "loaded_with_marker", "writable cwd == DLL-plant location must demonstrate the real vulnerability absent confinement, got {result:?}");

    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &scratch, FilesystemAccessMode::ReadWrite);
    let _ = mcp_sandbox::retire_registration(&identity);
    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn item25_trusted_cwd_plus_separate_rw_workspace_prevents_planted_dll_from_loading() {
    let install_dir = unique_dir("install25");
    let cwd = unique_dir("cwd25");
    let workspace = unique_dir("workspace25");
    let dll_basename = format!("dllplantmarker{}.dll", uuid::Uuid::new_v4().simple());
    let dll_path = workspace.join(&dll_basename);
    let exe_path = install_dir.join("probe.exe");
    dll_helpers::compile_marker_dll(&workspace, &dll_path);
    dll_helpers::compile_probe_exe(&install_dir, &exe_path);
    let out_file = workspace.join("result.txt");
    let identity = identity_guard::register_test_identity("M84Item25");

    let spec = TrustedInvocationSpecBuilder::new(identity.clone(), exe_path, install_dir.clone(), cwd.clone()).argv(vec![dll_basename, out_file.display().to_string()]).environment(system_root_env()).filesystem_scope(workspace.clone(), FilesystemAccessMode::ReadWrite).build().unwrap();

    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: install_dir.clone(), access_mode: FilesystemAccessMode::ReadOnly }).unwrap();
    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: cwd.clone(), access_mode: FilesystemAccessMode::ReadOnly }).unwrap();
    mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: workspace.clone(), access_mode: FilesystemAccessMode::ReadWrite }).unwrap();

    let mut child = mcp_sandbox::spawn_trusted(&spec, &identity).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(3000));
    child.start_kill();
    std::thread::sleep(std::time::Duration::from_millis(500));

    let result = std::fs::read_to_string(&out_file).unwrap();
    assert_eq!(result, "not_loaded", "trusted cwd + separate RW workspace must prevent the planted DLL from loading, got {result:?}");

    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &install_dir, FilesystemAccessMode::ReadOnly);
    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &cwd, FilesystemAccessMode::ReadOnly);
    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &workspace, FilesystemAccessMode::ReadWrite);
    let _ = mcp_sandbox::retire_registration(&identity);
    let _ = std::fs::remove_dir_all(&install_dir);
    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn item26_dll_in_rw_descendant_of_cwd_is_rejected_at_build_time() {
    // A DLL "planted" in a subdirectory OF the cwd would require that
    // subdirectory to be a declared ReadWrite scope -- which the
    // overlap check rejects at build() time, never reaching spawn.
    let install_dir = unique_dir("install26");
    let exe_path = install_dir.join("probe.exe");
    std::fs::write(&exe_path, b"x").unwrap();
    let cwd = unique_dir("cwd26");
    let rw_subdir = cwd.join("plant_here");
    std::fs::create_dir_all(&rw_subdir).unwrap();
    let identity = identity_guard::register_test_identity("M84Item26");

    let result = TrustedInvocationSpecBuilder::new(identity, exe_path, install_dir.clone(), cwd.clone()).filesystem_scope(rw_subdir.clone(), FilesystemAccessMode::ReadWrite).build();
    assert!(result.is_err(), "a ReadWrite scope descending into the cwd authority root must be rejected at build() time, got {result:?}");

    let _ = std::fs::remove_dir_all(&install_dir);
    let _ = std::fs::remove_dir_all(&cwd);
}
