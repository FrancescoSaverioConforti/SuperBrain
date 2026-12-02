//! M8.4r5c §2: replaces the obsolete `SetDllDirectory`-hardened
//! control (that primitive has been REMOVED entirely from this crate's
//! child-security argument — M8.4r5's own empirical finding that it
//! does not propagate to a real AppContainer child). This is now a
//! genuine CONFINEMENT regression: the sandboxed child's trusted
//! working directory and its separate, writable workspace are two
//! DIFFERENT directories (the authority-root model's own RW/search-
//! surface overlap check rejects `build()` outright if they are not,
//! confirmed by this test's own earlier, now-corrected attempt). The
//! marker DLL is planted ONLY in the separate writable workspace,
//! never in the cwd or application directory, and basename resolution
//! must still fail.

#[path = "common/dll_planting_helpers.rs"]
mod helpers;

use mcp_sandbox::TrustedInvocationSpecBuilder;

#[test]
fn dll_planted_in_a_separate_rw_workspace_is_not_loaded_via_confinement() {
    let install_dir = helpers::unique_scratch_dir("confine-install");
    let cwd = helpers::unique_scratch_dir("confine-cwd");
    let workspace = helpers::unique_scratch_dir("confine-workspace"); // NEVER cwd, NEVER install_dir
    let dll_basename = format!("dllplantmarker{}.dll", uuid::Uuid::new_v4().simple());
    let dll_path = workspace.join(&dll_basename); // planted in the SEPARATE writable workspace only
    let exe_path = install_dir.join("probe.exe");
    helpers::compile_marker_dll(&workspace, &dll_path);
    helpers::compile_probe_exe(&install_dir, &exe_path);

    let out_file = workspace.join("result.txt");
    let identity = helpers::identity_guard::register_test_identity("DllConfineCtl");

    let spec = TrustedInvocationSpecBuilder::new(identity.clone(), exe_path.clone(), install_dir.clone(), cwd.clone())
        .argv(vec![dll_basename.clone(), out_file.display().to_string()])
        .environment(vec![("SystemRoot".to_string(), std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string()))])
        .filesystem_scope(workspace.clone(), mcp_sandbox::FilesystemAccessMode::ReadWrite)
        .build();
    let spec = match spec {
        Ok(s) => s,
        Err(e) => panic!("TrustedInvocationSpecBuilder::build must succeed for a clean install dir, an ungranted cwd, and a genuinely separate workspace: {e:?}"),
    };

    // Every distinct ReadOnly search-surface authority the spec
    // requires (application root == install_dir, cwd authority ==
    // cwd) must be granted -- spawn_trusted's own M8.3.1 all-of
    // eligibility check now covers these too, not just declared
    // ReadWrite scopes.
    let grant_app = mcp_sandbox::grant_filesystem_scope(&identity, &mcp_sandbox::FilesystemScope { path: install_dir.clone(), access_mode: mcp_sandbox::FilesystemAccessMode::ReadOnly });
    assert!(grant_app.is_ok(), "{grant_app:?}");
    let grant_cwd = mcp_sandbox::grant_filesystem_scope(&identity, &mcp_sandbox::FilesystemScope { path: cwd.clone(), access_mode: mcp_sandbox::FilesystemAccessMode::ReadOnly });
    assert!(grant_cwd.is_ok(), "{grant_cwd:?}");
    let grant = mcp_sandbox::grant_filesystem_scope(&identity, &mcp_sandbox::FilesystemScope { path: workspace.clone(), access_mode: mcp_sandbox::FilesystemAccessMode::ReadWrite });
    assert!(grant.is_ok(), "{grant:?}");

    let spawn_result = mcp_sandbox::spawn_trusted(&spec, &identity);
    assert!(spawn_result.is_ok(), "confinement-control spawn_trusted must succeed: {spawn_result:?}");
    let mut child = spawn_result.unwrap();
    std::thread::sleep(std::time::Duration::from_millis(3000));
    child.start_kill();
    std::thread::sleep(std::time::Duration::from_millis(500));

    let result = std::fs::read_to_string(&out_file).unwrap_or_else(|e| panic!("probe did not write its own result file: {e}"));
    assert_eq!(result, "not_loaded", "a DLL planted only in a separate RW workspace (never cwd, never the application directory) must remain entirely unresolvable via basename search, got {result:?}. If this assertion fails, the confinement model this crate relies on for child security is broken and the architecture STOP condition applies.");

    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &install_dir, mcp_sandbox::FilesystemAccessMode::ReadOnly);
    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &cwd, mcp_sandbox::FilesystemAccessMode::ReadOnly);
    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &workspace, mcp_sandbox::FilesystemAccessMode::ReadWrite);
    let _ = mcp_sandbox::retire_registration(&identity);
    let _ = std::fs::remove_dir_all(&install_dir);
    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&workspace);
}
