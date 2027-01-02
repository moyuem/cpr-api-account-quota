param(
    [string]$Target = "x86_64-unknown-linux-gnu",
    [string]$CprRev = "3ba32a0be4d941e073207a4a6a8064304f83c9de",
    [string]$RustToolchain = "1.99.1"
)

$ErrorActionPreference = "Stop"
$RootDir = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
Set-Location $RootDir

Write-Host "==> Checking prerequisites (cargo, cargo-zigbuild, pnpm)" -ForegroundColor Cyan
foreach ($cmd in @("cargo", "pnpm")) {
    if (-not (Get-Command $cmd -ErrorAction SilentlyContinue)) {
        throw "Missing required command '$cmd'. Please run scripts/package.sh inside Linux/WSL2/Docker or use GitHub Actions (.github/workflows/build-package.yml)."
    }
}

$UseZigbuild = $null -ne (Get-Command cargo-zigbuild -ErrorAction SilentlyContinue)
if (-not $UseZigbuild) {
    throw "On Windows, cross-compiling for '$Target' requires 'cargo-zigbuild' + 'zig' (or run scripts/package.sh inside WSL2/Docker/GitHub Actions)."
}

# 锁文件必须随源码提交，构建一律使用 --locked / --frozen-lockfile，保证可复现
foreach ($Lock in @("backend/Cargo.lock", "frontend/pnpm-lock.yaml")) {
    if (-not (Test-Path $Lock)) { throw "Missing lockfile '$Lock'; commit it before packaging." }
}
$LockArgs = @("--locked")

Write-Host "==> [1/5] Running Rust fmt, clippy, and tests" -ForegroundColor Cyan
cargo "+$RustToolchain" fmt --manifest-path backend/Cargo.toml --check
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$env:RUST_MIN_STACK = "16777216"
cargo "+$RustToolchain" clippy --manifest-path backend/Cargo.toml --all-targets --all-features @LockArgs -- -D warnings
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

cargo "+$RustToolchain" test --manifest-path backend/Cargo.toml @LockArgs
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "==> [2/5] Building Vue frontend" -ForegroundColor Cyan
pnpm --dir frontend install --frozen-lockfile
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

pnpm --dir frontend build
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$IndexHtml = Get-Content "frontend/dist/index.html" -Raw
if ($IndexHtml -match 'type=["'']module["'']|rel=["'']modulepreload["'']') {
    throw "frontend/dist/index.html contains forbidden module script or modulepreload"
}

Write-Host "==> [3/5] Ensuring cpr-plugin CLI at rev $CprRev" -ForegroundColor Cyan
$ToolsDir = Join-Path $RootDir ".tools"
$PluginCli = Join-Path $ToolsDir "bin\cpr-plugin.exe"
$PluginCliRevFile = Join-Path $ToolsDir "cpr-plugin.rev"
$InstalledRev = if (Test-Path $PluginCliRevFile) { (Get-Content $PluginCliRevFile -Raw).Trim() } else { "" }
if (-not (Test-Path $PluginCli) -or $InstalledRev -ne $CprRev) {
    cargo "+$RustToolchain" install --locked --force `
        --git https://github.com/zyycn/codex-proxy-rs.git `
        --rev $CprRev `
        codex-proxy-plugin-cli `
        --root $ToolsDir
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    New-Item -ItemType Directory -Force -Path $ToolsDir | Out-Null
    Set-Content -Path $PluginCliRevFile -Value $CprRev -NoNewline
}

Write-Host "==> [4/5] Cross-building release binary for $Target via cargo-zigbuild" -ForegroundColor Cyan
cargo "+$RustToolchain" zigbuild --release @LockArgs --target $Target --manifest-path backend/Cargo.toml
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "==> [5/5] Packaging plugin archive" -ForegroundColor Cyan
New-Item -ItemType Directory -Force -Path "dist" | Out-Null
& $PluginCli package `
    --manifest plugin.json `
    --binary "backend/target/$Target/release/cpr-api-account-quota" `
    --target $Target `
    --resource-map web=frontend/dist `
    --output-dir dist
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Get-ChildItem dist | Format-Table Name, Length
