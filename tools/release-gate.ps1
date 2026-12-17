<#
.SYNOPSIS
  Checks that the current commit may be released as the given version (docs/GATE.md).

.DESCRIPTION
  Run from the repository root on the exact commit to tag and sign:

    powershell -ExecutionPolicy Bypass -File tools\release-gate.ps1 -Version 4.0.0 -LiveReport K:\path\live-gate-<sha>.json

  Exit code 0 means every check passed. Nothing is changed, tagged or uploaded.
  Works in Windows PowerShell 5.1 and PowerShell 7. Set GITHUB_TOKEN (or GH_TOKEN) for a higher
  GitHub API rate limit; the public API works without it.

.PARAMETER Version
  The version to release, without the leading "v" (for example 4.0.0 or 4.0.0-exp.3).

.PARAMETER LiveReport
  The JSON report tools/live-gate.ps1 wrote for this commit. Required for a stable version.

.PARAMETER NoLive
  Skip the live gate. Only allowed for a pre-release version (one with a "-" in it).

.PARAMETER Repo
  GitHub owner/name used for the CI lookup.
#>
param(
    [Parameter(Mandatory = $true)][string]$Version,
    [string]$LiveReport = "",
    [switch]$NoLive,
    [string]$Repo = "Vonsek/AmericasM"
)

$ErrorActionPreference = "Stop"
$results = New-Object System.Collections.Generic.List[object]

function Add-Result([string]$name, [string]$state, [string]$detail) {
    $results.Add([pscustomobject]@{ Check = $name; Result = $state; Detail = $detail }) | Out-Null
}

function Invoke-Git([string[]]$GitArgs) {
    $out = & git @GitArgs 2>$null
    if ($LASTEXITCODE -ne 0) { throw "git $($GitArgs -join ' ') failed" }
    return $out
}

function Get-GitHub([string]$path) {
    $headers = @{ "Accept" = "application/vnd.github+json"; "User-Agent" = "americasm-release-gate" }
    $token = $env:GITHUB_TOKEN
    if (-not $token) { $token = $env:GH_TOKEN }
    if ($token) { $headers["Authorization"] = "Bearer $token" }
    return Invoke-RestMethod -Uri "https://api.github.com/$path" -Headers $headers -Method Get
}

$Version = $Version.TrimStart("v")
$isPreRelease = $Version.Contains("-")
$numeric = ($Version -split "-")[0]

# 1. Clean tree and the commit being released.
$sha = (Invoke-Git @("rev-parse", "HEAD")).Trim()
$dirty = Invoke-Git @("status", "--porcelain", "--untracked-files=no")
if ($dirty) {
    Add-Result "clean tree" "FAIL" "tracked files changed: $((@($dirty) | Select-Object -First 3) -join '; ')"
} else {
    Add-Result "clean tree" "PASS" "HEAD $sha"
}

# 2. Every version source says the same version.
$cargo = Select-String -Path "Cargo.toml" -Pattern '^version = "([^"]+)"' | Select-Object -First 1
$cargoVersion = if ($cargo) { $cargo.Matches[0].Groups[1].Value } else { "" }
$manifest = Get-Content "apps/americasm-installer/assets/americasm-setup.manifest" -Raw
$rc = Get-Content "apps/americasm-installer/assets/americasm-setup.rc" -Raw
$win = "$numeric.0"
$problems = @()
if ($cargoVersion -ne $Version) { $problems += "Cargo.toml says $cargoVersion" }
if ($manifest -notmatch [regex]::Escape("version=""$win""")) { $problems += "installer manifest is not $win" }
if ($rc -notmatch [regex]::Escape("FILEVERSION $($win.Replace('.', ','))")) { $problems += "installer .rc FILEVERSION is not $win" }
if ($rc -notmatch [regex]::Escape("""ProductVersion"", ""$win")) { $problems += "installer .rc ProductVersion is not $win" }
if ($problems.Count -gt 0) {
    Add-Result "version sources" "FAIL" ($problems -join "; ")
} else {
    Add-Result "version sources" "PASS" "Cargo.toml and installer resources say $Version"
}

# 3. The merge tier (CI on a push to dev or main) is green for this exact commit.
try {
    $runs = (Get-GitHub "repos/$Repo/actions/workflows/ci.yml/runs?head_sha=$sha&per_page=50").workflow_runs
    $merge = @($runs | Where-Object { $_.event -eq "push" -and ($_.head_branch -eq "dev" -or $_.head_branch -eq "main") })
    $done = @($merge | Where-Object { $_.status -eq "completed" } | Sort-Object { [datetime]$_.updated_at } -Descending)
    if ($done.Count -eq 0) {
        $pending = @($merge | Where-Object { $_.status -ne "completed" }).Count
        Add-Result "CI merge tier" "FAIL" "no finished CI run on dev or main for this commit ($pending still running)"
    } elseif ($done[0].conclusion -ne "success") {
        Add-Result "CI merge tier" "FAIL" "newest run on $($done[0].head_branch) is $($done[0].conclusion): $($done[0].html_url)"
    } else {
        $red = @($done | Where-Object { $_.conclusion -ne "success" })
        $note = if ($red.Count -gt 0) { " ($($red.Count) older red run(s) on this commit: check for a flaky test)" } else { "" }
        Add-Result "CI merge tier" "PASS" "$($done[0].head_branch) $($done[0].html_url)$note"
    }
} catch {
    Add-Result "CI merge tier" "FAIL" "could not read CI runs: $($_.Exception.Message)"
}

# 4. Patch notes exist.
$notes = "docs/PATCH_NOTES_$Version.md"
if ($isPreRelease) {
    Add-Result "patch notes" "SKIP" "pre-release"
} elseif (Test-Path $notes) {
    Add-Result "patch notes" "PASS" $notes
} else {
    Add-Result "patch notes" "FAIL" "$notes is missing"
}

# 5. The tag is free or already points at this commit.
try {
    $tagLines = @(& git ls-remote --tags origin "refs/tags/v$Version" "refs/tags/v$Version^{}" 2>$null)
    if ($LASTEXITCODE -ne 0) { throw "git ls-remote failed" }
    if ($tagLines.Count -eq 0 -or -not $tagLines[0]) {
        Add-Result "tag" "PASS" "v$Version is free"
    } else {
        $peeled = $tagLines | Where-Object { $_ -match '\^\{\}$' } | Select-Object -First 1
        $line = if ($peeled) { $peeled } else { $tagLines[0] }
        $tagSha = ($line -split "\s+")[0]
        if ($tagSha -eq $sha) {
            Add-Result "tag" "PASS" "v$Version already points at this commit"
        } else {
            Add-Result "tag" "FAIL" "v$Version points at $tagSha"
        }
    }
} catch {
    Add-Result "tag" "FAIL" "could not read tags from origin: $($_.Exception.Message)"
}

# 6. Live gate on the test PC passed for this commit.
if ($NoLive) {
    if ($isPreRelease) {
        Add-Result "live gate" "SKIP" "skipped with -NoLive (pre-release only)"
    } else {
        Add-Result "live gate" "FAIL" "-NoLive is only allowed for a pre-release; a stable release needs a live gate report"
    }
} elseif (-not $LiveReport) {
    Add-Result "live gate" "FAIL" "no -LiveReport given"
} elseif (-not (Test-Path $LiveReport)) {
    Add-Result "live gate" "FAIL" "$LiveReport not found"
} else {
    try {
        $report = Get-Content $LiveReport -Raw | ConvertFrom-Json
        $issues = @()
        if ($report.sha -ne $sha) { $issues += "report is for $($report.sha)" }
        if ($report.result -ne "PASS") { $issues += "result is $($report.result)" }
        if ($report.version -and $report.version -ne $Version) { $issues += "report is for version $($report.version)" }
        $failed = @($report.checks | Where-Object { $_.result -ne "PASS" })
        if ($failed.Count -gt 0) { $issues += "failed checks: $(($failed | ForEach-Object { $_.name }) -join ', ')" }
        if ($issues.Count -gt 0) {
            Add-Result "live gate" "FAIL" ($issues -join "; ")
        } else {
            Add-Result "live gate" "PASS" "$(@($report.checks).Count) checks, started $($report.started_utc)"
        }
    } catch {
        Add-Result "live gate" "FAIL" "could not read ${LiveReport}: $($_.Exception.Message)"
    }
}

$results | Format-Table -AutoSize -Wrap | Out-String -Width 200 | Write-Host
if (@($results | Where-Object { $_.Result -eq "FAIL" }).Count -gt 0) {
    Write-Host "RELEASE GATE: FAIL for v$Version at $sha"
    exit 1
}
Write-Host "RELEASE GATE: PASS for v$Version at $sha"
exit 0
