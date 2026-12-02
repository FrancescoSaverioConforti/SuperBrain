# Isolated acceptance run for the 4 production-API integration tests

`dll_planting_hardened_control.rs`, `dll_planting_positive_control.rs`,
`m84_authority_root_regressions.rs`, and
`m84_script_and_python_confinement_regressions.rs` call `mcp-sandbox`'s
real, unmodified public API (`grant_filesystem_scope`, `spawn_trusted`,
...), which always resolves its trusted state under the **current
Windows user's** real `%LOCALAPPDATA%`
(`SHGetKnownFolderPath(FOLDERID_LocalAppData)` — never the env var, and
never overridable by a caller; see `windows/trusted_paths.rs`'s own doc
comment). There is deliberately no test-only seam to point this
elsewhere: a caller-side override would weaken the exact trust boundary
`mcp-sandbox` exists to enforce.

So these 4 files are run under a **separate, disposable Windows user
account** instead — real OS-level isolation, zero `mcp-sandbox` source
changes, nothing for a careless `cargo test` to accidentally reach.
Every other test in this crate (`cargo test -p mcp-sandbox --lib`, plus
`dependency_boundary.rs`) is already hermetic today and needs none of
this.

**A bare `cargo test -p mcp-sandbox --all-features` under your own
normal account will still attempt these 4 and corrupt/pollute your own
real registry if it ever races concurrently** — this is a pre-existing
property of these specific black-box files, not something this
procedure changes. If you want to prevent that outright, exclude them
from an ordinary run:

```powershell
cargo test -p mcp-sandbox --lib
cargo test -p mcp-sandbox --test dependency_boundary
```

## One-time setup (elevated, administrator PowerShell)

Run `scripts/provision-mcpsandboxtest.ps1` once, elevated. It creates a
**standard, non-administrator** local user `McpSandboxTest` with a
randomly-generated password that lives only in that elevated process's
memory — the script never prints, logs, or saves it. **You will be
asked to set/know this account's password yourself** (the script pauses
for you to set it via `net user McpSandboxTest *` if you'd rather choose
it interactively than have one silently generated you'd then have no
way to retrieve).

## Running the isolated suite

From an **ordinary, non-elevated** PowerShell window, as yourself:

```powershell
cd C:\Users\fsave\Desktop\Python_code\SuperBrain
powershell -File crates\mcp-sandbox\scripts\run-isolated-acceptance.ps1
```

This will:
1. Prompt you once for `McpSandboxTest`'s credential (`Get-Credential`,
   a real Windows secure-string dialog — the password never appears in
   any script, log file, or this terminal's scrollback).
2. Run the 4 test binaries, serially, under that account, via
   `Start-Process -Credential ... -Wait`.
3. Print each test's pass/fail result.
4. Run the cleanup script automatically afterward (also on failure or
   `Ctrl+C` — see below).

## Cleanup

`scripts/cleanup-mcpsandboxtest.ps1` runs automatically at the end of
`run-isolated-acceptance.ps1` (success, failure, or interruption, via a
PowerShell `try`/`finally`). It is also safe to run manually at any
time:

```powershell
powershell -File crates\mcp-sandbox\scripts\cleanup-mcpsandboxtest.ps1
```

It verifies and removes, in order:
- Any test scratch directories left under `McpSandboxTest`'s own
  `%TEMP%`.
- `McpSandboxTest`'s AppContainer profiles
  (`%LOCALAPPDATA%\Packages\McpSandboxTest*` under that account's own
  profile).
- `McpSandboxTest`'s own `%LOCALAPPDATA%\SuperBrain\mcp-sandbox`
  ACL-journal tree (this account's test registry — never touches your
  own real one, which lives under a completely different account
  profile and was never referenced by this account's session at all).
- The account's user profile directory
  (`C:\Users\McpSandboxTest\...`), via `Remove-LocalUser` +
  `Remove-Item` on the profile path.
- The `McpSandboxTest` local user account itself (requires the
  elevated `scripts/deprovision-mcpsandboxtest.ps1`, since account
  deletion needs administrator rights — this step is reported as a
  **remaining manual step** if run non-elevated, never silently
  skipped and claimed done).

The script prints an explicit verification report naming every
resource it checked and whether it was found/removed — "cleanup
succeeded" is never claimed without that report showing zero residue.
