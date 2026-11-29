<#
.SYNOPSIS
  Adds Desktop / Start Menu shortcuts for the zero-setup SCP:RP desktop app.

.DESCRIPTION
  Run from a PowerShell prompt after cloning/downloading this repository:

      powershell -ExecutionPolicy Bypass -File .\packaging\install-windows.ps1

  Python 3.10+ with Tkinter is the only prerequisite. The launcher downloads
  the prebuilt bot binary from GitHub Releases, so Rust/cargo is NOT required.
  This script never asks for or stores any token or secret.

.EXAMPLE
  .\packaging\install-windows.ps1 -NoStartMenu
  .\packaging\install-windows.ps1 -DesktopPath 'C:\Users\<user>\OneDrive\Desktop'
#>
param(
    [string]$DesktopPath,
    [switch]$NoStartMenu
)

$ErrorActionPreference = 'Stop'

function Fail {
    param([string]$Message)
    Write-Host $Message -ForegroundColor Red
    exit 1
}

if ($env:OS -ne 'Windows_NT') {
    Fail 'This installer is for Windows. Run it from a PowerShell prompt on Windows.'
}

$repoRoot = Split-Path -Parent $PSScriptRoot
$launcher = Join-Path $repoRoot 'run-local-app.bat'
if (-not (Test-Path -LiteralPath $launcher -PathType Leaf)) {
    Fail "Could not find run-local-app.bat next to packaging\ (looked in '$repoRoot'). Run this from a cloned/downloaded copy of the repo."
}

# --- Prerequisite: Python 3.10+ with Tkinter -------------------------------
# Try the same interpreters the launcher accepts: python, py -3, python3.
$installUrl = 'https://www.python.org/downloads/windows/'
$candidates = @(
    @{ Exe = 'python';  Args = @() },
    @{ Exe = 'py';      Args = @('-3') },
    @{ Exe = 'python3'; Args = @() }
)

$pythonExe = $null
$pythonVersion = $null
$oldVersion = $null
$tkinterMissing = $false

foreach ($candidate in $candidates) {
    if (-not (Get-Command -Name $candidate.Exe -ErrorAction SilentlyContinue)) {
        continue
    }
    $exeArgs = @($candidate.Args)
    $raw = & $candidate.Exe @exeArgs -c 'import sys; print("%d.%d" % sys.version_info[:2])' 2>$null
    if ($LASTEXITCODE -ne 0) { continue }

    $firstLine = ''
    foreach ($line in @($raw)) {
        if ($line) { $firstLine = [string]$line; break }
    }
    $match = [regex]::Match($firstLine, '^(\d+\.\d+)')
    if (-not $match.Success) { continue }

    $foundVersion = [version]$match.Groups[1].Value
    if ($foundVersion -lt [version]'3.10') {
        $oldVersion = $foundVersion.ToString()
        continue
    }

    & $candidate.Exe @exeArgs -c 'import tkinter' 2>$null
    if ($LASTEXITCODE -ne 0) {
        $tkinterMissing = $true
        continue
    }

    $pythonExe = $candidate.Exe
    $pythonVersion = $foundVersion
    break
}

if (-not $pythonExe) {
    if ($oldVersion) {
        Fail "Found Python $oldVersion, but this app needs 3.10 or newer. Install a current release from $installUrl (keep 'Add python.exe to PATH' and 'Tcl/Tk and IDLE' selected), then re-run."
    }
    if ($tkinterMissing) {
        Fail "Python was found but its Tkinter module is missing. Reinstall from $installUrl with 'Tcl/Tk and IDLE' selected, then re-run."
    }
    Fail "Python 3.10+ with Tkinter was not found. Install it from $installUrl (keep 'Add python.exe to PATH' and 'Tcl/Tk and IDLE' selected), then re-run. Rust/cargo is not needed."
}

# --- Desktop folder (works with redirected / OneDrive desktops) ------------
function Resolve-DesktopDirectory {
    param([string]$Override)

    if ($Override) {
        if (-not (Test-Path -LiteralPath $Override -PathType Container)) {
            New-Item -ItemType Directory -Path $Override -Force | Out-Null
        }
        return (Resolve-Path -LiteralPath $Override).ProviderPath
    }

    $candidates = @()
    try {
        $known = [Environment]::GetFolderPath([Environment+SpecialFolder]::Desktop)
        if ($known) { $candidates += $known }
    } catch { }
    $shellKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders'
    if (Test-Path -LiteralPath $shellKey) {
        $value = (Get-ItemProperty -LiteralPath $shellKey -Name Desktop -ErrorAction SilentlyContinue).Desktop
        if ($value) { $candidates += [Environment]::ExpandEnvironmentVariables($value) }
    }
    if ($env:USERPROFILE) { $candidates += (Join-Path $env:USERPROFILE 'Desktop') }
    if ($env:OneDrive) { $candidates += (Join-Path $env:OneDrive 'Desktop') }

    foreach ($path in $candidates) {
        if ([string]::IsNullOrWhiteSpace($path)) { continue }
        if (Test-Path -LiteralPath $path -PathType Container) {
            return (Resolve-Path -LiteralPath $path).ProviderPath
        }
    }
    Fail 'Could not locate your Desktop folder. Re-run with -DesktopPath "C:\Users\<you>\Desktop".'
}

# WScript.Shell.Save() overwrites an existing .lnk, so re-runs are idempotent.
function New-LauncherShortcut {
    param(
        [string]$Path,
        [string]$Target,
        [string]$WorkingDirectory,
        [string]$Description
    )

    $parent = Split-Path -Parent $Path
    if (-not (Test-Path -LiteralPath $parent -PathType Container)) {
        New-Item -ItemType Directory -Path $parent -Force | Out-Null
    }

    $wsh = New-Object -ComObject WScript.Shell
    $shortcut = $null
    try {
        $shortcut = $wsh.CreateShortcut($Path)
        $shortcut.TargetPath = $Target
        $shortcut.WorkingDirectory = $WorkingDirectory
        $shortcut.Arguments = ''
        $shortcut.Description = $Description
        $shortcut.WindowStyle = 1
        $shortcut.Save()
    } finally {
        if ($shortcut) { [void][System.Runtime.InteropServices.Marshal]::ReleaseComObject($shortcut) }
        [void][System.Runtime.InteropServices.Marshal]::ReleaseComObject($wsh)
    }
}

$label = 'SCP:RP Map Importer'
# Windows filenames cannot contain ':'; use a safe, stable .lnk file name and
# keep the full label as the shortcut's hover description.
$shortcutName = 'SCP-RP Map Importer'

$desktop = Resolve-DesktopDirectory -Override $DesktopPath
$desktopShortcut = Join-Path $desktop "$shortcutName.lnk"
New-LauncherShortcut -Path $desktopShortcut -Target $launcher -WorkingDirectory $repoRoot -Description $label
Write-Host "Desktop shortcut: $desktopShortcut"

if (-not $NoStartMenu) {
    $startMenu = [Environment]::GetFolderPath([Environment+SpecialFolder]::StartMenu)
    if (-not $startMenu -and $env:APPDATA) {
        $startMenu = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu'
    }
    if ($startMenu) {
        $programs = Join-Path $startMenu 'Programs'
        $menuShortcut = Join-Path $programs "$shortcutName.lnk"
        New-LauncherShortcut -Path $menuShortcut -Target $launcher -WorkingDirectory $repoRoot -Description $label
        Write-Host "Start Menu shortcut: $menuShortcut"
    } else {
        Write-Host 'Start Menu folder not found; skipped the optional Start Menu shortcut.' -ForegroundColor Yellow
    }
}

Write-Host ''
Write-Host "Python $($pythonVersion.ToString()) with Tkinter found. No Rust/cargo required." -ForegroundColor Green
Write-Host "Note: Windows filenames cannot contain ':'; the .lnk file is named '$shortcutName.lnk' (description: '$label')."
Write-Host ''
Write-Host 'Done. Double-click the desktop shortcut to start the app.'
Write-Host 'On first launch the app installs its Python helper, the prebuilt bot and cloudflared automatically.'
exit 0
