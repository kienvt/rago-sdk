#!/usr/bin/env bash
set -euo pipefail

MILESTONE="${1:-all}"

if ! command -v cargo >/dev/null 2>&1; then
  echo "ERROR: cargo is not installed. Run ./scripts/bootstrap_dev_env.sh first." >&2
  exit 1
fi

echo "=== Rago SDK Milestone Verification: ${MILESTONE} ==="

cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings

case "$MILESTONE" in
  m1|M1)
    cargo test -p rago-core -p rago-provider -p rago-macros -p rago-agent
    ;;
  m2|M2)
    cargo test -p rago-guardian -p rago-security -p rago-storage
    ;;
  m3|M3)
    cargo test -p rago-harness -p rago-mcp -p rago-skills
    ;;
  m4|M4)
    cargo test -p rago-team -p rago-workflow -p rago-knowledge
    ;;
  m5|M5)
    cargo test -p rago-gateway-sdk
    cargo test --manifest-path apps/rago-cli/Cargo.toml
    cargo test --manifest-path plugins-examples/rago-gateway-telegram/Cargo.toml
    cargo test --manifest-path plugins-examples/rago-gateway-zalo/Cargo.toml
    if cargo tree -p rago --no-default-features --features standard | grep -Eiq "ratatui|crossterm|teloxide|telegram|zalo|rago-enterprise|rago-gov-vn"; then
      echo "FAIL: Pure headless rago SDK must not depend on TUI, chat platform, or Enterprise/Gov crates!" >&2
      exit 1
    fi
    ;;
  m6|M6|all)
    ./.agents/plugins/rago-rust-engineering/skills/rust-workspace-architect/scripts/check_feature_matrix.sh
    cargo clippy --workspace --all-targets --all-features -- -D warnings
    cargo test --workspace --all-features
    cargo test --manifest-path apps/rago-cli/Cargo.toml
    cargo test --manifest-path plugins-examples/rago-gateway-telegram/Cargo.toml
    cargo test --manifest-path plugins-examples/rago-gateway-zalo/Cargo.toml
    ;;
  *)
    echo "Usage: $0 [m1|m2|m3|m4|m5|m6|all]" >&2
    exit 1
    ;;
esac

echo "=== Milestone ${MILESTONE} Verification PASSED ==="
