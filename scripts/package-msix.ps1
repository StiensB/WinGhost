[CmdletBinding()]
param(
    [ValidatePattern('^\d+\.\d+\.\d+(?:\.\d+)?$')]
    [string]$Version,
    [ValidatePattern('^[A-Za-z0-9.-]{3,50}$')]
    [string]$IdentityName = 'WinGhost.Placeholder',
    [string]$Publisher = 'CN=REPLACE_WITH_YOUR_CERTIFICATE_SUBJECT',
    [string]$DisplayName = 'WinGhost (placeholder identity)',
    [string]$CertificatePath = $env:WINGHOST_SIGN_CERTIFICATE,
    [string]$CertificatePassword = $env:WINGHOST_SIGN_CERTIFICATE_PASSWORD,
    [string]$TimestampUrl
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Get-CargoPath {
    if ($env:USERPROFILE) {
        $userCargo = Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe'
        if (Test-Path -LiteralPath $userCargo -PathType Leaf) {
            return (Resolve-Path -LiteralPath $userCargo).Path
        }
    }

    $cargoCommand = Get-Command cargo -CommandType Application -ErrorAction SilentlyContinue
    if ($null -ne $cargoCommand) {
        return $cargoCommand.Source
    }

    throw 'Cargo was not found at $env:USERPROFILE\.cargo\bin\cargo.exe or on PATH. Install Rust with rustup and retry.'
}

function Get-ToolPath {
    param([Parameter(Mandatory = $true)][string]$Name)

    $command = Get-Command $Name -CommandType Application -ErrorAction SilentlyContinue
    if ($null -ne $command) {
        return $command.Source
    }

    if (${env:ProgramFiles(x86)}) {
        $sdkBin = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin'
        if (Test-Path -LiteralPath $sdkBin -PathType Container) {
            $candidates = @(
                (Join-Path $sdkBin "x64\$Name")
                (Get-ChildItem -LiteralPath $sdkBin -Directory -ErrorAction SilentlyContinue |
                    Sort-Object Name -Descending |
                    ForEach-Object { Join-Path $_.FullName "x64\$Name" })
            )
            foreach ($candidate in $candidates) {
                if (Test-Path -LiteralPath $candidate -PathType Leaf) {
                    return (Resolve-Path -LiteralPath $candidate).Path
                }
            }
        }
    }

    return $null
}

function Invoke-ExternalTool {
    param(
        [Parameter(Mandatory = $true)][string]$Tool,
        [Parameter(Mandatory = $true)][string[]]$Arguments,
        [string[]]$RedactValues = @()
    )

    $displayArguments = foreach ($argument in $Arguments) {
        if ($RedactValues -contains $argument) {
            '***'
        } else {
            $argument
        }
    }
    Write-Host ("Running: " + $Tool + ' ' + ($displayArguments -join ' '))
    & $Tool @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "$Tool failed with exit code $LASTEXITCODE."
    }
}

function Get-ChildOutputPath {
    param(
        [Parameter(Mandatory = $true)][string]$Root,
        [Parameter(Mandatory = $true)][string]$Child
    )

    $rootPath = [IO.Path]::GetFullPath($Root).TrimEnd('\')
    $childPath = [IO.Path]::GetFullPath((Join-Path $rootPath $Child))
    $prefix = $rootPath + '\'
    if (-not $childPath.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)) {
        throw "Refusing to use output path outside the resolved MSIX dist directory: $childPath"
    }

    return $childPath
}

function Escape-Xml {
    param([Parameter(Mandatory = $true)][string]$Value)
    return [Security.SecurityElement]::Escape($Value)
}

$repositoryRoot = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
$appCargoToml = Join-Path $repositoryRoot 'crates\winghost-app\Cargo.toml'
$manifestTemplate = Join-Path $repositoryRoot 'packaging\msix\AppxManifest.xml'
$assetDirectory = Join-Path $repositoryRoot 'packaging\msix\Assets'
if (-not (Test-Path -LiteralPath $appCargoToml -PathType Leaf)) {
    throw "Could not find the WinGhost application manifest at $appCargoToml."
}
if (-not (Test-Path -LiteralPath $manifestTemplate -PathType Leaf)) {
    throw "Could not find the MSIX manifest template at $manifestTemplate."
}
if (-not (Test-Path -LiteralPath $assetDirectory -PathType Container)) {
    throw "Could not find the MSIX visual assets at $assetDirectory."
}
if ([string]::IsNullOrWhiteSpace($Publisher) -or [string]::IsNullOrWhiteSpace($DisplayName)) {
    throw 'Publisher and DisplayName must not be empty.'
}

if (-not $Version) {
    $cargoToml = Get-Content -LiteralPath $appCargoToml -Raw
    if ($cargoToml -notmatch '(?m)^version\s*=\s*"(\d+\.\d+\.\d+)"\s*$') {
        throw "Could not determine a three-part application version from $appCargoToml."
    }
    $Version = $Matches[1]
}
$packageVersion = if ($Version.Split('.').Count -eq 3) { "$Version.0" } else { $Version }

$makeAppx = Get-ToolPath -Name 'MakeAppx.exe'
$signTool = Get-ToolPath -Name 'SignTool.exe'
if (-not $makeAppx) {
    throw 'MakeAppx.exe was not found. Install the Windows 10 or Windows 11 SDK (App Certification Kit / MSIX Packaging Tools) and add its bin directory to PATH. No MSIX was created.'
}
if (-not $signTool) {
    Write-Host 'SignTool.exe was not found. An unsigned MSIX can still be built; install the Windows SDK Signing Tools before opting in to signing.'
}

$distRoot = Join-Path $repositoryRoot 'dist\msix'
$outputDirectory = Get-ChildOutputPath -Root $distRoot -Child "WinGhost-$packageVersion-x64"
$payloadDirectory = Join-Path $outputDirectory 'package'
$msixPath = Get-ChildOutputPath -Root $distRoot -Child "WinGhost-$packageVersion-x64.msix"
$executablePath = Join-Path $repositoryRoot 'target\release\winghost-app.exe'

$cargo = Get-CargoPath
Push-Location $repositoryRoot
try {
    Invoke-ExternalTool -Tool $cargo -Arguments @('build', '--release')
} finally {
    Pop-Location
}
if (-not (Test-Path -LiteralPath $executablePath -PathType Leaf)) {
    throw "Release build completed but the expected executable is missing: $executablePath"
}

New-Item -ItemType Directory -Path $distRoot -Force | Out-Null
if (Test-Path -LiteralPath $outputDirectory) {
    Remove-Item -LiteralPath $outputDirectory -Recurse -Force
}
if (Test-Path -LiteralPath $msixPath) {
    Remove-Item -LiteralPath $msixPath -Force
}
New-Item -ItemType Directory -Path $payloadDirectory -Force | Out-Null

$manifestText = Get-Content -LiteralPath $manifestTemplate -Raw
$manifestText = $manifestText.Replace('WinGhost.Placeholder', (Escape-Xml $IdentityName))
$manifestText = $manifestText.Replace('CN=REPLACE_WITH_YOUR_CERTIFICATE_SUBJECT', (Escape-Xml $Publisher))
$manifestText = $manifestText.Replace('WinGhost (placeholder identity)', (Escape-Xml $DisplayName))
$manifestText = $manifestText.Replace('0.1.0.0', $packageVersion)
$utf8WithoutBom = New-Object System.Text.UTF8Encoding($false)
[IO.File]::WriteAllText((Join-Path $payloadDirectory 'AppxManifest.xml'), $manifestText, $utf8WithoutBom)

Copy-Item -LiteralPath $executablePath -Destination (Join-Path $payloadDirectory 'winghost-app.exe') -Force
Copy-Item -LiteralPath $assetDirectory -Destination (Join-Path $payloadDirectory 'Assets') -Recurse -Force

Invoke-ExternalTool -Tool $makeAppx -Arguments @('pack', '/d', $payloadDirectory, '/p', $msixPath, '/o')
if (-not (Test-Path -LiteralPath $msixPath -PathType Leaf)) {
    throw "MakeAppx completed but did not create $msixPath."
}

if ($CertificatePath) {
    if (-not $signTool) {
        throw 'Signing was requested, but SignTool.exe was not found. Install the Windows SDK Signing Tools and retry.'
    }
    if (-not (Test-Path -LiteralPath $CertificatePath -PathType Leaf)) {
        throw "Signing was requested, but the certificate file was not found: $CertificatePath"
    }

    $resolvedCertificatePath = (Resolve-Path -LiteralPath $CertificatePath).Path
    $signArguments = @('sign', '/fd', 'SHA256', '/f', $resolvedCertificatePath)
    if ($CertificatePassword) {
        $signArguments += @('/p', $CertificatePassword)
    }
    if ($TimestampUrl) {
        $timestampUri = [Uri]$TimestampUrl
        if ($timestampUri.Scheme -ne 'https') {
            throw 'TimestampUrl must use HTTPS.'
        }
        $signArguments += @('/tr', $TimestampUrl, '/td', 'SHA256')
    } else {
        Write-Warning 'Signing without a timestamp was requested. Supply -TimestampUrl for a durable release signature.'
    }
    $signArguments += $msixPath
    Invoke-ExternalTool -Tool $signTool -Arguments $signArguments -RedactValues @($CertificatePassword)
    Write-Host "Signed MSIX: $msixPath"
} else {
    Write-Host 'Unsigned MSIX created. Signing is opt-in: pass -CertificatePath or set WINGHOST_SIGN_CERTIFICATE. No certificate was generated or selected.'
    Write-Host "Unsigned MSIX: $msixPath"
}
