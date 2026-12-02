# M8.6b.2 - final, elevated removal of the McpSandboxTest account and
# its profile. Run cleanup-mcpsandboxtest.ps1 first (non-elevated) to
# deregister AppContainer profiles and remove the registry/scratch
# resources under its profile; this script removes the account+profile
# itself, which requires admin rights.

$ErrorActionPreference = "Stop"
$AccountName = "McpSandboxTest"
$manifestPath = Join-Path $PSScriptRoot "mcpsandboxtest-provision-manifest.json"

$isElevated = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $isElevated) {
    Write-Error "This script must be run elevated (Run as Administrator). Aborting -- no changes made."
    exit 1
}

$user = Get-LocalUser -Name $AccountName -ErrorAction SilentlyContinue
if (-not $user) {
    Write-Output "'$AccountName' does not exist. Nothing to deprovision."
    exit 0
}

if (Test-Path $manifestPath) {
    $manifest = Get-Content $manifestPath -Raw | ConvertFrom-Json
    if ($user.SID.Value -ne $manifest.sid) {
        Write-Error "'$AccountName' currently has SID $($user.SID.Value), but the provisioning manifest recorded $($manifest.sid). Refusing to remove an account that does not match what this toolkit originally provisioned -- investigate manually."
        exit 1
    }
}
$sid = $user.SID.Value

# Resolve the real profile path by SID via the supported ProfileList
# registry location -- never assumed to be C:\Users\<name>.
$profilePath = $null
$profileRegPath = "HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList\$sid"
if (Test-Path $profileRegPath) {
    $profilePath = (Get-ItemProperty -Path $profileRegPath -Name ProfileImagePath -ErrorAction SilentlyContinue).ProfileImagePath
}

# Remove-LocalUser removes the ACCOUNT. The PROFILE (registry hive +
# directory) is a separate OS object, correctly removed via WMI's
# Win32_UserProfile (the supported profile-management API -- a bare
# Remove-Item on the directory alone would leave the registry
# ProfileList entry and the loaded-hive state inconsistent).
Remove-LocalUser -Name $AccountName

if ($profilePath) {
    $cimProfile = Get-CimInstance -ClassName Win32_UserProfile -Filter "SID='$sid'" -ErrorAction SilentlyContinue
    if ($cimProfile) {
        Remove-CimInstance -InputObject $cimProfile -ErrorAction SilentlyContinue
    } elseif (Test-Path $profilePath) {
        # Account already gone but WMI has no record of the profile
        # (can happen if the profile was never fully loaded) -- fall
        # back to direct removal of the resolved path only, never a
        # guessed one.
        Remove-Item -Path $profilePath -Recurse -Force -ErrorAction SilentlyContinue
    }
}

Remove-Item -Path $manifestPath -Force -ErrorAction SilentlyContinue

$stillExists = (Get-LocalUser -Name $AccountName -ErrorAction SilentlyContinue) -ne $null
$profileStillExists = $profilePath -and (Test-Path $profilePath -ErrorAction SilentlyContinue)
Write-Output "Account removed: $(-not $stillExists)"
Write-Output "Profile removed: $(-not $profileStillExists) $(if ($profilePath) { "(was $profilePath)" } else { '(no profile had ever been loaded)' })"
if ((-not $stillExists) -and (-not $profileStillExists)) {
    Write-Output "CLEAN: '$AccountName' (SID $sid) fully removed."
} else {
    Write-Output "NOT FULLY CLEAN: see above."
}
