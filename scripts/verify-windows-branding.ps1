param([Parameter(Mandatory = $true)][string]$Version)
$ErrorActionPreference = 'Stop'
$release = 'src-tauri/target/release'
$built = Join-Path $release 'TheArgonaut.exe'
$portable = Join-Path $release "bundle/portable/Argonaut_${Version}_x64-portable.exe"
$zip = Join-Path $release "bundle/portable/Argonaut_${Version}_x64-portable.zip"
$config = Get-Content src-tauri/tauri.conf.json -Raw | ConvertFrom-Json
$windows = Get-Content src-tauri/tauri.windows.conf.json -Raw | ConvertFrom-Json
# Current product identity, plus the legacy link scheme existing shortcuts still use.
if ($config.productName -cne 'Argonaut' -or $config.identifier -cne 'com.cuddlebear92.argonaut' -or
    $windows.mainBinaryName -cne 'TheArgonaut' -or 'stashddl' -cnotin $config.plugins.'deep-link'.desktop.schemes -or
    'argonaut' -cnotin $config.plugins.'deep-link'.desktop.schemes) {
    throw 'The installer identity or registered link schemes changed unexpectedly.'
}
function Assert-Brand([string]$Path) {
    $info = (Get-Item -LiteralPath $Path).VersionInfo
    if ($info.ProductName -cne 'The Argonaut' -or $info.FileDescription -cne 'The Argonaut' -or
        $info.FileVersion -cne $Version -or $info.ProductVersion -cne $Version) {
        throw "Wrong PE VERSIONINFO in ${Path}: ProductName=$($info.ProductName), FileDescription=$($info.FileDescription), FileVersion=$($info.FileVersion), ProductVersion=$($info.ProductVersion)"
    }
}
Assert-Brand $built
Assert-Brand $portable
$fixture = Join-Path $env:RUNNER_TEMP ("argonaut-branding-" + [Guid]::NewGuid().ToString('N'))
try {
    Expand-Archive -LiteralPath $zip -DestinationPath $fixture
    $extracted = Join-Path $fixture 'TheArgonaut.exe'
    Assert-Brand $extracted
    if (-not (Test-Path -LiteralPath (Join-Path $fixture 'portable') -PathType Leaf)) { throw 'Portable marker missing' }
    $hash = (Get-FileHash -LiteralPath $built -Algorithm SHA256).Hash
    foreach ($file in @($portable, $extracted)) {
        if ((Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash -cne $hash) {
            throw "Packaged executable differs from the branded build: $file"
        }
    }
    Write-Host "Verified original and both packaged Windows executables: The Argonaut $Version"
} finally {
    if (Test-Path -LiteralPath $fixture) { Remove-Item -LiteralPath $fixture -Recurse -Force }
}
