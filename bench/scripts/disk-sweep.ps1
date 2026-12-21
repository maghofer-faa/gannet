# Disk engine sweep: compares synchronous threads vs compio (IOCP) for
# DPX-like frames and for large files. Results are appended to a CSV.
#
#   pwsh bench/scripts/disk-sweep.ps1 -Dir D:\gannet-bench -Csv results\disk.csv
#
# Use a directory on the volume you want to measure. Windows Defender
# real-time scanning slows small-file writes a lot; note whether it was on.
param(
    [Parameter(Mandatory = $true)][string]$Dir,
    [string]$Csv = "disk-results.csv",
    [int]$DpxFiles = 300,
    [int]$LargeFiles = 4
)
$ErrorActionPreference = "Stop"
cargo build --release -p gannet-bench
if ($LASTEXITCODE -ne 0) { exit 1 }
$bench = Join-Path (Get-Location) "target\release\gannet-bench.exe"

$dpx = @("--files", $DpxFiles, "--size", 12582912, "--block", 4194304)
$large = @("--files", $LargeFiles, "--size", 2147483648, "--block", 8388608)

$runs = @(
    # threads engine: N threads, queue depth 1 each
    @("--engine", "threads", "--threads", 1),
    @("--engine", "threads", "--threads", 4),
    @("--engine", "threads", "--threads", 8),
    @("--engine", "threads", "--threads", 16),
    # compio engine: T threads x F files in flight x Q blocks per file
    @("--engine", "compio", "--threads", 1, "--files-in-flight", 1, "--qd", 4),
    @("--engine", "compio", "--threads", 1, "--files-in-flight", 8, "--qd", 2),
    @("--engine", "compio", "--threads", 1, "--files-in-flight", 16, "--qd", 2),
    @("--engine", "compio", "--threads", 4, "--files-in-flight", 4, "--qd", 2)
)

foreach ($set in @(@{ name = "dpx"; args = $dpx }, @{ name = "large"; args = $large })) {
    foreach ($r in $runs) {
        Write-Host "== $($set.name): $($r -join ' ')"
        & $bench disk --dir $Dir --csv $Csv @($set.args) @r
        if ($LASTEXITCODE -ne 0) { exit 1 }
    }
}
Write-Host "Results appended to $Csv"
