<#
.SYNOPSIS
    Package the Voice Assistant Rust native host into a single-directory portable Windows bundle.
.DESCRIPTION
    Assembles voice-assistant.exe, va-cli.exe, sherpa-onnx-c-api.dll, onnxruntime.dll,
    configs/execute.json, plugins/, and required runtime models into a clean portable directory.
#>
[CmdletBinding()]
param(
    [string]$OutDir = (Join-Path $PSScriptRoot "..\dist\voice-assistant-portable"),
    [switch]$CopyModels,
    [switch]$SkipBuild
)

$ErrorActionPreference = "Stop"

$RustRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$RepoRoot = (Resolve-Path (Join-Path $RustRoot "..")).Path

if (-not $SkipBuild) {
    Write-Host "[1/5] Building release binaries (offline)..."
    Push-Location $RustRoot
    try {
        & cargo build --release --workspace --offline
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --release failed with exit code $LASTEXITCODE"
        }
    } finally {
        Pop-Location
    }
}

Write-Host "[2/5] Preparing output directory: $OutDir"
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $OutDir "configs") | Out-Null

$ReleaseDir = Join-Path $RustRoot "target\release"
$VendorLib = Join-Path $RustRoot "vendor\sherpa-onnx\lib"

Write-Host "[3/5] Copying binaries, DLLs, and config..."
Copy-Item -Force (Join-Path $ReleaseDir "voice-assistant.exe") $OutDir
Copy-Item -Force (Join-Path $ReleaseDir "va-cli.exe") $OutDir
Copy-Item -Force (Join-Path $VendorLib "sherpa-onnx-c-api.dll") $OutDir
Copy-Item -Force (Join-Path $VendorLib "onnxruntime.dll") $OutDir
Copy-Item -Force (Join-Path $RepoRoot "configs\execute.json") (Join-Path $OutDir "configs\execute.json")

Write-Host "[4/5] Copying declarative plugins..."
$DestPlugins = Join-Path $OutDir "plugins"
if (Test-Path $DestPlugins) {
    Remove-Item -Recurse -Force $DestPlugins
}
Copy-Item -Recurse -Force (Join-Path $RepoRoot "plugins") $DestPlugins
# Remove Python bytecode caches from portable Rust bundle
Get-ChildItem -Path $DestPlugins -Recurse -Directory -Filter "__pycache__" -ErrorAction SilentlyContinue |
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue

Write-Host "[5/5] Staging offline runtime models..."
$DestModel = Join-Path $OutDir "model"
$RequiredModels = @(
    "streaming-zipformer-bilingual-zh-en",
    "kws-zh-en-3m",
    "vad"
)

if ($CopyModels) {
    New-Item -ItemType Directory -Force -Path $DestModel | Out-Null
    foreach ($sub in $RequiredModels) {
        $src = Join-Path $RepoRoot "model\$sub"
        if (Test-Path $src) {
            $dst = Join-Path $DestModel $sub
            if (Test-Path $dst) {
                Remove-Item -Recurse -Force $dst
            }
            Copy-Item -Recurse -Force $src $dst
        }
    }
} else {
    New-Item -ItemType Directory -Force -Path $DestModel | Out-Null
    foreach ($sub in $RequiredModels) {
        $src = Join-Path $RepoRoot "model\$sub"
        $dst = Join-Path $DestModel $sub
        if ((Test-Path $src) -and -not (Test-Path $dst)) {
            New-Item -ItemType Junction -Path $dst -Target $src | Out-Null
        }
    }
}

$totalBytes = (Get-ChildItem -Path $OutDir -File | Measure-Object -Property Length -Sum).Sum
Write-Host ""
Write-Host "Portable bundle ready at: $OutDir"
Write-Host ("Top-level binary+DLL footprint: {0:N2} MB" -f ($totalBytes / 1MB))
Get-ChildItem -Path $OutDir -File | Select-Object Name, @{N='MB';E={[math]::Round($_.Length/1MB,2)}} | Format-Table -AutoSize

$packagedExe = Join-Path $OutDir "voice-assistant.exe"
$icaclsOut = (& icacls $packagedExe 2>$null | Out-String)
if ($icaclsOut -match "Low Mandatory Level") {
    Write-Warning (
        "Packaged executable '$packagedExe' inherited a Windows 'Low Mandatory Level' label " +
        "(common inside sandboxed workspaces). Running it directly will downgrade child apps " +
        "such as Steam to Low Integrity and trigger Steam's registry-not-writable error. " +
        "Package to a normal directory via -OutDir (e.g. D:\Apps\voice-assistant-portable) " +
        "or restore Medium integrity on the copied executable."
    )
}
