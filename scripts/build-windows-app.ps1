<#
.SYNOPSIS
    Builds Rekord Ripper for Windows (x86_64 or aarch64) and optionally
    packages a Velopack installer, portable ZIP, and delta release feed.
#>
param(
    [string]$Target = "x86_64-pc-windows-msvc",
    [switch]$PackVelopack,
    [string]$Version = "",
    [string]$Channel = "",
    [string]$ReleaseNotesFile = "",
    [switch]$DeltaFromGitHub,
    [string]$RepoUrl = "https://github.com/Alluja-LLC/rekord-ripper",
    [string]$GitHubToken = "",
    [string]$SignParams = ""
)

$ErrorActionPreference = "Stop"
$Root = Resolve-Path (Join-Path $PSScriptRoot "..")
$Stage = Join-Path $Root "target\windows\$Target\stage"
$Releases = Join-Path $Root "target\windows\$Target\releases"

if ([string]::IsNullOrWhiteSpace($Version)) {
    $CargoToml = Get-Content (Join-Path $Root "windows\app\Cargo.toml") -Raw
    if ($CargoToml -match '(?m)^version\s*=\s*"([^"]+)"') {
        $Version = $Matches[1]
    } else {
        throw "Could not determine version from windows/app/Cargo.toml"
    }
}

$Runtime = if ($Target -like "aarch64-*") { "win-arm64" } else { "win-x64" }
if ([string]::IsNullOrWhiteSpace($Channel)) {
    $Channel = $Runtime
}

$TargetDir = if (-not [string]::IsNullOrWhiteSpace($env:CARGO_TARGET_DIR)) {
    $env:CARGO_TARGET_DIR
} else {
    Join-Path $Root "target"
}
$env:CARGO_TARGET_DIR = $TargetDir

Write-Host "==> Building rekord-ripper CLI ($Target)"
cargo build --manifest-path (Join-Path $Root "Cargo.toml") --release --target $Target --bin rekord-ripper
if ($LASTEXITCODE -ne 0) { throw "CLI release build failed ($LASTEXITCODE)" }

Write-Host "==> Building RekordRipper GUI ($Target)"
cargo build --manifest-path (Join-Path $Root "windows\app\Cargo.toml") --release --target $Target --bin RekordRipper
if ($LASTEXITCODE -ne 0) { throw "GUI release build failed ($LASTEXITCODE)" }

if (Test-Path $Stage) { Remove-Item -Recurse -Force $Stage }
New-Item -ItemType Directory -Force -Path $Stage | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $Stage "helpers") | Out-Null

$GuiOut = Join-Path $TargetDir "$Target\release"
$CliOut = Join-Path $TargetDir "$Target\release"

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

    if ($DeltaFromGitHub) {
        Write-Host "==> Downloading previous GitHub release for delta generation (channel $Channel)"
        $dlArgs = @(
            "download", "github",
            "--repoUrl", $RepoUrl,
            "--channel", $Channel,
            "--outputDir", $Releases
        )
        if (-not [string]::IsNullOrWhiteSpace($GitHubToken)) {
            $dlArgs += @("--token", $GitHubToken)
        }
        $prevEap = $ErrorActionPreference
        $ErrorActionPreference = "Continue"
        & vpk @dlArgs
        $dlExit = $LASTEXITCODE
        $ErrorActionPreference = $prevEap
        if ($dlExit -ne 0) {
            Write-Host "    No prior GitHub release found for channel $Channel (building full package only)."
        }
    }

    Write-Host "==> Packing Velopack release v$Version ($Target, channel $Channel)"
    $vpkArgs = @(
        "pack",
        "--packId", "RekordRipper",
        "--packVersion", $Version,
        "--packDir", $Stage,
        "--mainExe", "RekordRipper.exe",
        "--icon", (Join-Path $Root "windows\app\resources\AppIcon.ico"),
        "--packTitle", "Rekord Ripper",
        "--packAuthors", "Alluja LLC",
        "--channel", $Channel,
        "--runtime", $Runtime,
        "--outputDir", $Releases
    )
    if (-not [string]::IsNullOrWhiteSpace($ReleaseNotesFile) -and (Test-Path $ReleaseNotesFile)) {
        $vpkArgs += @("--releaseNotes", (Resolve-Path $ReleaseNotesFile).Path)
    }
    if (-not [string]::IsNullOrWhiteSpace($SignParams)) {
        $vpkArgs += @("--signParams", $SignParams)
    }
    & vpk @vpkArgs
    if ($LASTEXITCODE -ne 0) { throw "vpk pack failed ($LASTEXITCODE)" }
    Write-Host "==> Velopack artifacts ready at $Releases"
    Get-ChildItem $Releases | Select-Object Name, Length | Format-Table -AutoSize
}
