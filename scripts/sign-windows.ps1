<#
.SYNOPSIS
    Authenticode-sign Windows binaries with Azure Trusted Signing (Artifact Signing).

.DESCRIPTION
    Signs every given file, and every .exe/.dll under every given directory, with the
    crowdcastsign account's crowdcast-public certificate profile, via signtool and
    Microsoft's signing plug-in (Microsoft.ArtifactSigning.Client, pinned below and
    cached under %LOCALAPPDATA%\crowd-cast-build). Any existing signature is replaced:
    Smart App Control only accepts RSA signatures, and the upstream OBS binaries carry
    ECC ones (PDOOM-1913).

    Credentials come from the environment the way the CI action passes them
    (AZURE_TENANT_ID / AZURE_CLIENT_ID / AZURE_CLIENT_SECRET), or from an `az login`
    session.

    Runs on Windows PowerShell 5.1 as well as pwsh, because Inno Setup's SignTool hook
    calls it (see installer\windows\crowd-cast.iss) for the uninstaller and the setup.

    Dry run without Azure: set CROWD_CAST_SIGN_TEST_CERT (or -TestCertThumbprint) to
    the thumbprint of a code-signing certificate in Cert:\CurrentUser\My, e.g. one from
    New-SelfSignedCertificate -Type CodeSigningCert. Nothing it signs is trusted.

.EXAMPLE
    powershell -File scripts\sign-windows.ps1 dist\payload
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true, Position = 0, ValueFromRemainingArguments = $true)]
    [string[]]$Path,
    [string]$TestCertThumbprint = $env:CROWD_CAST_SIGN_TEST_CERT
)

$ErrorActionPreference = 'Stop'

$Endpoint     = 'https://weu.codesigning.azure.net/'
$Account      = 'crowdcastsign'
$CertProfile  = 'crowdcast-public'
$TimestampUrl = 'http://timestamp.acs.microsoft.com'
# The plug-in version azure/artifact-signing-action@v2 uses; it runs on .NET 8.
$DlibVersion  = '1.0.128'
$DlibSha256   = '74BD7D27E6CE1051409C38D9B46BC8DF0400ECD643D51FFBF2AC00869061E40B'

$files = @(foreach ($p in $Path) {
    $item = Get-Item -LiteralPath $p
    if ($item.PSIsContainer) {
        Get-ChildItem -LiteralPath $item.FullName -Recurse -File |
            Where-Object { $_.Extension -eq '.exe' -or $_.Extension -eq '.dll' } |
            ForEach-Object { $_.FullName }
    } else {
        $item.FullName
    }
})
if ($files.Count -eq 0) { throw "Nothing to sign under: $($Path -join ', ')" }

function Get-PinnedPackage([string]$Id, [string]$Version, [string]$Sha256) {
    $dir = Join-Path $env:LOCALAPPDATA "crowd-cast-build\$Id\$Version"
    if (-not (Test-Path $dir)) {
        $url = "https://api.nuget.org/v3-flatcontainer/$Id/$Version/$Id.$Version.nupkg"
        $zip = Join-Path ([System.IO.Path]::GetTempPath()) "$Id.$Version.zip"
        Write-Host "==> Downloading $url" -ForegroundColor Cyan
        $ProgressPreference = 'SilentlyContinue'
        Invoke-WebRequest -Uri $url -OutFile $zip -UseBasicParsing
        $actual = (Get-FileHash -Path $zip -Algorithm SHA256).Hash
        if ($actual -ne $Sha256) { throw "SHA-256 mismatch for $url (expected $Sha256, got $actual)." }
        Expand-Archive -Path $zip -DestinationPath $dir -Force
        Remove-Item $zip -Force
    }
    return $dir
}

# The Windows SDK's signtool (10.0.22621.755+ supports the signing plug-in), else the
# same pinned SDK build tools package the signing action uses.
$signtool = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\*\x64\signtool.exe" -ErrorAction SilentlyContinue |
    Where-Object { $_.Directory.Parent.Name -match '^\d+\.\d+\.\d+\.\d+$' -and [version]$_.Directory.Parent.Name -ge [version]'10.0.22621.0' } |
    Sort-Object { [version]$_.Directory.Parent.Name } -Descending |
    Select-Object -First 1
if (-not $signtool) {
    $tools = Get-PinnedPackage 'microsoft.windows.sdk.buildtools' '10.0.26100.4188' '180DEB372659029864C10A0C04787833234D64AACD1D2C0661D2C00295D8E022'
    $signtool = Get-Item (Join-Path $tools 'bin\10.0.26100.0\x64\signtool.exe')
}

if ($TestCertThumbprint) {
    Write-Host "==> TEST signing with local certificate $TestCertThumbprint (not trusted)" -ForegroundColor Yellow
    $signArgs = @('sign', '/fd', 'SHA256', '/sha1', $TestCertThumbprint)
} else {
    $cache = Get-PinnedPackage 'microsoft.artifactsigning.client' $DlibVersion $DlibSha256
    $dlib  = Join-Path $cache 'bin\x64\Azure.CodeSigning.Dlib.dll'
    if (-not (Test-Path $dlib)) { throw "Signing plug-in not found at $dlib." }
    # Only the credential sources CI and a developer use: environment (service
    # principal) and an Azure CLI login. Everything else is skipped so a missing
    # login fails fast instead of probing managed identity and friends.
    $metadata = Join-Path $cache 'metadata.json'
    @{
        Endpoint               = $Endpoint
        CodeSigningAccountName = $Account
        CertificateProfileName = $CertProfile
        ExcludeCredentials     = @(
            'WorkloadIdentityCredential', 'ManagedIdentityCredential', 'SharedTokenCacheCredential',
            'VisualStudioCredential', 'VisualStudioCodeCredential', 'AzurePowerShellCredential',
            'AzureDeveloperCliCredential', 'InteractiveBrowserCredential'
        )
    } | ConvertTo-Json | Set-Content -Path $metadata -Encoding ASCII
    $signArgs = @('sign', '/v', '/debug', '/fd', 'SHA256', '/tr', $TimestampUrl, '/td', 'SHA256',
                  '/dlib', $dlib, '/dmdf', $metadata)
}

# Keep each signtool command line well under the Windows limit.
$batch = New-Object System.Collections.Generic.List[string]
$length = 0
$batches = New-Object System.Collections.Generic.List[object]
foreach ($f in $files) {
    if ($batch.Count -gt 0 -and ($length + $f.Length) -gt 20000) {
        $batches.Add($batch.ToArray()); $batch.Clear(); $length = 0
    }
    $batch.Add($f); $length += $f.Length + 3
}
if ($batch.Count -gt 0) { $batches.Add($batch.ToArray()) }

Write-Host "==> Signing $($files.Count) file(s) with $($signtool.FullName)" -ForegroundColor Cyan
foreach ($b in $batches) {
    & $signtool.FullName @signArgs @b
    if ($LASTEXITCODE -ne 0) { throw "signtool failed (exit $LASTEXITCODE)." }
}
