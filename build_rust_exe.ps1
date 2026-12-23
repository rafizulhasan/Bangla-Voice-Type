$ErrorActionPreference = "Stop"
Set-Location -Path $PSScriptRoot

$running = Get-Process -Name "bangla-voice-type*", "BanglaVoiceType*" -ErrorAction SilentlyContinue
if ($running) {
    Write-Host "Stopping running BanglaVoiceType process..." -ForegroundColor Yellow
    $running | Stop-Process -Force
    Start-Sleep -Seconds 1
}

Write-Host "Building Rust + Tauri v2 release..." -ForegroundColor Cyan
npx tauri build --no-bundle
if ($LASTEXITCODE -ne 0) {
    throw "Tauri build failed with exit code $LASTEXITCODE"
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
