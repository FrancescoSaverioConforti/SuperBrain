# M8.6b.2 - one-time provisioning for the dedicated test-isolation
# account. Run ONCE in an ELEVATED (Run as Administrator) PowerShell
# prompt. See ../tests/ISOLATED_ACCEPTANCE.md for the full procedure.
#
# This script never generates, prints, logs, or persists a password --
# you are prompted by `net user /add *`, which reads it from the
# console directly, twice, with no echo. It never creates a
# temporarily passwordless account at any point.
#
# A pre-existing account sharing this name is NEVER silently adopted:
# name collision alone proves nothing about what that account actually
# is, so this script refuses and stops for you to investigate.

$ErrorActionPreference = "Stop"
$AccountName = "McpSandboxTest"
$manifestPath = Join-Path $PSScriptRoot "mcpsandboxtest-provision-manifest.json"

$isElevated = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $isElevated) {
    Write-Error "This script must be run elevated (Run as Administrator). Aborting -- no changes made."
    exit 1
}

$existing = Get-LocalUser -Name $AccountName -ErrorAction SilentlyContinue
if ($existing) {
    Write-Error @"
An account named '$AccountName' already exists (SID: $($existing.SID)).
Refusing to adopt it -- a matching NAME proves nothing about what this
account actually is or who/what created it (it could be a leftover
from an unrelated tool, or a previous run's own account under a
different, now-unknown SID).

If you are certain this is safe to reuse, remove it first with
deprovision-mcpsandboxtest.ps1 (after running cleanup-mcpsandboxtest.ps1
non-elevated to verify/remove its resources), then re-run this script
to create a fresh account with a new SID.
"@
    exit 1
}

# An ORPHANED profile (directory + HKLM ProfileList registry entry, but
# NO live account) can exist if an account was deleted without first
# unloading its own registry hive cleanly -- discovered during a real
# run. Only treated as safe to remove automatically here because (a)
# no live account owns it (confirmed above), and (b) its registry hive
# is confirmed NOT currently loaded (checked below) -- a loaded hive
# means some process still holds it, which this script must not force
# through.
$orphanProfilePath = "C:\Users\$AccountName"
$profileListEntries = Get-ChildItem "HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList" -ErrorAction SilentlyContinue
$orphanEntry = $profileListEntries | Where-Object {
    (Get-ItemProperty -Path $_.PSPath -Name ProfileImagePath -ErrorAction SilentlyContinue).ProfileImagePath -eq $orphanProfilePath
}
if ($orphanEntry -or (Test-Path $orphanProfilePath)) {
    $orphanSid = if ($orphanEntry) { $orphanEntry.PSChildName } else { $null }
    $hiveLoaded = $orphanSid -and (Test-Path "Registry::HKEY_USERS\$orphanSid")
    if ($hiveLoaded) {
        Write-Error "An orphaned profile at $orphanProfilePath exists (SID $orphanSid) and its registry hive is STILL loaded in HKEY_USERS -- refusing to touch it while something may still hold it. Reboot, then re-run this script."
        exit 1
    }
    Write-Output "Found an orphaned profile at $orphanProfilePath (no live account owns it; hive confirmed not loaded) -- removing it before creating the new account."
    $cimProfile = if ($orphanSid) { Get-CimInstance -ClassName Win32_UserProfile -Filter "SID='$orphanSid'" -ErrorAction SilentlyContinue } else { $null }
    if ($cimProfile) {
        Remove-CimInstance -InputObject $cimProfile -ErrorAction Stop
    } elseif (Test-Path $orphanProfilePath) {
        Remove-Item -Path $orphanProfilePath -Recurse -Force -ErrorAction Stop
    }
    if (Test-Path $orphanProfilePath) {
        Write-Error "Orphaned profile removal attempted but $orphanProfilePath still exists -- aborting rather than creating a new account over it."
        exit 1
    }
    Write-Output "Orphaned profile removed cleanly."
}

Write-Output "Creating '$AccountName'. You will be prompted for its password NOW, twice, with no echo -- it is never written to disk, logged, or stored by this script."
Write-Output "(The '*' below is the documented net.exe syntax that makes it prompt interactively for the password -- omitting it would create a PASSWORDLESS account, which this script must never do.)"
net user $AccountName * /add
if ($LASTEXITCODE -ne 0) {
    Write-Error "net user /add failed (exit $LASTEXITCODE)."
    exit 1
}

$passwordRequired = (Get-LocalUser -Name $AccountName -ErrorAction SilentlyContinue).PasswordRequired
if ($passwordRequired -ne $true) {
    Write-Error "'$AccountName' was created WITHOUT a required password -- this must never happen. Removing the account and aborting."
    Remove-LocalUser -Name $AccountName -ErrorAction SilentlyContinue
    exit 1
}

$created = Get-LocalUser -Name $AccountName -ErrorAction SilentlyContinue
if (-not $created) {
    Write-Error "net user /add reported success but the account cannot be found afterward."
    exit 1
}
if ([string]::IsNullOrEmpty($created.SID.Value)) {
    Write-Error "Created account has no resolvable SID -- aborting, something is wrong."
    exit 1
}

# SID-based group membership check -- Get-LocalGroupMember's own Name
# property is locale-dependent display text (e.g. a non-English
# Windows install localizes "Administrators"); comparing SIDs is the
# only locale-independent way to confirm/enforce group membership.
function Test-SidInGroup {
    param([string]$GroupSid, [string]$MemberSid)
    $group = Get-LocalGroup | Where-Object { $_.SID.Value -eq $GroupSid }
    if (-not $group) { return $false }
    $members = Get-LocalGroupMember -Group $group.Name -ErrorAction SilentlyContinue
    return [bool]($members | Where-Object { $_.SID.Value -eq $MemberSid })
}

# Well-known, locale-independent SIDs: S-1-5-32-544 = Administrators,
# S-1-5-32-545 = Users.
$AdministratorsSid = "S-1-5-32-544"
$UsersSid = "S-1-5-32-545"

if (Test-SidInGroup -GroupSid $AdministratorsSid -MemberSid $created.SID.Value) {
    Write-Error "'$AccountName' was unexpectedly created as a member of Administrators (by SID S-1-5-32-544). Removing it from that group now."
    $adminGroup = Get-LocalGroup | Where-Object { $_.SID.Value -eq $AdministratorsSid }
    Remove-LocalGroupMember -Group $adminGroup.Name -Member $AccountName
}

if (-not (Test-SidInGroup -GroupSid $UsersSid -MemberSid $created.SID.Value)) {
    $usersGroup = Get-LocalGroup | Where-Object { $_.SID.Value -eq $UsersSid }
    Add-LocalGroupMember -Group $usersGroup.Name -Member $AccountName
}

$finalIsAdmin = Test-SidInGroup -GroupSid $AdministratorsSid -MemberSid $created.SID.Value
$finalIsUser = Test-SidInGroup -GroupSid $UsersSid -MemberSid $created.SID.Value

$manifest = [PSCustomObject]@{
    account_name         = $AccountName
    sid                  = $created.SID.Value
    provisioned_at_utc   = (Get-Date).ToUniversalTime().ToString("o")
    is_in_administrators = $finalIsAdmin
    is_in_users          = $finalIsUser
}
$manifest | ConvertTo-Json | Out-File $manifestPath -Encoding utf8

Write-Output ""
Write-Output "Provisioned '$AccountName'."
Write-Output "SID: $($created.SID.Value)"
Write-Output "In Administrators (by SID, expect False): $finalIsAdmin"
Write-Output "In Users (by SID, expect True): $finalIsUser"
Write-Output "Manifest written to $manifestPath (records the SID for later cleanup verification -- no credential)."
if ($finalIsAdmin) {
    Write-Error "'$AccountName' is STILL in Administrators after attempting removal -- do not proceed until this is fixed."
    exit 1
}
Write-Output ""
Write-Output "Done. Now run run-isolated-acceptance.ps1 from an ORDINARY (non-elevated) prompt."
