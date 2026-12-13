# Aggregate one or more sets of paired native-window runs from measure-interactive.ps1.
param([Parameter(Mandatory)][string[]]$Directory)
$ErrorActionPreference = 'Stop'

function Get-Percentile([double[]]$Values, [double]$Fraction) {
    if (!$Values.Count) { return $null }
    $sorted = @($Values | Sort-Object)
    if ($Fraction -eq 0.5 -and $Values.Count % 2 -eq 0) {
        return [Math]::Round(($sorted[$Values.Count / 2 - 1] + $sorted[$Values.Count / 2]) / 2, 3)
    }
    [Math]::Round($sorted[[Math]::Ceiling($Values.Count * $Fraction) - 1], 3)
}

foreach ($build in 'before','after') {
    $times = [ordered]@{}
    $setNumber = 0
    $runs = foreach ($set in $Directory) {
        $setNumber++
        foreach ($pass in 'a','b','c') {
            $name = Join-Path $set "$build-$pass"
            $data = Get-Content -Raw -LiteralPath "$name.json" | ConvertFrom-Json
            foreach ($key in $data.samples.PSObject.Properties.Name) {
                $times[$key] = @($times[$key] + $data.samples.$key)
            }
            foreach ($key in 'first_r','first_s','startup') {
                $times[$key] = @($times[$key] + @($data.$key))
            }
            $window = $data.interactive_utc_ms
            $samples = Get-Content -Raw -LiteralPath "$name.memory.json" | ConvertFrom-Json
            $active = @($samples | Where-Object { $_[2] -ge $window[0] -and $_[2] -le $window[1] })
            if (!$active.Count) { throw "$name is missing samples during input" }
            $gui = @($active | ForEach-Object { $_[0] / 1MB })
            $service = @($active | Where-Object { $_[1] } | ForEach-Object { $_[1] / 1MB })
            $both = @($active | Where-Object { $_[1] } | ForEach-Object { ($_[0] + $_[1]) / 1MB })
            [pscustomobject]@{
                pass = "$setNumber-$pass"
                samples = $active.Count
                initial = [Math]::Round($data.initial_private_bytes / 1MB, 3)
                peak_gui = Get-Percentile $gui 1
                peak_service = Get-Percentile $service 1
                peak_combined = Get-Percentile $both 1
                cycle_1_gui = [Math]::Round($data.private_bytes_after_cycles[0] / 1MB, 3)
                cycle_12_gui = [Math]::Round($data.private_bytes_after_cycles[11] / 1MB, 3)
                cycle_24_gui = [Math]::Round($data.private_bytes_after_cycles[-1] / 1MB, 3)
                end_gui = Get-Percentile @($gui | Select-Object -Last 1) 1
                end_service = Get-Percentile @($service | Select-Object -Last 1) 1
                end_combined = Get-Percentile @($both | Select-Object -Last 1) 1
            }
        }
    }
    $times['burst_including_first'] = @($times.first_burst) + @($times.burst)
    $latency = foreach ($key in $times.Keys) {
        [pscustomobject]@{
            scenario = $key
            count = $times[$key].Count
            median = Get-Percentile $times[$key] 0.5
            p95 = Get-Percentile $times[$key] 0.95
        }
    }
    [pscustomobject]@{ build = $build; latency_ms = $latency; private_mib = $runs }
}
