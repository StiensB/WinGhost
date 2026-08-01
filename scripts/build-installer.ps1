[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Get-InnoSetupCompiler {
    $candidates = @()
    if (${env:ProgramFiles(x86)}) {
        $candidates += Join-Path ${env:ProgramFiles(x86)} 'Inno Setup 6\ISCC.exe'
    }
    if ($env:ProgramFiles) {
        $candidates += Join-Path $env:ProgramFiles 'Inno Setup 6\ISCC.exe'
    }
    if ($env:LOCALAPPDATA) {
        $candidates += Join-Path $env:LOCALAPPDATA 'Programs\Inno Setup 6\ISCC.exe'
    }

    foreach ($candidate in $candidates) {
        if ($candidate -and (Test-Path -LiteralPath $candidate -PathType Leaf)) {
            return (Resolve-Path -LiteralPath $candidate).Path
        }
    }

    $isccCommand = Get-Command ISCC.exe -CommandType Application -ErrorAction SilentlyContinue
    if ($null -ne $isccCommand) {
        return $isccCommand.Source
    }

    throw 'ISCC.exe was not found. Install Inno Setup 6.7.3 from https://jrsoftware.org/isinfo.php or add its directory to PATH. No installer was created.'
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
        throw "Refusing to use output path outside the resolved installer directory: $childPath"
    }

    return $childPath
}

$repositoryRoot = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
$appManifest = Join-Path $repositoryRoot 'crates\winghost-app\Cargo.toml'
$buildReleaseScript = Join-Path $repositoryRoot 'scripts\build-release.ps1'
$installerScript = Join-Path $repositoryRoot 'packaging\inno\WinGhost.iss'

foreach ($requiredPath in @($appManifest, $buildReleaseScript, $installerScript)) {
    if (-not (Test-Path -LiteralPath $requiredPath -PathType Leaf)) {
        throw "Required installer input was not found: $requiredPath"
    }
}

$manifestText = Get-Content -LiteralPath $appManifest -Raw
if ($manifestText -notmatch '(?m)^version\s*=\s*"([^"]+)"\s*$') {
    throw "Could not determine the application version from $appManifest."
}
$version = $Matches[1]

& $buildReleaseScript -Version $version
if ($LASTEXITCODE -ne 0) {
    throw "Portable release build failed with exit code $LASTEXITCODE."
}

$portableDirectory = Join-Path $repositoryRoot "dist\WinGhost-$version-win-x64"
$portableExecutable = Join-Path $portableDirectory 'winghost-app.exe'
if (-not (Test-Path -LiteralPath $portableExecutable -PathType Leaf)) {
    throw "Validated portable release did not produce the expected executable: $portableExecutable"
}

$installerDirectory = Join-Path $repositoryRoot 'dist\installer'
$setupPath = Get-ChildOutputPath -Root $installerDirectory -Child "WinGhost-Setup-$version-x64.exe"
$iscc = Get-InnoSetupCompiler

New-Item -ItemType Directory -Path $installerDirectory -Force | Out-Null
if (Test-Path -LiteralPath $setupPath -PathType Leaf) {
    Remove-Item -LiteralPath $setupPath -Force
}

Write-Host "Running: $iscc $installerScript"
& $iscc `
    "/DAppVersion=$version" `
    "/DSourceRoot=$repositoryRoot" `
    "/DOutputDir=$installerDirectory" `
    $installerScript
if ($LASTEXITCODE -ne 0) {
    throw "ISCC.exe failed with exit code $LASTEXITCODE."
}

if (-not (Test-Path -LiteralPath $setupPath -PathType Leaf)) {
    throw "Inno Setup completed but did not create $setupPath."
}

Write-Host "Setup installer: $setupPath"
