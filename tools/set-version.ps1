<#
.SYNOPSIS
  Sets the release version everywhere it is written, so the version sources can't disagree.

.DESCRIPTION
  Run from the repository root:

    powershell -ExecutionPolicy Bypass -File tools\set-version.ps1 -Version 4.0.0

  Updates [workspace.package] version in Cargo.toml, the workspace crates in Cargo.lock, and the
  installer's manifest and version resource (4.0.0 -> 4.0.0.0). The installer test
  setup_metadata_and_release_tag_match_the_workspace and tools/release-gate.ps1 check the same
  files. Works in Windows PowerShell 5.1 and PowerShell 7.
#>
param([Parameter(Mandatory = $true)][string]$Version)

$ErrorActionPreference = "Stop"
$Version = $Version.TrimStart("v")
if ($Version -notmatch '^\d+\.\d+\.\d+(-[0-9A-Za-z.]+)?$') { throw "not a version: $Version" }
$numeric = ($Version -split "-")[0]
$win = "$numeric.0"
$winComma = $win.Replace(".", ",")

function Write-Utf8NoBom([string]$path, [string]$text) {
    [System.IO.File]::WriteAllText((Resolve-Path $path), $text, (New-Object System.Text.UTF8Encoding($false)))
}

$cargo = [System.IO.File]::ReadAllText((Resolve-Path "Cargo.toml"))
$m = [regex]::Match($cargo, '(?ms)^\[workspace\.package\]\s*\r?\nversion = "([^"]+)"')
if (-not $m.Success) { throw "no [workspace.package] version in Cargo.toml" }
$old = $m.Groups[1].Value
$cargo = $cargo.Substring(0, $m.Groups[1].Index) + $Version + $cargo.Substring($m.Groups[1].Index + $m.Groups[1].Length)
Write-Utf8NoBom "Cargo.toml" $cargo

# Workspace crates in Cargo.lock: every package entry that carries the old workspace version and
# has no "source" line (crates from crates.io always have one).
$lock = [System.IO.File]::ReadAllText((Resolve-Path "Cargo.lock"))
$pattern = '(?m)(\[\[package\]\]\r?\nname = "[^"]+"\r?\nversion = ")' + [regex]::Escape($old) + '("\r?\n(?!source = ))'
$lock = [regex]::Replace($lock, $pattern, ('${1}' + $Version + '${2}'))
Write-Utf8NoBom "Cargo.lock" $lock

$manifestPath = "apps/americasm-installer/assets/americasm-setup.manifest"
$manifest = [System.IO.File]::ReadAllText((Resolve-Path $manifestPath))
# Only the first version= (AmericasM's own assemblyIdentity); later ones belong to Windows
# components such as Common Controls 6.0.0.0.
$firstVersion = New-Object System.Text.RegularExpressions.Regex('(?m)^(\s*version=")\d+\.\d+\.\d+\.\d+(")')
$manifest = $firstVersion.Replace($manifest, ('${1}' + $win + '${2}'), 1)
Write-Utf8NoBom $manifestPath $manifest

$rcPath = "apps/americasm-installer/assets/americasm-setup.rc"
$rc = [System.IO.File]::ReadAllText((Resolve-Path $rcPath))
$rc = [regex]::Replace($rc, '(?m)^(FILEVERSION |PRODUCTVERSION )\d+,\d+,\d+,\d+', ('${1}' + $winComma))
$rc = [regex]::Replace($rc, '(VALUE "(?:FileVersion|ProductVersion)", ")\d+\.\d+\.\d+\.\d+', ('${1}' + $win))
Write-Utf8NoBom $rcPath $rc

Write-Host "Version $old -> $Version (installer $win). Check with: git diff --stat"
