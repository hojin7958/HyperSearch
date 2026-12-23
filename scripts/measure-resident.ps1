# Run the same offline NTFS checkpoint workload in separate release test processes.
# Both executables must include src/ntfs_profile.rs::fixed_resident_checkpoints.
param(
    [Parameter(Mandatory)][string]$BaselineTest,
    [Parameter(Mandatory)][string]$CandidateTest,
    [Parameter(Mandatory)][string]$Snapshot,
    [string]$OutputDirectory = (Join-Path $PSScriptRoot ('../target/resident-' + (Get-Date -Format yyyyMMdd-HHmmss)))
)
$ErrorActionPreference = 'Stop'
$before = (Resolve-Path -LiteralPath $BaselineTest).Path
$after = (Resolve-Path -LiteralPath $CandidateTest).Path
$source = (Resolve-Path -LiteralPath $Snapshot).Path
if (Test-Path -LiteralPath $OutputDirectory) { throw 'Choose a new comparison directory.' }
$output = (New-Item -ItemType Directory -Path $OutputDirectory).FullName
$old = $env:HYPERFINDER_NTFS_SNAPSHOT
try {
    $env:HYPERFINDER_NTFS_SNAPSHOT = $source
    $hash = (Get-FileHash -LiteralPath $source -Algorithm SHA256).Hash
    $runs = foreach ($label in 'after-a','before-a','before-b','after-b','after-c','before-c') {
        $file = if ($label.StartsWith('before')) { $before } else { $after }
        $path = Join-Path $output $label
        $process = Start-Process -FilePath $file -ArgumentList @('fixed_resident_checkpoints','--ignored','--nocapture','--test-threads=1') -WindowStyle Hidden -PassThru -RedirectStandardOutput "$path.stdout" -RedirectStandardError "$path.stderr"
        $samples = [Collections.Generic.List[object]]::new()
        $timer = [Diagnostics.Stopwatch]::StartNew()
        try {
            while (!$process.HasExited) {
                $process.Refresh()
                $samples.Add(@($timer.ElapsedMilliseconds, $process.PrivateMemorySize64))
                Start-Sleep -Milliseconds 25
            }
            $process.WaitForExit()
            if ($process.ExitCode) { throw "Checkpoint test failed in $label. See $path.stderr" }
        } finally {
            $process.Dispose()
        }
        $samples | ConvertTo-Json -Compress | Set-Content -LiteralPath "$path.memory.json" -Encoding utf8
        $raw = Get-Content -LiteralPath "$path.stdout" -Encoding utf8 -Raw
        if ($raw -notmatch 'CHECKPOINT (\{[^\r\n]+\})') { throw "Missing checkpoint metrics in $label" }
        $measure = $Matches[1] | ConvertFrom-Json
        if ($measure.samples.Count -ne 6 -or $raw -notmatch '1 passed; 0 failed') { throw "Incomplete test in $label" }
        $peak = ($samples | ForEach-Object { $_[1] } | Measure-Object -Maximum).Maximum
        $run = [pscustomobject]@{
            build = $label.Split('-')[0]
            label = $label
            startup_ms = $measure.startup_ms
            initial_mib = $measure.initial_mib
            entries = $measure.entries
            process_peak_mib = [Math]::Round($peak / 1MB, 3)
            samples = $measure.samples
        }
        $run | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath "$path.json" -Encoding utf8
        Write-Host "$label completed in $([Math]::Round($timer.Elapsed.TotalSeconds,2)) s"
        $run
    }
    if ((Get-FileHash -LiteralPath $source -Algorithm SHA256).Hash -ne $hash) { throw 'Source snapshot changed.' }
    foreach ($run in $runs) {
        if ($run.entries -ne $runs[0].entries -or ($run.samples.count -ne 6)) { throw 'Workload size mismatch.' }
        for ($i = 0; $i -lt 6; $i++) {
            if ($run.samples[$i].round -ne $i -or $run.samples[$i].count -ne $runs[0].samples[$i].count) {
                throw "Checkpoint counts differ in $($run.label) round $i"
            }
        }
    }
    $runs | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath (Join-Path $output 'results.json') -Encoding utf8
    Write-Output $output
} finally {
    $env:HYPERFINDER_NTFS_SNAPSHOT = $old
}
