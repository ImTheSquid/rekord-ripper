<#
.SYNOPSIS
    Builds Rekord Ripper for Windows (x86_64 or aarch64) and optionally
    packages a Velopack installer, portable ZIP, and delta release feed.
#>
param(
    [string]$Target = "x86_64-pc-windows-msvc",
    [switch]$PackVelopack,
    [string]$Version = "2.6.2",
    [string]$SignParams = ""
)

$ErrorActionPreference = "Stop"
$Root = Resolve-Path (Join-Path $PSScriptRoot "..")
$Stage = Join-Path $Root "target\windows\$Target\stage"
$Releases = Join-Path $Root "target\windows\$Target\releases"

Write-Host "==> Building rekord-ripper CLI ($Target)"
cargo build --manifest-path (Join-Path $Root "Cargo.toml") --release --target $Target --bin rekord-ripper
if ($LASTEXITCODE -ne 0) { throw "CLI release build failed ($LASTEXITCODE)" }

Write-Host "==> Building RekordRipper GUI ($Target)"
cargo build --manifest-path (Join-Path $Root "windows\app\Cargo.toml") --release --target $Target --bin RekordRipper
if ($LASTEXITCODE -ne 0) { throw "GUI release build failed ($LASTEXITCODE)" }

if (Test-Path $Stage) { Remove-Item -Recurse -Force $Stage }
New-Item -ItemType Directory -Force -Path $Stage | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $Stage "helpers") | Out-Null

$GuiOut = Join-Path $Root "windows\app\target\$Target\release"
$CliOut = Join-Path $Root "target\$Target\release"

# Copy GUI executable + self-contained Windows App Runtime + onnxruntime.dll
Copy-Item (Join-Path $GuiOut "RekordRipper.exe") $Stage
Get-ChildItem $GuiOut -Filter "*.dll" | ForEach-Object { Copy-Item $_.FullName $Stage }
Get-ChildItem $GuiOut -Filter "*.pri" | ForEach-Object { Copy-Item $_.FullName $Stage }
Get-ChildItem $GuiOut -Filter "*.winmd" | ForEach-Object { Copy-Item $_.FullName $Stage }
Get-ChildItem $GuiOut -Directory | Where-Object {
    $_.Name -notin @("build", "deps", "examples", "incremental")
} | ForEach-Object {
    Copy-Item -Recurse $_.FullName (Join-Path $Stage $_.Name)
}

# Copy CLI helper used by Discovery workers
Copy-Item (Join-Path $CliOut "rekord-ripper.exe") (Join-Path $Stage "helpers\rekord-ripper.exe")
if (Test-Path (Join-Path $CliOut "onnxruntime.dll")) {
    Copy-Item (Join-Path $CliOut "onnxruntime.dll") (Join-Path $Stage "helpers\onnxruntime.dll")
}
$Notices = Join-Path $Root "THIRD_PARTY_NOTICES.md"
if (Test-Path $Notices) {
    Copy-Item $Notices $Stage
}

Write-Host "==> Staged self-contained bundle at $Stage"

if ($PackVelopack) {
    if (Test-Path $Releases) { Remove-Item -Recurse -Force $Releases }
    New-Item -ItemType Directory -Force -Path $Releases | Out-Null
    Write-Host "==> Packing Velopack release v$Version ($Target)"
    $vpkArgs = @(
        "pack",
        "--packId", "RekordRipper",
        "--packVersion", $Version,
        "--packDir", $Stage,
        "--mainExe", "RekordRipper.exe",
        "--icon", (Join-Path $Root "windows\app\resources\AppIcon.ico"),
        "--packTitle", "Rekord Ripper",
        "--packAuthors", "Alluja LLC",
        "--outputDir", $Releases
    )
    if ($Target -like "aarch64-*") {
        $vpkArgs += @("--runtime", "win-arm64")
    } else {
        $vpkArgs += @("--runtime", "win-x64")
    }
    if (-not [string]::IsNullOrWhiteSpace($SignParams)) {
        $vpkArgs += @("--signParams", $SignParams)
    }
    & vpk @vpkArgs
    if ($LASTEXITCODE -ne 0) { throw "vpk pack failed ($LASTEXITCODE)" }
    Write-Host "==> Velopack artifacts ready at $Releases"
    Get-ChildItem $Releases | Select-Object Name, Length | Format-Table -AutoSize
}
