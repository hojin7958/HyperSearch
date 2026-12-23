param(
    [Parameter(Mandatory)][string]$Version,
    [string]$OutputDirectory
)
$ErrorActionPreference = 'Stop'
if ($Version -notmatch '^\d+\.\d+\.\d+$') { throw 'Expected x.y.z' }
$root = Split-Path -Parent $PSScriptRoot
$source = Join-Path $root 'target\release\hyperfinder.exe'
if ((Get-Item -LiteralPath $source).VersionInfo.ProductVersion -ne $Version) {
    throw "Release executable does not match $Version"
}
$compiler = (Get-Command ISCC.exe -ErrorAction SilentlyContinue).Source
if (!$compiler) {
    $compiler = @(${env:ProgramFiles(x86)}, $env:ProgramFiles, "$env:LOCALAPPDATA\Programs") |
        ForEach-Object { Join-Path $_ 'Inno Setup 6\ISCC.exe' } |
        Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1
}
if (!$compiler) { throw 'Install Inno Setup 6 with Korean language support.' }
$output = if ($OutputDirectory) {
    $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputDirectory)
} else {
    Join-Path $root "_workspace\releases\v$Version"
}
New-Item -ItemType Directory -Force -Path $output | Out-Null
$exe = Join-Path $output 'Hyperfinder.exe'
$installer = Join-Path $output 'Hyperfinder-Setup.exe'
$zip = Join-Path $output "Hyperfinder-$Version-Windows-x64.zip"
Copy-Item -LiteralPath $source -Destination $exe -Force
& $compiler /Qp "/DAppVersion=$Version" "/DReleaseDir=$output" (Join-Path $PSScriptRoot 'Hyperfinder.iss')
if ($LASTEXITCODE -ne 0) { throw 'Installer build failed.' }
Compress-Archive -LiteralPath $exe -DestinationPath $zip -Force
@($installer, $exe, $zip) | ForEach-Object {
    '{0}  {1}' -f (Get-FileHash -LiteralPath $_ -Algorithm SHA256).Hash.ToLowerInvariant(), (Split-Path -Leaf $_)
} | Set-Content -LiteralPath (Join-Path $output 'SHA256SUMS.txt') -Encoding ascii
