# Summarize the private checkpoint fixture separately from the running service.
param([Parameter(Mandatory)][string[]]$Directory)
$ErrorActionPreference = 'Stop'

function Get-ResidentDistribution([double[]]$Values) {
    if (!$Values.Count) { throw 'No samples to summarize.' }
    $ordered = @($Values | Sort-Object)
    $mid = [int][Math]::Floor($ordered.Count / 2)
    $median = if ($ordered.Count % 2) { $ordered[$mid] } else { ($ordered[$mid-1] + $ordered[$mid]) / 2 }
    [pscustomobject]@{
        count = $ordered.Count
        median = [Math]::Round($median, 3)
        p95 = [Math]::Round($ordered[[Math]::Ceiling($ordered.Count * 0.95) - 1], 3)
        max = [Math]::Round($ordered[-1], 3)
    }
}

$entries = $null
$all = foreach ($dir in $Directory) {
    $rows = @(Get-Content -LiteralPath (Join-Path $dir 'results.json') -Raw | ConvertFrom-Json | ForEach-Object { $_ })
    foreach ($label in 'before-a','before-b','before-c','after-a','after-b','after-c') {
        $row = @($rows | Where-Object { $_.label -eq $label })
        if ($row.Count -ne 1 -or $row[0].samples.Count -ne 6) { throw "Incomplete run $dir / $label" }
        if (!$entries) { $entries = $row[0].entries }
        if ($entries -ne $row[0].entries) { throw 'Snapshots have different node counts.' }
        $row[0]
    }
}
foreach ($build in 'before','after') {
    $runs = @($all | Where-Object { $_.build -eq $build })
    $cycles = @($runs | ForEach-Object { $_.samples })
    [pscustomobject]@{
        build = $build
        entries = $entries
        startup_ms = Get-ResidentDistribution $runs.startup_ms
        initial_mib = Get-ResidentDistribution $runs.initial_mib
        checkpoint_ms = Get-ResidentDistribution $cycles.checkpoint_ms
        private_mib = Get-ResidentDistribution $cycles.private_mib
        process_peak_mib = Get-ResidentDistribution $runs.process_peak_mib
    }
}
