#!/usr/bin/env bash
set -euo pipefail

OUTPUT_DIR="${OUTPUT_DIR:-outputs}"
mkdir -p "$OUTPUT_DIR"

export CARGO_TERM_COLOR="${CARGO_TERM_COLOR:-always}"
export RUST_BACKTRACE="${RUST_BACKTRACE:-1}"
export CARGO_INCREMENTAL=0
export CARGO_PROFILE_DEV_DEBUG=0

if [[ "$(uname -s)" == "Linux" ]] && command -v ld.lld >/dev/null 2>&1; then
  # Preserve flags from .cargo/config.toml because RUSTFLAGS overrides target rustflags.
  export RUSTFLAGS="-C symbol-mangling-version=v0 --cfg tokio_unstable -C link-arg=-fuse-ld=lld ${RUSTFLAGS:-}"
fi

{
  echo "==> Rust toolchain"
  rustc --version
  cargo --version

  echo "==> Testing frappe_studio_core (engine + MCP)"
  cargo test --locked -p frappe_studio_core

  echo "==> Testing frappe_studio (GPUI panel + dashboard)"
  cargo test --locked -p frappe_studio --lib

  echo "==> Testing github_issues_panel"
  cargo test --locked -p github_issues_panel --lib

  echo "==> Testing default settings"
  cargo test --locked -p settings --lib default_settings

  echo "==> Checking agent_servers and onboarding"
  cargo check --locked -p agent_servers -p onboarding
} 2>&1 | tee "$OUTPUT_DIR/test.log"
