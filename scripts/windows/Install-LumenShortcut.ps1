<#
.SYNOPSIS
    Creates a Desktop (and optionally Start Menu) shortcut to lumen.exe.

.DESCRIPTION
    Windows Explorer already does the rest on its own: dropping a video or audio file onto a
    shortcut's icon, or using "Open with" and picking it, launches the target exe with that file's
    path as its one argument -- no lumen-specific OS integration code is needed for either, only a
    shortcut that points at lumen.exe with no arguments of its own. That bare invocation is also
    exactly what double-clicking the shortcut itself now does: `lumen.exe` with nothing further opens
    an idle player window, ready for a file to be opened from inside it or dropped onto it.

    Uses only the WScript.Shell COM object that ships with every Windows install -- the standard way
    to create a .lnk file from PowerShell with no extra module or dependency, the same reasoning
    Install-LumenServeTask.ps1 gives for using only the built-in ScheduledTasks module.

.PARAMETER LumenExe
    Path to lumen.exe. Defaults to a `lumen.exe` next to this script, which is where it ends up if
    you keep this script inside the release bundle `package-windows.sh` produces.

.PARAMETER IconPath
    Path to a .ico file for the shortcut. Defaults to `lumen.ico` next to this script.

.PARAMETER StartMenu
    Also create a Start Menu shortcut, not just one on the Desktop.

.PARAMETER Uninstall
    Remove previously created shortcuts instead of creating them.

.EXAMPLE
    .\Install-LumenShortcut.ps1

    Creates a Desktop shortcut to lumen.exe.

.EXAMPLE
    .\Install-LumenShortcut.ps1 -StartMenu

    Creates both a Desktop and a Start Menu shortcut.

.EXAMPLE
    .\Install-LumenShortcut.ps1 -Uninstall

    Removes both shortcuts, if present. lumen.exe and your media are untouched.
#>

[CmdletBinding()]
param(
    [string]$LumenExe = (Join-Path $PSScriptRoot 'lumen.exe'),
    [string]$IconPath = (Join-Path $PSScriptRoot 'lumen.ico'),
    [switch]$StartMenu,
    [switch]$Uninstall
)

$ErrorActionPreference = 'Stop'

$desktopLnk = Join-Path ([Environment]::GetFolderPath('Desktop')) 'Lumen.lnk'
$startMenuLnk = Join-Path ([Environment]::GetFolderPath('Programs')) 'Lumen.lnk'

if ($Uninstall) {
    $removed = @()
    foreach ($lnk in @($desktopLnk, $startMenuLnk)) {
        if (Test-Path $lnk) {
            Remove-Item $lnk -Force
            $removed += $lnk
        }
    }
    if ($removed.Count -eq 0) {
        Write-Host "No Lumen shortcut found; nothing to remove."
    } else {
        $removed | ForEach-Object { Write-Host "Removed $_" }
    }
    return
}

$resolvedExe = Resolve-Path -Path $LumenExe -ErrorAction SilentlyContinue
if (-not $resolvedExe) {
    throw "lumen.exe not found at '$LumenExe'. Pass -LumenExe <path>, or run this script from " +
        "inside the folder lumen.exe was unzipped into."
}
$exePath = $resolvedExe.Path
$workingDir = Split-Path -Parent $exePath

$resolvedIcon = Resolve-Path -Path $IconPath -ErrorAction SilentlyContinue
$iconLocation = if ($resolvedIcon) { $resolvedIcon.Path } else { $exePath }
if (-not $resolvedIcon) {
    Write-Warning "lumen.ico not found at '$IconPath'; the shortcut will use lumen.exe's own icon."
}

function New-LumenShortcut([string]$Path) {
    $shell = New-Object -ComObject WScript.Shell
    $shortcut = $shell.CreateShortcut($Path)
    $shortcut.TargetPath = $exePath
    # No arguments on purpose: a bare double-click opens the idle player (`main.rs`'s `play` with no
    # positional paths), and dropping a file onto this same shortcut's icon is a *separate* Explorer
    # action that appends that file's path itself -- this Arguments field never needs to do that job.
    $shortcut.Arguments = ''
    $shortcut.WorkingDirectory = $workingDir
    $shortcut.IconLocation = $iconLocation
    $shortcut.Description = 'Lumen - media library player and test harness'
    $shortcut.Save()
}

New-LumenShortcut -Path $desktopLnk
Write-Host "Created $desktopLnk"

if ($StartMenu) {
    New-LumenShortcut -Path $startMenuLnk
    Write-Host "Created $startMenuLnk"
}

Write-Host ""
Write-Host "Double-click to open Lumen with nothing playing, or drop a video/audio file onto the"
Write-Host "shortcut's icon to play it immediately."
Write-Host "Remove with: .\Install-LumenShortcut.ps1 -Uninstall"
