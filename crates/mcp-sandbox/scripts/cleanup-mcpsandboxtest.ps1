# M8.6b.2 - removes every resource created for the isolated acceptance
# run. Safe to run standalone, repeatedly, non-elevated (full account
# removal needs the elevated deprovision script). Prints an explicit
# verification report; never claims success without it. Enumeration
# errors (permission denied, etc.) are reported as UNKNOWN, never as
# evidence a resource is already absent.

param(
    [string]$StagingDir = $null,
    [string]$RunId = $null,
    [System.Management.Automation.PSCredential]$Credential = $null
)

$ErrorActionPreference = "Continue"
$AccountName = "McpSandboxTest"
$manifestPath = Join-Path $PSScriptRoot "mcpsandboxtest-provision-manifest.json"
$cleanupManifestPath = Join-Path $env:TEMP "mcp-sandbox-cleanup-manifest.json"
$report = @()

# --- Status values, explicit, never implied by a bare boolean ---
# "removed"   : existed before, confirmed gone now.
# "clean"     : did not exist before (nothing to do) -- confirmed by a
#               successful enumeration that found nothing, not by a
#               failed enumeration.
# "unknown"   : enumeration itself failed (permission denied, etc.) --
#               NEVER reported as "clean."
# "remaining" : existed before, confirmed still present (or removal
#               attempt failed).

function Add-Report($resource, $path, $status, $detail = "") {
    $script:report += [PSCustomObject]@{ resource = $resource; path = $path; status = $status; detail = $detail }
}

function Remove-DirChecked($label, $path) {
    try {
        $existed = Test-Path $path -ErrorAction Stop
    } catch {
        Add-Report $label $path "unknown" "enumeration failed: $_"
        return
    }
    if (-not $existed) {
        Add-Report $label $path "clean"
        return
    }
    try {
        Remove-Item -Path $path -Recurse -Force -ErrorAction Stop
        $stillThere = Test-Path $path -ErrorAction Stop
        if ($stillThere) { Add-Report $label $path "remaining" "removal attempted but path still present" }
        else { Add-Report $label $path "removed" }
    } catch {
        # A directory left with an empty/protected DACL (e.g. from an
        # icacls sequence interrupted mid-way, before this script's own
        # fix that applies every grant in one atomic write) can deny
        # even its own owner direct removal. The owner always retains
        # an implicit WRITE_DAC right, so `icacls /reset` (restoring
        # inherited defaults) is a safe, narrowly-scoped recovery for
        # exactly this shape of leftover -- confirmed during real-run
        # diagnosis. Only attempted as a fallback after a direct
        # removal already failed, never as the first attempt.
        try {
            icacls $path /reset /T /C /Q | Out-Null
            Remove-Item -Path $path -Recurse -Force -ErrorAction Stop
            $stillThere = Test-Path $path -ErrorAction Stop
            if ($stillThere) { Add-Report $label $path "remaining" "removal failed even after icacls /reset fallback" }
            else { Add-Report $label $path "removed" "required an icacls /reset fallback (protected/empty DACL from an interrupted prior run)" }
        } catch {
            # A SECOND, different shape of leftover found during a real
            # run: mcp-sandbox's OWN production code deliberately
            # restricts its ACL-journal directory's DACL to exactly the
            # ONE trusted account that created it (the same
            # restrict_directory_to_current_user_only logic that
            # protects the real production registry from an
            # AppContainer process) -- McpSandboxTest's own real
            # acl-journal tree is correctly, intentionally inaccessible
            # to this script running as the INVOKING user (fsave), and
            # `icacls /reset` alone cannot fix that (icacls itself needs
            # ownership/WRITE_DAC on the object to act on it at all).
            # `takeown` can reclaim ownership for Administrators, but
            # ONLY if this script is itself running elevated -- this is
            # explicitly NOT attempted otherwise, since this toolkit
            # must not require the test runner to run elevated for its
            # normal path; this is a fallback for the elevated cleanup
            # case only (matching deprovision-mcpsandboxtest.ps1's own
            # elevated-only scope).
            $isElevated = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
            if ($isElevated) {
                try {
                    # `/D Y` is NOT a valid confirmation value for
                    # takeown on this localized Windows build (its own
                    # help text's example uses `/D N`) -- found during
                    # real-run diagnosis ("ERRORE: Sintassi non valida"
                    # for `/D Y`). `/D N` suppresses the per-file
                    # overwrite-confirmation prompt the same way.
                    takeown /F $path /A /R /D N | Out-Null
                    icacls $path /reset /T /C /Q | Out-Null
                    Remove-Item -Path $path -Recurse -Force -ErrorAction Stop
                    $stillThere = Test-Path $path -ErrorAction Stop
                    if ($stillThere) { Add-Report $label $path "remaining" "removal failed even after takeown+icacls/reset fallback" }
                    else { Add-Report $label $path "removed" "required an elevated takeown fallback (directory's own DACL deliberately excluded the invoking user -- mcp-sandbox's own trusted-root protection working as designed)" }
                } catch {
                    Add-Report $label $path "unknown" "removal failed even after the elevated takeown fallback: $_"
                }
            } else {
                Add-Report $label $path "remaining" "this directory's own DACL deliberately excludes the invoking user (mcp-sandbox's own trusted-root protection, working as designed) -- re-run cleanup ELEVATED to remove it, or remove it while logged in as McpSandboxTest itself"
            }
        }
    }
}

Write-Output "=== M8.6b.2 cleanup verification ==="

$cleanupManifest = [PSCustomObject]@{
    cleanup_started_at_utc = (Get-Date).ToUniversalTime().ToString("o")
    run_id                 = $RunId
    staging_dir            = $StagingDir
}
$cleanupManifest | ConvertTo-Json | Out-File $cleanupManifestPath -Encoding utf8

# --- 1. Resolve the account's real SID from the provisioning manifest (never by name alone) ---
$manifest = $null
if (Test-Path $manifestPath) {
    try { $manifest = Get-Content $manifestPath -Raw | ConvertFrom-Json } catch {}
}
$liveAccount = Get-LocalUser -Name $AccountName -ErrorAction SilentlyContinue
$sid = $null
if ($manifest -and $liveAccount -and $liveAccount.SID.Value -eq $manifest.sid) {
    $sid = $manifest.sid
} elseif ($liveAccount) {
    Add-Report "account identity check" "(local user)" "unknown" "an account named $AccountName exists but its SID does not match the provisioning manifest (or no manifest found) -- refusing to assume it is the same account this toolkit created"
} else {
    Add-Report "account identity check" "(local user)" "clean" "no account named $AccountName exists"
}

# --- 2. Terminate only test-owned processes (matched by owning SID, not name) before touching any files ---
#
# CRITICAL FIX (found during a real run): the previous version of this
# block had a real bug that terminated unrelated system/invoking-user
# processes (confirmed: explorer.exe, svchost.exe, msedge.exe, and
# dozens of others were killed -- `$owner.Sid -eq $sid` was NOT
# correctly filtering, most likely because `Invoke-CimMethod ...
# GetOwnerSid` on a process this account cannot query returns an
# object whose own `.ReturnValue` is non-zero but whose `.Sid`
# property is still present/comparable in a way that slipped past the
# catch block, so almost every enumerable process matched). Rewritten
# to explicitly check ReturnValue -eq 0 (success) AND a real SID string
# comparison, inside the SAME try/catch, with every non-matching or
# unqueryable process explicitly excluded -- and to NEVER call
# Stop-Process automatically. Termination is now a MANUAL, confirmed
# step: this script only REPORTS which processes it believes are
# test-owned, by exact SID, and leaves killing them to the operator,
# because an automated false positive here can kill real desktop
# session processes, as it just did.
if ($sid) {
    try {
        $allProcesses = Get-CimInstance Win32_Process -ErrorAction Stop
        $testProcesses = @()
        foreach ($p in $allProcesses) {
            try {
                $ownerResult = Invoke-CimMethod -InputObject $p -MethodName GetOwnerSid -ErrorAction Stop
                if ($ownerResult.ReturnValue -eq 0 -and $ownerResult.Sid -is [string] -and $ownerResult.Sid -ceq $sid) {
                    $testProcesses += $p
                }
            } catch {
                # Cannot query this process's owner (e.g. a protected
                # system process) -- explicitly NOT a match. Never
                # treat an unqueryable process as test-owned.
                continue
            }
        }
        if ($testProcesses) {
            foreach ($p in $testProcesses) {
                Add-Report "test-owned process (NOT auto-terminated)" "pid $($p.ProcessId) ($($p.Name))" "remaining" "confirmed owned by McpSandboxTest's SID -- review and terminate manually with: Stop-Process -Id $($p.ProcessId) -Force"
            }
        } else {
            Add-Report "test-owned processes" "(enumeration)" "clean" "none found running as this SID"
        }
    } catch {
        Add-Report "test-owned processes" "(enumeration)" "unknown" "process enumeration failed: $_"
    }
}

# --- 3. This run's own staging directory + any leftover ones from a prior interrupted run ---
if ($StagingDir) {
    Remove-DirChecked "staging directory (this run, id=$RunId)" $StagingDir
}
try {
    $leftoverStaging = Get-ChildItem $env:TEMP -Directory -Filter "mcp-sandbox-isolated-staging-*" -ErrorAction Stop
    foreach ($d in $leftoverStaging) {
        if (-not $StagingDir -or $d.FullName -ne $StagingDir) {
            Remove-DirChecked "leftover staging directory (different run)" $d.FullName
        }
    }
} catch {
    Add-Report "leftover staging directories" "$env:TEMP\mcp-sandbox-isolated-staging-*" "unknown" "enumeration failed: $_"
}

# --- 4. McpSandboxTest's own profile tree -- resolved by SID via ProfileList, never assumed to be C:\Users\McpSandboxTest ---
$testUserProfilePath = $null
if ($sid) {
    try {
        $profileRegPath = "HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList\$sid"
        if (Test-Path $profileRegPath -ErrorAction Stop) {
            $testUserProfilePath = (Get-ItemProperty -Path $profileRegPath -Name ProfileImagePath -ErrorAction Stop).ProfileImagePath
        }
    } catch {
        Add-Report "profile path resolution" "HKLM:...\ProfileList\$sid" "unknown" "registry read failed: $_"
    }
}

if ($testUserProfilePath -and (Test-Path $testUserProfilePath -ErrorAction SilentlyContinue)) {
    # --- 4a. AppContainer profiles: deregister through mcp-sandbox's
    #          own real retire_registration API (DeleteAppContainerProfile),
    #          using the identity log this run's tests wrote BEFORE
    #          creating each profile -- never a bare directory delete,
    #          and never a name-pattern guess.
    #
    # CRITICAL FIX (found during a real run): running cleanup_test_identity
    # as the INVOKING user (fsave) always failed -- not with a generic
    # "Accesso negato" as first reported, but (confirmed directly)
    # UnresolvedAuthority, because McpSandboxTest's own acl-journal
    # directory has a DACL that deliberately excludes every other
    # account (the same restrict_directory_to_current_user_only
    # protection the real production registry relies on) -- fsave
    # cannot even READ that registry to resolve any identity's state.
    # This binary must run AS McpSandboxTest itself. Compiled under
    # fsave (as usual, repo access needed only for the build), then
    # the resulting .exe is copied into the staging dir (already
    # ACL'd for McpSandboxTest) and run there via the same
    # Start-Process -Credential pattern as the real test binaries --
    # never compiled/run directly as McpSandboxTest, which would
    # require granting that account access to the repo itself.
    $identityLogPath = Join-Path $testUserProfilePath "AppData\Local\SuperBrain\mcp-sandbox-test-harness\test-identities.log"
    if (Test-Path $identityLogPath -ErrorAction SilentlyContinue) {
        $identities = Get-Content $identityLogPath -ErrorAction SilentlyContinue | Where-Object { $_.Trim() -ne "" } | Select-Object -Unique
        if ($identities.Count -gt 0 -and -not $Credential) {
            foreach ($identity in $identities) {
                Add-Report "AppContainer profile (identity)" $identity "unknown" "no credential available to this cleanup invocation -- cleanup_test_identity must run as McpSandboxTest itself (its acl-journal excludes every other account), but no -Credential was passed. Re-run via run-isolated-acceptance.ps1, which supplies it automatically."
            }
        } elseif ($identities.Count -gt 0) {
            Push-Location "C:\Users\fsave\Desktop\Python_code\SuperBrain"
            $buildStdoutPath = Join-Path $env:TEMP "mcp-sandbox-cleanup-build-$([guid]::NewGuid()).stdout.txt"
            $buildStderrPath = Join-Path $env:TEMP "mcp-sandbox-cleanup-build-$([guid]::NewGuid()).stderr.txt"
            $buildProc = Start-Process -FilePath "cargo" -ArgumentList "build", "-p", "mcp-sandbox", "--example", "cleanup_test_identity", "--message-format=json" -RedirectStandardOutput $buildStdoutPath -RedirectStandardError $buildStderrPath -PassThru -Wait -NoNewWindow
            $buildOut = Get-Content $buildStdoutPath -ErrorAction SilentlyContinue
            Remove-Item $buildStdoutPath, $buildStderrPath -ErrorAction SilentlyContinue
            Pop-Location
            $cleanupExePath = $null
            if ($buildProc.ExitCode -eq 0) {
                foreach ($line in $buildOut) {
                    if ($line -match '"executable":"([^"]+cleanup_test_identity[^"]*)"') {
                        $cleanupExePath = $matches[1] -replace '\\\\', '\'
                    }
                }
            }
            if (-not $cleanupExePath -or -not (Test-Path $cleanupExePath -ErrorAction SilentlyContinue)) {
                foreach ($identity in $identities) {
                    Add-Report "AppContainer profile (identity)" $identity "unknown" "could not build/locate cleanup_test_identity.exe (build exit $($buildProc.ExitCode))"
                }
            } elseif ($StagingDir -and (Test-Path $StagingDir -ErrorAction SilentlyContinue)) {
                $cleanupExeStaged = Join-Path $StagingDir "cleanup_test_identity.exe"
                Copy-Item $cleanupExePath $cleanupExeStaged -Force
                foreach ($identity in $identities) {
                    $outFile = Join-Path $StagingDir "cleanup-$identity.stdout.txt"
                    $errFile = Join-Path $StagingDir "cleanup-$identity.stderr.txt"
                    $proc = Start-Process -FilePath $cleanupExeStaged -ArgumentList $identity -Credential $Credential -WorkingDirectory $StagingDir -RedirectStandardOutput $outFile -RedirectStandardError $errFile -PassThru -Wait -WindowStyle Hidden
                    $cleanupOut = (Get-Content $outFile -Raw -ErrorAction SilentlyContinue) + (Get-Content $errFile -Raw -ErrorAction SilentlyContinue)
                    if ($proc.ExitCode -eq 0) {
                        Add-Report "AppContainer profile (identity)" $identity "removed" "retire_registration succeeded"
                    } else {
                        Add-Report "AppContainer profile (identity)" $identity "remaining" "retire_registration refused/failed: $cleanupOut"
                    }
                }
            } else {
                foreach ($identity in $identities) {
                    Add-Report "AppContainer profile (identity)" $identity "unknown" "this run's own staging directory is gone -- cannot stage cleanup_test_identity.exe for McpSandboxTest to run"
                }
            }
        } else {
            Add-Report "AppContainer profiles (from identity log)" $identityLogPath "clean" "identity log exists but is empty"
        }
    } else {
        Add-Report "AppContainer profiles (from identity log)" $identityLogPath "clean" "no identity log found -- no identities were ever registered under this profile"
    }

    # --- 4b. Test registry tree + scratch dirs under this profile ---
    Remove-DirChecked "McpSandboxTest's own ACL-journal/registry tree" (Join-Path $testUserProfilePath "AppData\Local\SuperBrain")
    try {
        $scratchDirs = Get-ChildItem (Join-Path $testUserProfilePath "AppData\Local\Temp") -Directory -ErrorAction Stop | Where-Object { $_.Name -match "mcp-sandbox|f10-pin-test|confine-|appdirdep|authrootreg|scriptpy" }
        foreach ($d in $scratchDirs) { Remove-DirChecked "test scratch directory" $d.FullName }
        if (-not $scratchDirs) { Add-Report "test scratch directories" (Join-Path $testUserProfilePath "AppData\Local\Temp") "clean" }
    } catch {
        Add-Report "test scratch directories" (Join-Path $testUserProfilePath "AppData\Local\Temp") "unknown" "enumeration failed: $_"
    }

    # --- 4c. ACL grants: reconcile any remaining icacls grants to this SID on known repo-adjacent scratch roots ---
    # (filesystem-scope grants are revoked by each test's own body, or
    # by retire_registration's own refusal surfacing them above as
    # "remaining" -- this step only catches a grant on the staging dir
    # itself, which this script created.)
    if ($StagingDir -and (Test-Path $StagingDir -ErrorAction SilentlyContinue) -eq $false) {
        Add-Report "staging dir ACL grant to McpSandboxTest" $StagingDir "clean" "staging dir already removed above"
    }

    # --- 4d. The profile directory itself (removed via the account-removal step, which uses the supported Remove-LocalUser + profile deletion path, not a bare rmdir of an assumed path) ---
    Add-Report "profile directory (will be removed with the account)" $testUserProfilePath "remaining" "removed together with the account in step 5 below, via the supported profile-deletion path -- not deleted standalone to avoid orphaning the account's own profile registry entry"
} elseif ($sid) {
    Add-Report "McpSandboxTest profile tree" "(resolved via SID $sid)" "clean" "no profile has ever been loaded for this account (never logged in)"
}

# --- 5. The account itself -- requires elevation; uses Remove-LocalUser, the supported SID-based account+profile removal path ---
$isElevated = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if ($liveAccount -and -not $isElevated) {
    Add-Report "McpSandboxTest account + profile" "(local user, SID $($liveAccount.SID.Value))" "remaining" "requires elevation -- run deprovision-mcpsandboxtest.ps1 ELEVATED to finish"
} elseif ($liveAccount -and $isElevated) {
    try {
        Remove-LocalUser -Name $AccountName -ErrorAction Stop
        $stillExists = (Get-LocalUser -Name $AccountName -ErrorAction SilentlyContinue) -ne $null
        if ($stillExists) { Add-Report "McpSandboxTest account" "(local user)" "remaining" "Remove-LocalUser ran but the account is still present" }
        else { Add-Report "McpSandboxTest account" "(local user, was SID $($liveAccount.SID.Value))" "removed" }
    } catch {
        Add-Report "McpSandboxTest account" "(local user)" "unknown" "Remove-LocalUser failed: $_"
    }
} else {
    Add-Report "McpSandboxTest account" "(local user)" "clean" "no account exists"
}

$cleanupManifest | Add-Member -MemberType NoteProperty -Name "cleanup_finished_at_utc" -Value (Get-Date).ToUniversalTime().ToString("o") -Force
$cleanupManifest | Add-Member -MemberType NoteProperty -Name "report" -Value $report -Force
$cleanupManifest | ConvertTo-Json -Depth 5 | Out-File $cleanupManifestPath -Encoding utf8

Write-Output ""
Write-Output "--- Verification report ---"
$report | Format-Table -AutoSize -Wrap
$notClean = $report | Where-Object { $_.status -ne "removed" -and $_.status -ne "clean" }
if (-not $notClean) {
    Write-Output "CLEAN: no residual or unknown-status test resources found."
    Remove-Item -Path $cleanupManifestPath -Force -ErrorAction SilentlyContinue
} else {
    Write-Output "NOT FULLY CLEAN (or unverifiable): see table above. Cleanup manifest preserved at $cleanupManifestPath for interrupted-run recovery -- re-run this script to retry."
}
