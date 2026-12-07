<#
.SYNOPSIS
    Build the crowd-cast Windows installer (release binary + Inno Setup package).

.DESCRIPTION
    Compiles the release agent binary, stages it with WinSparkle.dll and the pinned
    OBS runtime (scripts\fetch-obs-runtime.ps1) under dist\payload\, and runs the
    Inno Setup compiler (ISCC) on installer\windows\crowd-cast.iss to produce
    dist\crowd-cast-setup.exe.

    With -Sign, every .exe/.dll in the payload is Authenticode-signed before ISCC
    packs it, and ISCC signs the uninstaller and the setup itself, all through
    scripts\sign-windows.ps1 (Azure Trusted Signing). Smart App Control blocks any
    unsigned or ECC-signed binary, so a release must ship nothing else (PDOOM-1913).
    The setup is final once this script returns: sign the update feed (Ed25519) only
    after it.

    The upload endpoint is baked in at build time, so CROWD_CAST_API_GATEWAY_URL
    must be set (env var) or passed via -ApiGatewayUrl.

.EXAMPLE
    $env:CROWD_CAST_API_GATEWAY_URL = "https://.../prod/presign"
    pwsh scripts\build-windows-installer.ps1

.EXAMPLE
    pwsh scripts\build-windows-installer.ps1 -ApiGatewayUrl "https://.../prod/presign" -Version 1.0.3 -Sign
#>
[CmdletBinding()]
param(
    [string]$ApiGatewayUrl = $env:CROWD_CAST_API_GATEWAY_URL,
    [string]$Version,
    [string]$Iscc,
    # Authenticode-sign the payload, the uninstaller and the setup (see DESCRIPTION).
    [switch]$Sign,
    # Package an existing build instead of running cargo (local iteration).
    [switch]$SkipBuild
)

$ErrorActionPreference = 'Stop'
$repoRoot   = Split-Path -Parent $PSScriptRoot
$iss        = Join-Path $repoRoot 'installer\windows\crowd-cast.iss'
$targetDir  = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $repoRoot 'target' }
$releaseDir = Join-Path $targetDir 'release'
$exePath    = Join-Path $releaseDir 'crowd-cast-agent.exe'
# Straight from the fetched SDK (as generate-appcast-win.ps1 takes winsparkle-tool),
# not the copy build.rs drops next to the exe: with the CI runner's Rust 1.100 that
# copy was no longer in target\release.
$winSparkle = Join-Path $repoRoot 'build\winsparkle\0.9.3\WinSparkle.dll'
$payload    = Join-Path $repoRoot 'dist\payload'
$signScript = Join-Path $PSScriptRoot 'sign-windows.ps1'

if (-not $SkipBuild -and [string]::IsNullOrWhiteSpace($ApiGatewayUrl)) {
    throw "CROWD_CAST_API_GATEWAY_URL is required (set the env var or pass -ApiGatewayUrl)."
}

# Version: default to the [package] version in Cargo.toml.
if ([string]::IsNullOrWhiteSpace($Version)) {
    $line = Select-String -Path (Join-Path $repoRoot 'Cargo.toml') -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1
    if (-not $line) { throw "Could not read version from Cargo.toml." }
    $Version = $line.Matches[0].Groups[1].Value
}
# Inno's VersionInfoVersion needs a numeric x.y.z.b; strip any pre-release suffix.
$numeric = ($Version -split '[-+]')[0]
$parts = $numeric.Split('.')
while ($parts.Count -lt 4) { $parts += '0' }
$versionInfo = ($parts[0..3]) -join '.'

# Locate ISCC.
if (-not $Iscc) {
    $candidates = @(
        "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe",
        "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
        "$env:ProgramFiles\Inno Setup 6\ISCC.exe"
    )
    $Iscc = $candidates | Where-Object { Test-Path $_ } | Select-Object -First 1
    if (-not $Iscc) { $Iscc = (Get-Command ISCC.exe -ErrorAction SilentlyContinue).Source }
}
if (-not $Iscc -or -not (Test-Path $Iscc)) {
    throw "ISCC.exe (Inno Setup 6) not found. Install it: winget install JRSoftware.InnoSetup"
}

# Fetch the WinSparkle auto-update runtime the installer ships.
Write-Host "==> Fetching WinSparkle..." -ForegroundColor Cyan
# Invoked as a PowerShell script (not an exe), so it throws on failure under
# $ErrorActionPreference='Stop'; don't gate on $LASTEXITCODE (only set by exes).
& (Join-Path $PSScriptRoot 'fetch-winsparkle.ps1')

if (-not $SkipBuild) {
    Write-Host "==> Building release binary (v$Version)..." -ForegroundColor Cyan
    $env:CROWD_CAST_API_GATEWAY_URL = $ApiGatewayUrl
    & cargo build --release
    if ($LASTEXITCODE -ne 0) { throw "cargo build --release failed." }
}
if (-not (Test-Path $exePath)) { throw "Expected binary not found at $exePath." }
if (-not (Test-Path $winSparkle)) { throw "WinSparkle.dll not found at $winSparkle (run scripts/fetch-winsparkle.ps1)." }

# The OBS runtime ships in the installer, including the real obs.dll the agent links
# against (the build's 60 KB obs.dll stub is not shipped).
Write-Host "==> Fetching the OBS runtime..." -ForegroundColor Cyan
$obsRuntime = & (Join-Path $PSScriptRoot 'fetch-obs-runtime.ps1') | Select-Object -Last 1

Write-Host "==> Staging the installer payload in $payload" -ForegroundColor Cyan
if (Test-Path $payload) { Remove-Item $payload -Recurse -Force }
New-Item -ItemType Directory -Force -Path $payload | Out-Null
Copy-Item -Path (Join-Path $obsRuntime '*') -Destination $payload -Recurse -Force
Copy-Item -Path $exePath, $winSparkle -Destination $payload -Force

$isccArgs = @("/DAppVersion=$Version", "/DAppVersionInfo=$versionInfo", "/DSourceDir=$payload")
if ($Sign) {
    Write-Host "==> Signing the payload..." -ForegroundColor Cyan
    & $signScript $payload
    # ISCC runs this for the uninstaller (which is also Setup's temporary self-copy) and
    # for the finished setup. $q is a quote and $f the quoted file name (Inno syntax);
    # single quotes keep PowerShell from expanding them.
    $isccArgs += '/DSIGN'
    $isccArgs += '/Scrowdcastsign=powershell.exe -NoProfile -ExecutionPolicy Bypass -File $q' + $signScript + '$q $f'
}

Write-Host "==> Compiling installer (ISCC)..." -ForegroundColor Cyan
& $Iscc @isccArgs $iss
if ($LASTEXITCODE -ne 0) { throw "ISCC failed." }

$out = Join-Path $repoRoot "dist\crowd-cast-setup.exe"
if (-not (Test-Path $out)) { throw "ISCC reported success but $out was not found." }

if ($Sign) {
    # Every binary the user runs must carry our signature: the payload, the setup, and
    # the uninstaller/self-copy (ISCC refuses to build if that one isn't signed).
    Write-Host "==> Verifying signatures..." -ForegroundColor Cyan
    $expected = if ($env:CROWD_CAST_SIGN_TEST_CERT) { $env:CROWD_CAST_SIGN_TEST_CERT } else { $null }
    $binaries = @(Get-ChildItem $payload -Recurse -File | Where-Object { $_.Extension -eq '.exe' -or $_.Extension -eq '.dll' }) + @(Get-Item $out)
    $bad = foreach ($b in $binaries) {
        $sig = Get-AuthenticodeSignature -FilePath $b.FullName
        $ok = if ($expected) {
            $sig.SignerCertificate -and $sig.SignerCertificate.Thumbprint -eq $expected
        } else {
            $sig.Status -eq 'Valid' -and $sig.SignerCertificate.Subject -match 'pdoom'
        }
        if (-not $ok) { "$($b.FullName): $($sig.Status) [$($sig.SignerCertificate.Subject)] $($sig.StatusMessage)" }
    }
    if ($bad) { throw "Not signed by us:`n$($bad -join "`n")" }
    Write-Host "==> All $($binaries.Count) binaries signed." -ForegroundColor Green
}

Write-Host "==> Installer built: $out" -ForegroundColor Green
