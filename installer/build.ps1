# Builds dist\PrintBridge-<version>.msi.
#
# Needs the Rust toolchain, the SumatraPDF folder in the project, and the WiX
# 3.14 binaries in tools\wix314 (wix314-binaries.zip from
# https://github.com/wixtoolset/wix3/releases).

$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
$wix = Join-Path $root 'tools\wix314'
$env:PATH += ";$env:USERPROFILE\.cargo\bin"

function Invoke-Tool([string]$Program, [string[]]$Arguments) {
    & $Program @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Program failed ($LASTEXITCODE)" }
}

$sumatra = Get-ChildItem (Join-Path $root 'SumatraPDF-*\SumatraPDF*.exe') | Select-Object -First 1
if (-not $sumatra) { throw 'SumatraPDF was not found in the project folder.' }
# The notice and licence files installed with it name one version.
$bundled = $sumatra.VersionInfo.ProductVersion
if (-not (Select-String -Path "$PSScriptRoot\sumatrapdf\NOTICE.txt" -SimpleMatch "SumatraPDF $bundled," -Quiet)) {
    throw "installer\sumatrapdf is not for SumatraPDF $bundled. Update its notice and license files."
}
if (-not (Test-Path "$wix\candle.exe")) { throw "WiX was not found in $wix." }

Invoke-Tool cargo @('build', '--release', '--manifest-path', "$root\Cargo.toml")
Invoke-Tool cargo @('build', '--release', '--manifest-path', "$PSScriptRoot\actions\Cargo.toml")

$version = (Select-String -Path "$root\Cargo.toml" -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
$build = Join-Path $root 'target\installer'
$msi = Join-Path $root "dist\PrintBridge-$version.msi"
New-Item -ItemType Directory -Force $build, (Split-Path $msi) | Out-Null

$extensions = @('-ext', 'WixUIExtension', '-ext', 'WixUtilExtension', '-ext', 'WixFirewallExtension')

Invoke-Tool "$wix\candle.exe" (@(
        '-nologo', '-arch', 'x64', '-out', "$build\",
        "-dVersion=$version",
        "-dServerExe=$root\target\release\printbridge.exe",
        "-dSumatraExe=$($sumatra.FullName)",
        "-dActionsDll=$PSScriptRoot\actions\target\release\setup_actions.dll",
        "$PSScriptRoot\product.wxs", "$PSScriptRoot\wizard.wxs"
    ) + $extensions)

Invoke-Tool "$wix\light.exe" (@(
        '-nologo', '-cultures:en-us', '-spdb', '-out', $msi,
        "$build\product.wixobj", "$build\wizard.wixobj"
    ) + $extensions)

Write-Host "Built $msi"
