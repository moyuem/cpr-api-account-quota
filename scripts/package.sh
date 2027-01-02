#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

CPR_REV="${CPR_REV:-3ba32a0be4d941e073207a4a6a8064304f83c9de}"
RUST_TOOLCHAIN="${RUST_TOOLCHAIN:-1.99.1}"
TARGET="${TARGET:-x86_64-unknown-linux-gnu}"
BIN_NAME="cpr-api-account-quota"
PLUGIN_CLI="${PLUGIN_CLI:-$ROOT_DIR/.tools/bin/cpr-plugin}"
PLUGIN_CLI_REV_FILE="$ROOT_DIR/.tools/cpr-plugin.rev"
# 锁文件必须随源码提交，构建一律使用 --locked / --frozen-lockfile，保证可复现
for lock in backend/Cargo.lock frontend/pnpm-lock.yaml; do
  if [[ ! -f "$lock" ]]; then
    echo "ERROR: missing lockfile $lock; commit it before packaging" >&2
    exit 1
  fi
done
LOCK_FLAG="--locked"

echo "==> [1/6] Checking Rust formatting, clippy, and unit/session tests"
cargo "+$RUST_TOOLCHAIN" fmt --manifest-path backend/Cargo.toml --check
RUST_MIN_STACK=16777216 cargo "+$RUST_TOOLCHAIN" clippy --manifest-path backend/Cargo.toml --all-targets --all-features $LOCK_FLAG -- -D warnings
RUST_MIN_STACK=16777216 cargo "+$RUST_TOOLCHAIN" test --manifest-path backend/Cargo.toml $LOCK_FLAG

echo "==> [2/6] Building Vue management frontend"
pnpm --dir frontend install --frozen-lockfile
pnpm --dir frontend build

echo "==> [3/6] Verifying CPR iframe HTML & asset size contract"
if grep -qiE 'type=["'\'']module["'\'']|rel=["'\'']modulepreload["'\'']' frontend/dist/index.html; then
  echo "ERROR: frontend/dist/index.html contains forbidden module script or modulepreload" >&2
  exit 1
fi
for asset in frontend/dist/index.html frontend/dist/assets/app.js frontend/dist/assets/app.css; do
  if [[ ! -f "$asset" ]]; then
    echo "ERROR: expected frontend build asset missing: $asset" >&2
    exit 1
  fi
  size=$(wc -c < "$asset")
  if (( size > 1048576 )); then
    echo "ERROR: $asset exceeds CPR 1 MiB single-asset limit ($size bytes)" >&2
    exit 1
  fi
done

echo "==> [4/6] Ensuring cpr-plugin CLI at rev $CPR_REV"
INSTALLED_REV=""
if [[ -f "$PLUGIN_CLI_REV_FILE" ]]; then
  INSTALLED_REV="$(tr -d '[:space:]' < "$PLUGIN_CLI_REV_FILE")"
fi
if [[ ! -x "$PLUGIN_CLI" || "$INSTALLED_REV" != "$CPR_REV" ]]; then
  cargo "+$RUST_TOOLCHAIN" install --locked --force \
    --git https://github.com/zyycn/codex-proxy-rs.git \
    --rev "$CPR_REV" \
    codex-proxy-plugin-cli \
    --root "$ROOT_DIR/.tools"
  mkdir -p "$ROOT_DIR/.tools"
  printf '%s\n' "$CPR_REV" > "$PLUGIN_CLI_REV_FILE"
fi

echo "==> [5/6] Building release binary for $TARGET"
cargo "+$RUST_TOOLCHAIN" build --release $LOCK_FLAG --target "$TARGET" --manifest-path backend/Cargo.toml

BIN_PATH="backend/target/$TARGET/release/$BIN_NAME"
if command -v file >/dev/null 2>&1; then
  file "$BIN_PATH"
fi

echo "==> [6/6] Packaging plugin archive"
mkdir -p dist
"$PLUGIN_CLI" package \
  --manifest plugin.json \
  --binary "$BIN_PATH" \
  --target "$TARGET" \
  --resource-map web=frontend/dist \
  --output-dir dist

echo "==> Done. Artifacts in dist/:"
ls -lh dist/
if ls dist/*.sha256 >/dev/null 2>&1; then
  cat dist/*.sha256
fi
