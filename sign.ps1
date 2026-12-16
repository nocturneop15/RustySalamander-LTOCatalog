# Signs the release zip that package.ps1 made with RustySalamander's signing
# key (minisign, which asks for the key's password): <zip>.minisig next to the
# zip, attached to the release with it. RustySalamander 0.9.25-beta and later
# install and update an official plugin only from a zip signed this way.
#
#   .\sign.ps1                      the zip in target\release\dist
#   .\sign.ps1 -Key <secret key>    default %USERPROFILE%\.minisign\rustysalamander.key
#
# Needs minisign: winget install jedisct1.minisign. The secret key never goes
# into a repository.
param([string]$Key = "$env:USERPROFILE\.minisign\rustysalamander.key")
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot
if (-not (Get-Command minisign -ErrorAction SilentlyContinue)) { throw "minisign is not installed: winget install jedisct1.minisign" }
if (-not (Test-Path $Key -PathType Leaf)) { throw "No signing key at $Key" }
$zip = @(Get-ChildItem target\release\dist\*-api*.zip)
if ($zip.Count -ne 1) { throw "Expected one release zip in target\release\dist (run .\package.ps1 first), found $($zip.Count)" }
$zip = $zip[0].FullName
& minisign -S -s $Key -m $zip
if ($LASTEXITCODE -ne 0) { throw "minisign failed" }
# minisign 2 names its signature <zip>.minisig2; the program reads <zip>.minisig
if (Test-Path "$zip.minisig2") { Move-Item "$zip.minisig2" "$zip.minisig" -Force }
# checked with the public key, as the program will
$pub = Get-Content "$Key.pub" -ErrorAction SilentlyContinue | Select-Object -Last 1
if ($pub) {
    & minisign -V -P $pub -x "$zip.minisig" -m $zip -q
    if ($LASTEXITCODE -ne 0) { throw "The signature doesn't check out" }
}
Write-Output "signed: $zip.minisig"
