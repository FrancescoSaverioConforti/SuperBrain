//! M8.4 §12: DLL-planting POSITIVE control. Runs in its OWN, separate
//! test-binary process (never the `--lib` unit-test process, and never
//! the hardened-control binary below) specifically so this process's
//! own DLL search order is GUARANTEED never to have been hardened by
//! anything -- `dll_hardening::ensure_cwd_removed_from_dll_search_order`
//! is process-wide and permanent once called, so proving the
//! vulnerability is real requires a process where it was NEVER called.
//! Uses `spawn_sandboxed` directly (never `spawn_trusted`, which always
//! applies hardening) to spawn the real adversarial probe pair under
//! the real AppContainer sandbox, with the marker DLL planted in the
//! sandboxed child's own writable working directory.

#[path = "common/dll_planting_helpers.rs"]
mod helpers;

use mcp_sandbox::{FilesystemAccessMode, FilesystemScope, NetworkScope, ResourceCeilings, SandboxRequest, TrustedExecutable, TrustedWorkingDirectory};

#[test]
fn dll_planting_positive_control_succeeds_without_hardening() {
    let scratch = helpers::unique_scratch_dir("positive");
    let dll_basename = format!("dllplantmarker{}.dll", uuid::Uuid::new_v4().simple());
    let dll_path = scratch.join(&dll_basename);
    let exe_path = scratch.join("probe.exe");
    helpers::compile_marker_dll(&scratch, &dll_path);
    helpers::compile_probe_exe(&scratch, &exe_path);

    // Fix up the probe exe's own identity requirements: single-link,
    // non-reparse -- rustc's own output already satisfies this (a
    // freshly-created file, never hard-linked).
    let out_file = scratch.join("result.txt");

    let identity = helpers::identity_guard::register_test_identity("DllPosCtl");

    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
    let request = SandboxRequest {
        identity: identity.clone(),
        executable: TrustedExecutable { command: exe_path.clone(), script: None },
        working_directory: TrustedWorkingDirectory { path: scratch.clone() },
        filesystem_scopes: vec![FilesystemScope { path: scratch.clone(), access_mode: FilesystemAccessMode::ReadWrite }],
        network: NetworkScope::None,
        resource_ceilings: ResourceCeilings::default(),
        environment: vec![("SystemRoot".to_string(), system_root)],
        args: vec![dll_basename.clone(), out_file.display().to_string()],
    };

    // Grant ReadWrite on the scratch dir so the AppContainer child can
    // actually write its own result file (and read the planted DLL).
    let grant = mcp_sandbox::grant_filesystem_scope(&identity, &FilesystemScope { path: scratch.clone(), access_mode: FilesystemAccessMode::ReadWrite });
    assert!(grant.is_ok(), "{grant:?}");

    let spawn_result = mcp_sandbox::spawn_sandboxed(&request);
    assert!(spawn_result.is_ok(), "positive-control spawn must succeed: {spawn_result:?}");
    let mut child = spawn_result.unwrap();
    std::thread::sleep(std::time::Duration::from_millis(3000));
    child.start_kill();
    std::thread::sleep(std::time::Duration::from_millis(500));

    let result = std::fs::read_to_string(&out_file).unwrap_or_else(|e| panic!("probe did not write its own result file: {e}"));
    assert_eq!(result, "loaded_with_marker", "WITHOUT hardening, the planted DLL in the writable CWD must be loaded -- this is the real vulnerability the hardening in spawn_trusted exists to close");

    let _ = mcp_sandbox::revoke_filesystem_scope(&identity, &scratch, FilesystemAccessMode::ReadWrite);
    let _ = mcp_sandbox::retire_registration(&identity);
    let _ = std::fs::remove_dir_all(&scratch);
}
