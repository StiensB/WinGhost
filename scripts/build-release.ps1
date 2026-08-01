[CmdletBinding()]
param(
    [ValidatePattern('^[0-9A-Za-z][0-9A-Za-z.+-]*$')]
    [string]$Version,
    [string]$OutputRoot = (Join-Path $PSScriptRoot '..\dist'),
    [switch]$SkipValidation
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

function Invoke-Cargo {
    param([Parameter(Mandatory = $true)][string[]]$Arguments)

    Write-Host ("Running: cargo " + ($Arguments -join ' '))
    & $script:CargoPath @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "cargo $($Arguments -join ' ') failed with exit code $LASTEXITCODE."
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
        throw "Refusing to use output path outside the resolved dist directory: $childPath"
    }

    return $childPath
}

$repositoryRoot = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
$appManifest = Join-Path $repositoryRoot 'crates\winghost-app\Cargo.toml'
if (-not (Test-Path -LiteralPath $appManifest -PathType Leaf)) {
    throw "Could not find the WinGhost application manifest at $appManifest."
}

if (-not $Version) {
    $manifestText = Get-Content -LiteralPath $appManifest -Raw
    if ($manifestText -notmatch '(?m)^version\s*=\s*"([^"]+)"\s*$') {
        throw "Could not determine the application version from $appManifest."
    }
    $Version = $Matches[1]
}

$distRoot = if ([IO.Path]::IsPathRooted($OutputRoot)) {
    [IO.Path]::GetFullPath($OutputRoot)
} else {
    [IO.Path]::GetFullPath((Join-Path $repositoryRoot $OutputRoot))
}
$outputDirectory = Get-ChildOutputPath -Root $distRoot -Child "WinGhost-$Version-win-x64"
$zipPath = Get-ChildOutputPath -Root $distRoot -Child "WinGhost-$Version-win-x64.zip"
$executablePath = Join-Path $repositoryRoot 'target\release\winghost-app.exe'

$script:CargoPath = Get-CargoPath
if ($null -eq (Get-Command Compress-Archive -ErrorAction SilentlyContinue)) {
    throw 'Compress-Archive is unavailable. Run this script with Windows PowerShell 5.0 or later.'
}
Push-Location $repositoryRoot
try {
    if (-not $SkipValidation) {
        Invoke-Cargo -Arguments @('fmt', '--all', '--', '--check')
        Invoke-Cargo -Arguments @('clippy', '--workspace', '--all-targets', '--', '-D', 'warnings')
        Invoke-Cargo -Arguments @('test', '--workspace')
    }
    Invoke-Cargo -Arguments @('build', '--release')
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
if (Test-Path -LiteralPath $zipPath) {
    Remove-Item -LiteralPath $zipPath -Force
}

New-Item -ItemType Directory -Path $outputDirectory -Force | Out-Null
Copy-Item -LiteralPath $executablePath -Destination (Join-Path $outputDirectory 'winghost-app.exe') -Force

$releaseDocuments = @(
    'README.md',
    'LICENSE',
    'LICENSE-MIT',
    'NOTICE',
    'THIRD_PARTY_NOTICES.md'
)
foreach ($document in $releaseDocuments) {
    $source = Join-Path $repositoryRoot $document
    if (Test-Path -LiteralPath $source -PathType Leaf) {
        Copy-Item -LiteralPath $source -Destination (Join-Path $outputDirectory $document) -Force
    }
}

Compress-Archive -LiteralPath $outputDirectory -DestinationPath $zipPath -CompressionLevel Optimal
if (-not (Test-Path -LiteralPath $zipPath -PathType Leaf)) {
    throw "Portable archive creation did not produce $zipPath."
}

Write-Host "Portable release directory: $outputDirectory"
Write-Host "Portable release ZIP: $zipPath"
