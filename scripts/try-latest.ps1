<#
.SYNOPSIS
  Build gannet from GitHub and open the window, to try the newest work.

.DESCRIPTION
  Builds the agent, the CLI and the window from a branch, a pull request
  or main into %USERPROFILE%\gannet-test\latest, then starts a test agent
  there (its own pipe and state, so your usual agent is left alone) and
  opens the window on it. Running it again stops the previous test agent
  and window first; the test agent's jobs are kept between runs.

  The source is checked out in %USERPROFILE%\gannet-test\src (a git
  worktree of this repository), so your own checkout is not touched.

.EXAMPLE
  .\scripts\try-latest.ps1            # main
.EXAMPLE
  .\scripts\try-latest.ps1 -Pr 55     # a pull request
.EXAMPLE
  .\scripts\try-latest.ps1 -Branch design/02-detail
.EXAMPLE
  .\scripts\try-latest.ps1 -Pr 55 -MyAgent   # the window on your usual agent
#>
param(
    [int]$Pr = 0,
    [string]$Branch = "main",
    # Open the window on the agent you normally run instead of a test agent.
    [switch]$MyAgent
)
# Native tools (gh, git, cargo) write notes to stderr; exit codes are checked instead.
$ErrorActionPreference = "Continue"

$repo = Split-Path $PSScriptRoot -Parent
$base = Join-Path $env:USERPROFILE "gannet-test"
$src = Join-Path $base "src"
$out = Join-Path $base "latest"
$pipe = "\\.\pipe\gannet-latest"

if ($Pr -gt 0) {
    $Branch = gh pr view $Pr --json headRefName -q .headRefName 2>$null
    if (-not $Branch) { throw "cannot find pull request $Pr" }
}
Write-Host "Fetching $Branch..."
git -C $repo fetch origin $Branch --quiet
if ($LASTEXITCODE -ne 0) { throw "cannot fetch $Branch" }
if (-not (Test-Path $src)) {
    git -C $repo worktree add --detach $src "origin/$Branch" --quiet
} else {
    git -C $src checkout --detach "origin/$Branch" --quiet
}
$commit = git -C $src log -1 --format="%h %s"
Write-Host "Building $commit"

# Shares the repository's build folder, so later builds are quick.
$env:CARGO_TARGET_DIR = Join-Path $repo "target"
cargo build --release --manifest-path (Join-Path $src "Cargo.toml") -p gannet-agent -p gannet-cli -p gannet-gui
if ($LASTEXITCODE -ne 0) { throw "the build failed" }

# Stop what an earlier run started (only programs running from $out).
Get-CimInstance Win32_Process |
    Where-Object { $_.ExecutablePath -and $_.ExecutablePath.StartsWith($out, [StringComparison]::OrdinalIgnoreCase) } |
    ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
Start-Sleep -Milliseconds 500

New-Item -ItemType Directory -Force $out, (Join-Path $out "state") | Out-Null
foreach ($exe in "gannet-agent.exe", "gannet.exe", "gannet-gui.exe") {
    Copy-Item (Join-Path $env:CARGO_TARGET_DIR "release\$exe") $out -Force
}

if ($MyAgent) {
    Start-Process (Join-Path $out "gannet-gui.exe")
    Write-Host "Opened the window ($commit) on your usual agent. If another gannet came to the front, close it and run this again."
} else {
    Start-Process -WindowStyle Hidden (Join-Path $out "gannet-agent.exe") `
        -ArgumentList "--api", $pipe, "--state-dir", (Join-Path $out "state")
    Start-Sleep -Seconds 1
    Start-Process (Join-Path $out "gannet-gui.exe") -ArgumentList "--api", $pipe
    Write-Host "Opened the window ($commit) on a test agent; its CLI:"
    Write-Host "  $out\gannet.exe --api $pipe jobs"
}
