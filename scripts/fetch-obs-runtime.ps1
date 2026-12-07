<#
.SYNOPSIS
    Fetch the pinned OBS runtime that the Windows installer ships.

.DESCRIPTION
    Downloads the prebuilt OBS runtime (obs.dll, codecs, plugins, data\) that the
    libobs-rs bootstrapper used to download on first launch, verifies its SHA-256 and
    unpacks it under build\obs-runtime\<tag>\. build\ is gitignored. Writes that
    directory to the pipeline so callers can stage it.

    The installer ships this runtime (instead of the agent downloading it) so every
    binary can carry our Authenticode signature: Smart App Control blocks unsigned
    code and does not accept the ECC signatures the upstream OBS binaries carry
    (PDOOM-1913).

    The tag must stay on the OBS ABI the libobs-rs bindings target (32.0.x, see
    resolve_obs_abi() in build.rs). Bumping it means a new tag + its .sha256 here,
    and the same OBS version in fetch-obs-source.ps1 and
    installer\windows\licenses\THIRD-PARTY-NOTICES.txt (OBS is GPL: every release
    ships the matching source).

.EXAMPLE
    $obsDir = pwsh scripts\fetch-obs-runtime.ps1
#>
[CmdletBinding()]
param(
    [string]$Tag = "obs-build-32.0.2",
    # SHA-256 of obs-build.7z for $Tag (the release's obs-build.sha256 asset).
    [string]$Sha256 = "2F80675AEE9381BE275B845B24700D73AFE0093AAB38FDABD7A8A0915112E1E9"
)

$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path -Parent $PSScriptRoot
$destDir  = Join-Path $repoRoot "build\obs-runtime\$Tag"

if (Test-Path (Join-Path $destDir 'obs.dll')) {
    Write-Host "OBS runtime $Tag already present at $destDir" -ForegroundColor Green
    Write-Output $destDir
    return
}

$url = "https://github.com/sshcrack/libobs-builds/releases/download/$Tag/obs-build.7z"
$tmp = Join-Path ([System.IO.Path]::GetTempPath()) "crowd-cast-obs-runtime-$Tag"
if (Test-Path $tmp) { Remove-Item $tmp -Recurse -Force }
New-Item -ItemType Directory -Force -Path $tmp | Out-Null
$archive = Join-Path $tmp 'obs-build.7z'

Write-Host "==> Downloading $url" -ForegroundColor Cyan
$ProgressPreference = 'SilentlyContinue'
Invoke-WebRequest -Uri $url -OutFile $archive -UseBasicParsing

$actual = (Get-FileHash -Path $archive -Algorithm SHA256).Hash
if ($actual -ne $Sha256.ToUpperInvariant()) {
    throw "SHA-256 mismatch for $url (expected $Sha256, got $actual)."
}

# Windows' bundled bsdtar reads 7z (LZMA2) natively; 7-Zip (preinstalled on GitHub's
# Windows runners) is the fallback for a tar built without it.
$extract = Join-Path $tmp 'x'
New-Item -ItemType Directory -Force -Path $extract | Out-Null
& "$env:SystemRoot\System32\tar.exe" -xf $archive -C $extract
if ($LASTEXITCODE -ne 0) {
    $sevenZip = @("$env:ProgramFiles\7-Zip\7z.exe", (Get-Command 7z.exe -ErrorAction SilentlyContinue).Source) |
        Where-Object { $_ -and (Test-Path $_) } | Select-Object -First 1
    if (-not $sevenZip) { throw "Extracting $archive failed (tar exit $LASTEXITCODE) and 7-Zip is not installed." }
    Remove-Item $extract -Recurse -Force; New-Item -ItemType Directory -Force -Path $extract | Out-Null
    & $sevenZip x $archive "-o$extract" -y | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "Extracting $archive failed (7-Zip exit $LASTEXITCODE)." }
}
if (-not (Test-Path (Join-Path $extract 'obs.dll'))) { throw "obs.dll missing from $url." }

New-Item -ItemType Directory -Force -Path (Split-Path -Parent $destDir) | Out-Null
if (Test-Path $destDir) { Remove-Item $destDir -Recurse -Force }
Move-Item $extract $destDir
Remove-Item $tmp -Recurse -Force -ErrorAction SilentlyContinue

Write-Host "==> OBS runtime $Tag ready at $destDir" -ForegroundColor Green
Write-Output $destDir
