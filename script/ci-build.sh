#!/usr/bin/env bash
set -euo pipefail

OUTPUT_DIR="${OUTPUT_DIR:-outputs}"
mkdir -p "$OUTPUT_DIR/bin"

export CARGO_TERM_COLOR="${CARGO_TERM_COLOR:-always}"
export CARGO_INCREMENTAL=0
export CARGO_PROFILE_RELEASE_LTO=off
export CARGO_PROFILE_RELEASE_DEBUG=0
export CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
export CARGO_PROFILE_RELEASE_STRIP=symbols

if [[ "$(uname -s)" == "Linux" ]] && command -v ld.lld >/dev/null 2>&1; then
  # Preserve flags from .cargo/config.toml because RUSTFLAGS overrides target rustflags.
  export RUSTFLAGS="-C symbol-mangling-version=v0 --cfg tokio_unstable -C link-arg=-fuse-ld=lld ${RUSTFLAGS:-}"
fi

{
  echo "==> Rust toolchain"
  rustc --version
  cargo --version

  echo "==> Building benchpress, cli, and frappe-studio-mcp (release)"
  cargo build --release --locked \
    -p zed --bin benchpress \
    -p cli --bin cli \
    -p frappe_studio_core --bin frappe-studio-mcp

  cp target/release/benchpress "$OUTPUT_DIR/bin/benchpress"
  cp target/release/cli "$OUTPUT_DIR/bin/cli"
  cp target/release/frappe-studio-mcp "$OUTPUT_DIR/bin/frappe-studio-mcp"

  # Remove large linked executables so rust-cache only archives reusable deps/rlibs.
  rm -f target/release/benchpress target/release/cli target/release/frappe-studio-mcp

  echo "==> Built artifacts"
  ls -lh "$OUTPUT_DIR/bin/benchpress" "$OUTPUT_DIR/bin/cli" "$OUTPUT_DIR/bin/frappe-studio-mcp"
  (
    cd "$OUTPUT_DIR/bin"
    sha256sum benchpress cli frappe-studio-mcp > ../checksums.txt
  )
  cat "$OUTPUT_DIR/checksums.txt"
} 2>&1 | tee "$OUTPUT_DIR/build.log"
