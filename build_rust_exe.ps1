$ErrorActionPreference = "Stop"
Set-Location -Path $PSScriptRoot

$running = Get-Process -Name "bangla-voice-type*", "BanglaVoiceType*" -ErrorAction SilentlyContinue
if ($running) {
    Write-Host "Stopping running BanglaVoiceType process..." -ForegroundColor Yellow
    $running | Stop-Process -Force
    Start-Sleep -Seconds 1
}

$prevEncodedFlags = $env:CARGO_ENCODED_RUSTFLAGS
try {
    # Remap local user & workspace paths out of compiled release binary (unit separator handles spaces in paths)
    $sep = [string][char]0x1F
    $remapFlags = @()
    if (-not [string]::IsNullOrEmpty($prevEncodedFlags)) {
        $remapFlags += $prevEncodedFlags
    }
    $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } elseif ($env:USERPROFILE) { Join-Path $env:USERPROFILE ".cargo" } else { $null }
    if ($cargoHome) {
        $remapFlags += "--remap-path-prefix=$($cargoHome.TrimEnd('\'))=/cargo"
    }
    if ($env:USERPROFILE) {
        $remapFlags += "--remap-path-prefix=$($env:USERPROFILE.TrimEnd('\'))=/user"
    }
    $remapFlags += "--remap-path-prefix=$($PSScriptRoot.TrimEnd('\'))=/app"
    $env:CARGO_ENCODED_RUSTFLAGS = $remapFlags -join $sep

    Write-Host "Building Rust + Tauri v2 release (with path remapping)..." -ForegroundColor Cyan
    npx tauri build --no-bundle
    if ($LASTEXITCODE -ne 0) {
        throw "Tauri build failed with exit code $LASTEXITCODE"
    }
} finally {
    $env:CARGO_ENCODED_RUSTFLAGS = $prevEncodedFlags
}

$exePath = Join-Path $PSScriptRoot "src-tauri\target\release\bangla-voice-type.exe"
$distDir = Join-Path $PSScriptRoot "dist"
New-Item -ItemType Directory -Force -Path $distDir | Out-Null
$outExe = Join-Path $distDir "BanglaVoiceType-Rust.exe"

if (Test-Path $exePath) {
    Copy-Item $exePath $outExe -Force
    $sizeMB = [math]::Round((Get-Item $outExe).Length / 1MB, 2)
    Write-Host "Standalone Rust EXE ready: $outExe ($sizeMB MB)" -ForegroundColor Green
} else {
    throw "Expected binary not found at $exePath"
}
