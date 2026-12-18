#!/usr/bin/env bash
set -euo pipefail

echo "=== Rago SDK (Rust) — Dev Environment Bootstrap ==="

if ! command -v rustup >/dev/null 2>&1; then
  echo "[1/4] Installing rustup + stable Rust toolchain..."
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable
  # shellcheck disable=SC1091
  source "$HOME/.cargo/env"
else
  echo "[1/4] rustup already installed: $(rustup --version)"
fi

echo "[2/4] Ensuring rustfmt and clippy components are installed..."
rustup component add rustfmt clippy

echo "[3/4] Installing recommended Cargo tools for Rago SDK (cargo-nextest, cargo-hack, cargo-deny)..."
if command -v cargo >/dev/null 2>&1; then
  cargo install cargo-nextest --locked || true
  cargo install cargo-hack --locked || true
  cargo install cargo-deny --locked || true
fi

echo "[4/4] Verifying toolchain..."
rustc --version
cargo --version
cargo clippy --version
cargo fmt --version

echo ""
echo "Optional: To enable live docs.rs MCP lookup in Antigravity, run:"
echo "  cargo install docsrs-mcp && agy mcp add rust-docs \"\$HOME/.cargo/bin/docsrs-mcp\""
echo "=== Done ==="
