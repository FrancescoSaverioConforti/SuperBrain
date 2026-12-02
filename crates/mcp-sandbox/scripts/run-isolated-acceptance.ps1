# M8.6b.2 - runs the 4 real-public-API mcp-sandbox integration tests
# under the dedicated, disposable McpSandboxTest account instead of the
# invoking user's own real account, so they can never touch the real
# production %LOCALAPPDATA%\SuperBrain\mcp-sandbox registry.
#
# Run from an ORDINARY (non-elevated) PowerShell prompt, from the repo
# root. See ../tests/ISOLATED_ACCEPTANCE.md.

$ErrorActionPreference = "Stop"
$AccountName = "McpSandboxTest"
$repoRoot = (Resolve-Path "$PSScriptRoot\..\..\..").Path
$runId = [guid]::NewGuid().ToString()
$lockPath = Join-Path $env:TEMP "mcp-sandbox-isolated-acceptance.lock"
$resultsPath = Join-Path $env:TEMP "mcp-sandbox-isolated-acceptance-results-$runId.json"
$manifestPath = Join-Path $PSScriptRoot "mcpsandboxtest-provision-manifest.json"
$stagingDir = $null
$lockHandle = $null
$results = @()

function Write-Section($text) {
    Write-Output ""
    Write-Output "=== $text ==="
}

function Invoke-Checked {
    # NOTE: the parameter must NOT be named $Args -- that is PowerShell's
    # own reserved automatic variable (the function's unbound positional
    # arguments), and naming a parameter the same corrupts `@Args`
    # splatting into the native command (reproduced directly: icacls
    # received garbled arguments and returned its own usage/help text,
    # exit 160, instead of running).
    param([string]$Exe, [string[]]$CmdArgs, [string]$Description)
    & $Exe @CmdArgs
    if ($LASTEXITCODE -ne 0) {
        throw "$Description failed (exit $LASTEXITCODE): $Exe $($CmdArgs -join ' ')"
    }
}

try {
    Write-Section "Exclusive run ownership"
    try {
        $lockHandle = [System.IO.File]::Open($lockPath, [System.IO.FileMode]::OpenOrCreate, [System.IO.FileAccess]::ReadWrite, [System.IO.FileShare]::None)
    } catch {
        Write-Error "Another isolated-acceptance run appears to already be in progress (lock held at $lockPath). Refusing to start a second, overlapping run against the same McpSandboxTest profile."
        exit 1
    }
    $writer = New-Object System.IO.StreamWriter($lockHandle)
    $writer.WriteLine($runId)
    $writer.Flush()

    Write-Section "Verifying McpSandboxTest's identity (by SID, not name)"
    if (-not (Test-Path $manifestPath)) {
        Write-Error "No provisioning manifest found at $manifestPath -- run provision-mcpsandboxtest.ps1 (elevated) first."
        exit 1
    }
    $manifest = Get-Content $manifestPath -Raw | ConvertFrom-Json
    $liveAccount = Get-LocalUser -Name $AccountName -ErrorAction SilentlyContinue
    if (-not $liveAccount) {
        Write-Error "'$AccountName' does not exist. Run provision-mcpsandboxtest.ps1 (elevated) first."
        exit 1
    }
    if ($liveAccount.SID.Value -ne $manifest.sid) {
        Write-Error "'$AccountName' currently has SID $($liveAccount.SID.Value), but the provisioning manifest recorded $($manifest.sid) -- this is NOT the account this toolkit originally provisioned (it was deleted and a different account created with the same name since). Refusing to proceed. Re-run provisioning and regenerate the manifest."
        exit 1
    }
    Write-Output "Confirmed: '$AccountName' SID matches the provisioning manifest ($($manifest.sid))."

    Write-Section "Building the 4 integration-test binaries (under your own account, as usual)"
    Push-Location $repoRoot
    # PowerShell 5.1 wraps a native command's stderr output in a
    # NativeCommandError under $ErrorActionPreference = "Stop", even
    # for cargo's own innocuous "Finished ..." line -- `cargo` itself
    # exits 0, but a plain `2>&1` here would throw a false failure.
    # Capture stdout/stderr into separate files instead, never redirect
    # stderr through the pipeline.
    $buildStdoutPath = Join-Path $env:TEMP "mcp-sandbox-isolated-build-$runId.stdout.json"
    $buildStderrPath = Join-Path $env:TEMP "mcp-sandbox-isolated-build-$runId.stderr.txt"
    $buildProc = Start-Process -FilePath "cargo" -ArgumentList "test", "-p", "mcp-sandbox", "--tests", "--no-run", "--message-format=json" -RedirectStandardOutput $buildStdoutPath -RedirectStandardError $buildStderrPath -PassThru -Wait -NoNewWindow
    $buildExitCode = $buildProc.ExitCode
    $buildOutput = Get-Content $buildStdoutPath -ErrorAction SilentlyContinue
    $buildStderr = Get-Content $buildStderrPath -Raw -ErrorAction SilentlyContinue
    Pop-Location
    Remove-Item $buildStdoutPath, $buildStderrPath -ErrorAction SilentlyContinue
    if ($buildExitCode -ne 0) {
        Write-Error "cargo build failed (exit $buildExitCode):`n$buildStderr"
        exit 1
    }

    $targets = @(
        "dll_planting_hardened_control",
        "dll_planting_positive_control",
        "m84_authority_root_regressions",
        "m84_script_and_python_confinement_regressions"
    )

    $executables = @{}
    foreach ($line in $buildOutput) {
        if ($line -match '"executable":"([^"]+)"') {
            $path = $matches[1] -replace '\\\\', '\'
            foreach ($t in $targets) {
                if ($path -like "*\$t-*.exe") {
                    $executables[$t] = $path
                }
            }
        }
    }
    foreach ($t in $targets) {
        if (-not $executables.ContainsKey($t)) {
            Write-Error "Could not locate the compiled binary for test target '$t'."
            exit 1
        }
    }

    # Stage copies under C:\Windows\Temp, NOT this account's own TEMP
    # (which lives under C:\Users\<invoking-user>\...) -- discovered
    # during real-run diagnosis: a child process's own working
    # directory must be TRAVERSABLE by the target token for every
    # ancestor directory in the path, not merely readable at the final
    # component. Granting McpSandboxTest an ACE on the staging dir
    # itself was not enough, because C:\Users\<invoking-user>\AppData\
    # Local\Temp itself has no ACE for McpSandboxTest at all (confirmed:
    # Start-Process -Credential failed with "Nome di directory non
    # valido" / invalid directory name, resolved by moving off that
    # profile tree entirely, not by adding more ACEs up the chain,
    # which would have meant granting McpSandboxTest traversal into
    # the invoking user's own profile -- exactly what this design must
    # avoid). C:\Windows\Temp is writable/traversable by any
    # authenticated local user by default, with no profile-ownership
    # implications. McpSandboxTest still gets read+execute ACL'd on
    # only its own staging subdirectory -- never on the repo, never on
    # this account's own profile, never on any credential store.
    Write-Section "Staging binaries for McpSandboxTest (narrowly scoped -- no access to the repo, your profile, or credentials)"
    $stagingDir = Join-Path "C:\Windows\Temp" ("mcp-sandbox-isolated-staging-" + $runId)
    New-Item -ItemType Directory -Path $stagingDir | Out-Null
    foreach ($t in $targets) {
        Copy-Item $executables[$t] (Join-Path $stagingDir "$t.exe")
    }
    # M8.6b.2 real-run fix (second iteration -- icacls itself abandoned
    # here): both the original 4-separate-/grant:r sequence AND the
    # later "all grants in one icacls invocation" fix (which tested
    # fine from an ELEVATED session, never caught that gap until a
    # real non-elevated run) ended up leaving this directory with a
    # COMPLETELY EMPTY DACL (confirmed directly via icacls read-back:
    # zero trustees, owner still fsave) -- icacls was silently
    # returning exit 0 while not actually applying any grant, under
    # the real non-elevated execution context this script runs in.
    # Rather than keep chasing icacls's own undocumented behavior here,
    # this now sets the DACL directly via .NET's
    # System.Security.AccessControl API (Set-Acl), which raises a real,
    # catchable exception on failure instead of a silent partial
    # no-op, and the result is read back and verified explicitly below
    # before proceeding -- never trusted on faith.
    $acl = New-Object System.Security.AccessControl.DirectorySecurity
    $acl.SetAccessRuleProtection($true, $false) # disable inheritance, don't preserve inherited rules
    $invokingUserAccount = New-Object System.Security.Principal.NTAccount("$($env:USERDOMAIN)\$($env:USERNAME)")
    $systemAccount = New-Object System.Security.Principal.NTAccount("SYSTEM")
    $adminsAccount = New-Object System.Security.Principal.NTAccount("Administrators")
    $mcpSandboxTestSid = New-Object System.Security.Principal.SecurityIdentifier($manifest.sid)
    $inheritFlags = [System.Security.AccessControl.InheritanceFlags]"ContainerInherit, ObjectInherit"
    $propFlags = [System.Security.AccessControl.PropagationFlags]::None
    $acl.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule($invokingUserAccount, "FullControl", $inheritFlags, $propFlags, "Allow")))
    $acl.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule($systemAccount, "FullControl", $inheritFlags, $propFlags, "Allow")))
    $acl.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule($adminsAccount, "FullControl", $inheritFlags, $propFlags, "Allow")))
    # Modify, not read+execute-only: the profile-loading probe and
    # every spawned test binary write their own output/log files
    # directly into this staging directory (stdout/stderr redirection,
    # the profile probe's own output file) -- genuinely needs write
    # access. Still scoped to only this one disposable staging
    # directory -- never the repo, never the invoking user's profile.
    $acl.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule($mcpSandboxTestSid, "Modify", $inheritFlags, $propFlags, "Allow")))
    Set-Acl -Path $stagingDir -AclObject $acl

    # Verify, explicitly, that the DACL this script just intended to
    # write is actually what is now on disk -- never assume Set-Acl's
    # lack of an exception means success, after the icacls experience
    # above.
    $verifyAcl = Get-Acl -Path $stagingDir
    $expectedSids = @($invokingUserAccount.Translate([System.Security.Principal.SecurityIdentifier]).Value, "S-1-5-18", (New-Object System.Security.Principal.NTAccount("Administrators")).Translate([System.Security.Principal.SecurityIdentifier]).Value, $manifest.sid)
    $actualSids = $verifyAcl.Access | ForEach-Object { $_.IdentityReference.Translate([System.Security.Principal.SecurityIdentifier]).Value }
    $missing = $expectedSids | Where-Object { $_ -notin $actualSids }
    if ($missing) {
        throw "Set-Acl on $stagingDir did not actually apply all intended grants -- missing SIDs: $($missing -join ', '). Actual ACEs present: $($actualSids -join ', ')"
    }
    Write-Output "Staged at $stagingDir, granted McpSandboxTest (by SID) Modify there only -- verified by reading the DACL back, not assumed. Repo and your own profile ACLs are untouched."

    Write-Section "Credential for McpSandboxTest (typed securely -- never shown, logged, or saved)"
    # `Get-Credential`'s GUI dialog can silently fail to appear (hangs
    # with no visible window, not interruptible by Ctrl+C) when this
    # script is launched via `powershell -File ...` without a full
    # interactive console host attached -- confirmed during a real
    # run. `Read-Host -AsSecureString` prompts directly in THIS
    # console instead, with no dependency on a GUI host, and still
    # masks the input (shown as asterisks, never echoed in plaintext).
    $securePassword = Read-Host -Prompt "Enter $AccountName's password to run the isolated acceptance suite" -AsSecureString
    $cred = New-Object System.Management.Automation.PSCredential($AccountName, $securePassword)

    Write-Section "Loading and verifying McpSandboxTest's Windows profile"
    # A trivial command run under the credential forces Windows to
    # materialize the account's real user profile (registry hive,
    # C:\Users\McpSandboxTest\...) on first use -- the same mechanism
    # a real interactive logon triggers. Verified explicitly below,
    # never assumed.
    $profileProbeOut = Join-Path $stagingDir "profile-probe.txt"
    $probe = Start-Process -FilePath "cmd.exe" -ArgumentList "/c", "whoami /user > `"$profileProbeOut`" 2>&1" -Credential $cred -WorkingDirectory $stagingDir -PassThru -Wait -WindowStyle Hidden
    if ($probe.ExitCode -ne 0) {
        throw "Profile-loading probe command failed (exit $($probe.ExitCode)) -- cannot confirm McpSandboxTest's profile loaded correctly."
    }
    $probeOutput = Get-Content $profileProbeOut -Raw -ErrorAction SilentlyContinue
    if (-not ($probeOutput -match [regex]::Escape($manifest.sid))) {
        throw "Profile-loading probe ran, but its output does not contain McpSandboxTest's own SID ($($manifest.sid)) -- got: $probeOutput"
    }
    $testUserProfilePath = $null
    try {
        $profileRegPath = "HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList\$($manifest.sid)"
        if (Test-Path $profileRegPath) {
            $testUserProfilePath = (Get-ItemProperty -Path $profileRegPath -Name ProfileImagePath -ErrorAction SilentlyContinue).ProfileImagePath
        }
    } catch {}
    if (-not $testUserProfilePath -or -not (Test-Path $testUserProfilePath)) {
        throw "McpSandboxTest's profile directory could not be confirmed via the registry ProfileList after the probe ran. Aborting rather than guessing a path."
    }
    Write-Output "Confirmed: McpSandboxTest's profile loaded at $testUserProfilePath (resolved by SID via ProfileList, never assumed to be C:\Users\McpSandboxTest)."

    Write-Section "Preflight: rustc/linker availability under McpSandboxTest (via the identity_guard preflight test itself)"
    # The real preflight test (a_preflight_rustc_and_linker_are_available,
    # compiled into every one of these 4 binaries) is run here FIRST,
    # standalone, so a toolchain problem is caught before the real
    # adversarial tests even attempt it.
    $firstTarget = $targets[0]
    $preflightExe = Join-Path $stagingDir "$firstTarget.exe"
    $preflightOut = Join-Path $stagingDir "preflight.stdout.txt"
    $preflightErr = Join-Path $stagingDir "preflight.stderr.txt"
    $preflightProc = Start-Process -FilePath $preflightExe -ArgumentList "a_preflight_rustc_and_linker_are_available", "--exact" -Credential $cred -WorkingDirectory $stagingDir -RedirectStandardOutput $preflightOut -RedirectStandardError $preflightErr -PassThru -Wait -WindowStyle Hidden
    if ($preflightProc.ExitCode -ne 0) {
        Write-Output (Get-Content $preflightOut -Raw -ErrorAction SilentlyContinue)
        Write-Output (Get-Content $preflightErr -Raw -ErrorAction SilentlyContinue)
        throw "Preflight rustc/linker check failed under McpSandboxTest (exit $($preflightProc.ExitCode)) -- confirm the toolchain is reachable for this account before continuing."
    }
    Write-Output "Preflight OK: rustc + linker work under McpSandboxTest."

    Write-Section "Running the 4 tests under McpSandboxTest, serially"
    foreach ($t in $targets) {
        $exePath = Join-Path $stagingDir "$t.exe"
        $outFile = Join-Path $stagingDir "$t.stdout.txt"
        $errFile = Join-Path $stagingDir "$t.stderr.txt"
        Write-Output "--- $t ---"
        $proc = Start-Process -FilePath $exePath -ArgumentList "--test-threads=1" -Credential $cred -WorkingDirectory $stagingDir -RedirectStandardOutput $outFile -RedirectStandardError $errFile -PassThru -Wait -WindowStyle Hidden
        $exitCode = $proc.ExitCode
        $stdout = Get-Content $outFile -Raw -ErrorAction SilentlyContinue
        $stderr = Get-Content $errFile -Raw -ErrorAction SilentlyContinue
        Write-Output $stdout
        if ($stderr) { Write-Output "[stderr] $stderr" }
        $passed = ($exitCode -eq 0)
        $results += [PSCustomObject]@{ target = $t; exit_code = $exitCode; passed = $passed; stdout = $stdout; stderr = $stderr }
        Write-Output "$t -> exit code $exitCode, $(if ($passed) { 'PASSED' } else { 'FAILED' })"
    }

    $resultsPayload = [PSCustomObject]@{
        run_id          = $runId
        account_sid     = $manifest.sid
        profile_path    = $testUserProfilePath
        results         = $results
    }
    $resultsPayload | ConvertTo-Json -Depth 5 | Out-File $resultsPath -Encoding utf8
    Write-Section "Summary"
    $results | ForEach-Object { Write-Output "$($_.target): $(if ($_.passed) { 'PASS' } else { 'FAIL' })" }
    Write-Output "Full results written to $resultsPath"
}
finally {
    Write-Section "Running cleanup (always, success/failure/interruption)"
    # Pass the already-collected credential through if we got far
    # enough to have one -- discovered during a real run: cleanup_test_identity
    # (and any other read of McpSandboxTest's own ACL-journal) must run
    # AS McpSandboxTest itself, since that registry's own DACL
    # deliberately excludes every other account, including the
    # invoking user -- the same protection that guards the real
    # production registry from an AppContainer process. If no
    # credential was ever collected (an early failure, e.g. during
    # build or staging), cleanup still runs and reports what it can
    # without it.
    if ($cred) {
        & "$PSScriptRoot\cleanup-mcpsandboxtest.ps1" -StagingDir $stagingDir -RunId $runId -Credential $cred
    } else {
        & "$PSScriptRoot\cleanup-mcpsandboxtest.ps1" -StagingDir $stagingDir -RunId $runId
    }

    if ($lockHandle) {
        $lockHandle.Close()
        Remove-Item -Path $lockPath -Force -ErrorAction SilentlyContinue
    }
}
