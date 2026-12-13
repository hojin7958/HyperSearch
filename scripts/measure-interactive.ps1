# Compare two release builds of the startup_profile integration test.
param(
    [Parameter(Mandatory)][string]$BaselineProfiler,
    [Parameter(Mandatory)][string]$CandidateProfiler,
    [Parameter(Mandatory)][string]$Snapshot,
    [string]$OutputDirectory = (Join-Path $PSScriptRoot ('../target/profile-' + (Get-Date -Format yyyyMMdd-HHmmss)))
)
$ErrorActionPreference = 'Stop'
$baseline = (Resolve-Path -LiteralPath $BaselineProfiler).Path
$candidate = (Resolve-Path -LiteralPath $CandidateProfiler).Path
$snapshotPath = (Resolve-Path -LiteralPath $Snapshot).Path
if (Test-Path -LiteralPath $OutputDirectory) { throw "Choose a new output directory for this snapshot." }
$output = (New-Item -ItemType Directory -Path $OutputDirectory -Force).FullName
$saved = @{}
foreach ($key in 'HYPERFINDER_PROFILE_CACHE','HYPERFINDER_PROFILE_ORACLE','HYPERFINDER_PROFILE_OUT') {
    $saved[$key] = [Environment]::GetEnvironmentVariable($key)
}
try {
    $env:HYPERFINDER_PROFILE_CACHE = $snapshotPath
    $env:HYPERFINDER_PROFILE_ORACLE = Join-Path $output 'oracle.json'
    $env:HYPERFINDER_PROFILE_OUT = Join-Path $output 'oracle-only.json'
    & $baseline interactive_input_to_paint --exact --ignored
    if ($LASTEXITCODE -or !(Test-Path -LiteralPath $env:HYPERFINDER_PROFILE_ORACLE)) {
        throw 'The baseline could not generate the expected result counts and first-row signatures.'
    }
    $sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
    $serviceId = 0
    $status = (& sc.exe queryex "HyperfinderIndexer-$sid") -join [Environment]::NewLine
    if ($status -match '(?m)^\s*PID\s*:\s*(\d+)') { $serviceId = [int]$Matches[1] }
    foreach ($label in 'after-a','before-a','before-b','after-b','after-c','before-c') {
        $exe = if ($label.StartsWith('before')) { $baseline } else { $candidate }
        $env:HYPERFINDER_PROFILE_OUT = Join-Path $output "$label.json"
        # The profiler must display the real Win32 window to time its paint.
        $process = Start-Process -FilePath $exe -ArgumentList @('interactive_input_to_paint','--exact','--ignored','--nocapture') -WindowStyle Normal -PassThru -RedirectStandardOutput (Join-Path $output "$label.stdout") -RedirectStandardError (Join-Path $output "$label.stderr")
        $samples = [Collections.Generic.List[object]]::new()
        try {
            while (!$process.HasExited) {
                $process.Refresh()
                $service = if ($serviceId) { Get-Process -Id $serviceId -ErrorAction SilentlyContinue }
                $samples.Add(@($process.PrivateMemorySize64, $service.PrivateMemorySize64, [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()))
                Start-Sleep -Milliseconds 25
            }
            $process.WaitForExit()
            if ($process.ExitCode -ne 0 -or !(Test-Path -LiteralPath $env:HYPERFINDER_PROFILE_OUT)) {
                throw "Failed $label. See $output/$label.stderr"
            }
            $samples | ConvertTo-Json -Compress | Set-Content -LiteralPath (Join-Path $output "$label.memory.json") -Encoding UTF8
        } finally {
            $process.Dispose()
        }
    }
    Write-Output $output
} finally {
    foreach ($key in $saved.Keys) { [Environment]::SetEnvironmentVariable($key,$saved[$key]) }
}
