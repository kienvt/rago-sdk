#!/usr/bin/env bash
set -euo pipefail

if ! command -v cargo >/dev/null 2>&1; then
  echo "ERROR: cargo not found. Run ./scripts/bootstrap_dev_env.sh first." >&2
  exit 1
fi

echo "=== [1/5] cargo fmt --all --check ==="
cargo fmt --all --check

echo "=== [2/5] cargo clippy --workspace --all-targets ==="
cargo clippy --workspace --all-targets -- -D warnings

if [ -f "crates/rago/Cargo.toml" ]; then
  echo "=== [3/5] Check profile: standard (and verify zero TUI/Enterprise/Gov-VN/Server/Docker/ONNX leak) ==="
  cargo check -p rago --no-default-features --features standard
  if cargo tree -p rago --no-default-features --features standard | grep -Eq "(^|[[:space:]])(ratatui|crossterm|rago-enterprise|rago-gov-vn|rago-server|bollard|ort|ort-sys) v"; then
    echo "FAIL: standard headless SDK profile unexpectedly links TUI, Server, Docker, ONNX, or Enterprise/Gov-VN crates!" >&2
    exit 1
  fi

  echo "=== [4/5] Check profile: enterprise ==="
  cargo check -p rago --no-default-features --features enterprise

  echo "=== [5/5] Check profile: gov-vn ==="
  cargo check -p rago --no-default-features --features gov-vn
else
  echo "Note: crates/rago/Cargo.toml not yet created; running workspace check only."
  cargo check --workspace --all-targets
fi

echo "=== Feature Matrix Verification PASSED ==="
