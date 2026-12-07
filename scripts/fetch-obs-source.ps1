<#
.SYNOPSIS
    Fetch the OBS Studio source release matching the bundled OBS runtime.

.DESCRIPTION
    The Windows installer ships OBS Studio binaries (scripts\fetch-obs-runtime.ps1),
    and OBS is GPL, so every Windows release carries the matching OBS source next to
    the installer (installer\windows\licenses\THIRD-PARTY-NOTICES.txt points there).
    Downloads the OBS Project's own source tarball for that version, verifies its
    SHA-256, and writes it to -OutDir for the release workflow to attach.

    Keep $Version on the same OBS release as the runtime tag in
    fetch-obs-runtime.ps1 (obs-build-<version>) and the notice.

.EXAMPLE
    pwsh scripts\fetch-obs-source.ps1 -OutDir dist
#>
[CmdletBinding()]
param(
    [string]$OutDir = 'dist',
    [string]$Version = '32.0.2',
    # SHA-256 of OBS-Studio-<version>-Sources.tar.gz from the OBS GitHub release.
    [string]$Sha256 = '48D744037C553EEA8F9B76BF46F6DCAC753E52871F49B2C1A2580757F723A1B7'
)

$ErrorActionPreference = 'Stop'
$name = "OBS-Studio-$Version-Sources.tar.gz"
$url  = "https://github.com/obsproject/obs-studio/releases/download/$Version/$name"
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$out = Join-Path $OutDir $name

Write-Host "==> Downloading $url" -ForegroundColor Cyan
$ProgressPreference = 'SilentlyContinue'
Invoke-WebRequest -Uri $url -OutFile $out -UseBasicParsing

$actual = (Get-FileHash -Path $out -Algorithm SHA256).Hash
if ($actual -ne $Sha256.ToUpperInvariant()) {
    Remove-Item $out -Force
    throw "SHA-256 mismatch for $url (expected $Sha256, got $actual)."
}
Write-Host "==> OBS source ready at $out" -ForegroundColor Green
