param([Parameter(Mandatory)][string]$Tag)
$ErrorActionPreference = 'Stop'
if ($Tag -notmatch '^v\d+\.\d+\.\d+$') { throw 'Expected vx.y.z' }
$dir = Join-Path (Split-Path -Parent $PSScriptRoot) "_workspace\releases\$Tag"
$files = @('Hyperfinder-Setup.exe', 'Hyperfinder.exe', "Hyperfinder-$($Tag.Substring(1))-Windows-x64.zip", 'SHA256SUMS.txt')
$data = gh release view $Tag --repo hojin7958/HyperSearch --json assets,tagName
if ($LASTEXITCODE -ne 0) { throw 'Unable to read the GitHub release.' }
$release = $data | ConvertFrom-Json
if ($release.tagName -cne $Tag -or $release.assets.Count -ne $files.Count) {
    throw 'Unexpected tag or number of release assets.'
}
foreach ($name in $files) {
    $local = Get-Item -LiteralPath (Join-Path $dir $name)
    $hash = (Get-FileHash -LiteralPath $local.FullName -Algorithm SHA256).Hash
    $asset = @($release.assets | Where-Object { $_.name -ceq $name })
    if ($asset.Count -ne 1 -or $asset[0].state -ne 'uploaded' -or
        $asset[0].size -ne $local.Length -or $asset[0].digest -ne "sha256:$hash") {
        throw "GitHub asset missing or mismatched: $name"
    }
    Write-Output "Verified $name"
}
