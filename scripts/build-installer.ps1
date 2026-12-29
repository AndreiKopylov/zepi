# Builds Setup and the portable ZIP from one staging tree. Use -Zip for the portable ZIP only.
[CmdletBinding(PositionalBinding = $false)]
param(
    [string]$Repo = '',
    [string]$Payload = '',
    [switch]$KeepStaging,
    [switch]$Zip
)
$ErrorActionPreference = 'Stop'
# A detached 5.1 session once lost Get-FileHash mid-run after the long build.
# Load modules eagerly and verify the late-used cmdlets before doing any work.
Import-Module Microsoft.PowerShell.Utility, Microsoft.PowerShell.Archive
foreach ($name in 'Get-FileHash', 'Compress-Archive') {
    if (-not (Get-Command $name -ErrorAction SilentlyContinue)) { throw "required cmdlet unavailable: $name" }
}
if (-not $Repo) { $Repo = Split-Path $PSScriptRoot -Parent }
$Repo = (Resolve-Path -LiteralPath $Repo).ProviderPath
$rt = Get-Content (Join-Path $Repo 'native\overlay\crates\zed\src\zepi_runtime.rs') -Raw
$m = [regex]::Match($rt, 'PRODUCT_VERSION:\s*&str\s*=\s*"([^"]+)"')
if (-not $m.Success) { throw 'cannot read PRODUCT_VERSION from zepi_runtime.rs' }
$Version = $m.Groups[1].Value
if (-not $Payload) { $Payload = Join-Path $Repo '.local\payload' }
$staging = Join-Path $Repo 'dist\staging'
$dist = Join-Path $Repo 'dist'

# Sources: build output, the repository itself, and the runtime payload (node/python).
# The agent is a single bun binary (agent.exe); node_modules are build-time only.
$fromRepo = @('packages')
# native/overlay holds 635 MB of fork sources; the installer only needs the runtime defaults
$nativeFiles = @('pi-defaults')
$fromPayload = @('python')
foreach ($item in $fromRepo) { if (-not (Test-Path (Join-Path $Repo $item))) { throw ('repo is missing ' + $item) } }
if (-not (Test-Path (Join-Path $Repo 'native\pi-defaults'))) { throw 'repo is missing native/pi-defaults' }
foreach ($item in $fromPayload) { if (-not (Test-Path (Join-Path $Payload $item))) { throw ('payload is missing ' + (Join-Path $Payload $item) + ' (scripts/prepare-python.ps1)') } }
if (-not (Test-Path (Join-Path $Repo 'native\pi-defaults\skills'))) { throw 'repo is missing native/pi-defaults/skills' }
if (-not $Zip) {
    $iscc = @(
        (Join-Path $env:LOCALAPPDATA 'Programs\Inno Setup 6\ISCC.exe'),
        'C:\Program Files (x86)\Inno Setup 6\ISCC.exe',
        'C:\Program Files\Inno Setup 6\ISCC.exe'
    ) | Where-Object { Test-Path $_ } | Select-Object -First 1
    if (-not $iscc) { throw 'Inno Setup not found. Install it with: winget install -e --id JRSoftware.InnoSetup' }
}

$previousTarget = $env:CARGO_TARGET_DIR
$previousChannel = $env:ZED_RELEASE_CHANNEL
$buildRoot = if ($previousTarget) {
    $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($previousTarget)
} else { Join-Path (Split-Path $Repo -Parent) 'zepi-build' }
$build = Join-Path $buildRoot 'release-installer'
try {
    $env:CARGO_TARGET_DIR = $buildRoot
    $env:ZED_RELEASE_CHANNEL = 'stable'
    & python (Join-Path $Repo 'scripts\native.py') prepare
    if ($LASTEXITCODE -ne 0) { throw "native prepare failed with exit code $LASTEXITCODE" }
    & (Join-Path $Repo 'win-build.cmd') installer
    if ($LASTEXITCODE -ne 0) { throw "editor build failed with exit code $LASTEXITCODE" }
    $agent = Join-Path $build 'agent.exe'
    if (Test-Path -LiteralPath $agent -PathType Leaf) { Remove-Item -LiteralPath $agent -Force }
    & (Join-Path $Repo 'scripts\build-agent.cmd') $build
    if ($LASTEXITCODE -ne 0) { throw "agent build failed with exit code $LASTEXITCODE" }
} finally {
    $env:CARGO_TARGET_DIR = $previousTarget
    $env:ZED_RELEASE_CHANNEL = $previousChannel
}

function Copy-Tree([string]$From, [string]$To) {
    New-Item -ItemType Directory (Split-Path $To -Parent) -Force | Out-Null
    if (Test-Path $From -PathType Leaf) { Copy-Item $From $To -Force; return }
    robocopy $From $To /E /XJ /NFL /NDL /NJH /NJS /R:1 /W:1 | Out-Null
    if ($LASTEXITCODE -ge 8) { throw ('robocopy failed for ' + $From + ' (' + $LASTEXITCODE + ')') }
}

function New-Staging {
    $binaries = foreach ($name in @('zepi.exe', 'agent.exe')) {
        $source = Get-Item -LiteralPath (Join-Path $build $name)
        if (!$source.Length) { throw "Empty build output for $name" }
        Get-FileHash -LiteralPath $source.FullName
    }
    if (Test-Path $staging) { Remove-Item $staging -Recurse -Force }
    New-Item -ItemType Directory $staging -Force | Out-Null
    foreach ($binary in $binaries) {
        $target = Join-Path $staging (Split-Path $binary.Path -Leaf)
        Copy-Item -LiteralPath $binary.Path -Destination $target
        if ((Get-FileHash -LiteralPath $target).Hash -ne $binary.Hash) { throw "Staged binary differs: $target" }
    }
    foreach ($item in $fromRepo) { Copy-Tree (Join-Path $Repo $item) (Join-Path $staging $item) }
    Get-ChildItem (Join-Path $staging 'packages') -Recurse -Directory -Filter 'node_modules' | Remove-Item -Recurse -Force
    # Dev-only trees and bins replaced by agent.exe subcommands are not shipped.
    $pkg = Join-Path $staging 'packages'
    Remove-Item (Join-Path $pkg 'acp\adapter'), (Join-Path $pkg 'acp\test'), (Join-Path $pkg 'runtime\test'), (Join-Path $pkg 'tools'), (Join-Path $pkg 'runtime\bin\pi-settings.mjs'), (Join-Path $pkg 'runtime\bin\pi-extensions.mjs') -Recurse -Force -ErrorAction SilentlyContinue
    foreach ($item in $nativeFiles) { Copy-Tree (Join-Path $Repo "native\$item") (Join-Path $staging "native\$item") }
    New-Item -ItemType Directory (Join-Path $staging 'native') -Force | Out-Null
    Copy-Item (Join-Path $Repo 'native\*.json') (Join-Path $staging 'native') -Force
    foreach ($asset in @('pi\package.json', 'pi\CHANGELOG.md', 'pi\export-html', 'photon\photon_rs_bg.wasm', 'native\win32\prebuilds\win32-x64\win32-platform.node')) {
        Copy-Tree (Join-Path $build $asset) (Join-Path $staging $asset)
    }
    # pi logo shown for the bundled agent (read from disk by the UI)
    $icoDest = Join-Path $staging 'icons'; New-Item -ItemType Directory $icoDest -Force | Out-Null
    Copy-Item (Join-Path $Repo 'native\overlay\assets\icons\pi.svg') $icoDest -Force
    foreach ($item in $fromPayload) { Copy-Tree (Join-Path $Payload $item) (Join-Path $staging "deps\$item") }
    # Node and Python build leftovers add nothing to the install
    Get-ChildItem (Join-Path $staging 'deps\python') -Filter __pycache__ -Directory -Recurse -ErrorAction SilentlyContinue | Remove-Item -Recurse -Force
    $size = [int](((Get-ChildItem $staging -Recurse -Force -File | Measure-Object Length -Sum).Sum) / 1MB)
    Write-Host ('staged ' + $size + ' MB from ' + $Repo + ' + ' + $build + ' + ' + $Payload)
}

New-Staging
if (-not $Zip) {
    & $iscc ('/DAppVersion=' + $Version) (Join-Path $Repo 'installer\zepi.iss')
    if ($LASTEXITCODE -ne 0) { throw ('ISCC failed with exit code ' + $LASTEXITCODE) }
    $setup = Join-Path $dist ('zepi-' + $Version + '-setup.exe')
    if (-not (Test-Path $setup)) { throw ('installer not produced: ' + $setup) }
    Get-Item $setup | ForEach-Object { Write-Host ('built ' + $_.FullName + ' (' + [int]($_.Length / 1MB) + ' MB)') }
}
$zipPath = Join-Path $dist ('zepi-' + $Version + '-portable.zip')
Compress-Archive -Path (Join-Path $staging '*') -DestinationPath $zipPath -Force
Get-Item $zipPath | ForEach-Object { Write-Host ('built ' + $_.FullName + ' (' + [int]($_.Length / 1MB) + ' MB)') }
# staging is only packaging input: 1.4 GB of duplicates that ISCC already compressed
if (-not $KeepStaging -and (Test-Path $staging)) {
    Remove-Item $staging -Recurse -Force
    Write-Host 'staging removed'
}
