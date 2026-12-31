#!/usr/bin/env bash
set -euo pipefail

# Free disk space only when available root space is below 40 GB.
avail_gb=$(df -BG --output=avail / | tail -n 1 | tr -dc '0-9')
if [[ -n "$avail_gb" && "$avail_gb" -lt 40 ]]; then
  echo "==> Low disk space (${avail_gb}G available); removing large unused SDKs"
  sudo rm -rf /usr/share/dotnet /opt/ghc /usr/local/lib/android /opt/hostedtoolcache/CodeQL /usr/share/swift
else
  echo "==> Disk space OK (${avail_gb}G available); skipping SDK cleanup"
fi

# Install only the native headers/tools needed to build and link Benchpress on Ubuntu 24.04.
export DEBIAN_FRONTEND=noninteractive
export NEEDRESTART_MODE=l

deps=(
  libasound2-dev
  libfontconfig-dev
  libgit2-dev
  libglib2.0-dev
  libssl-dev
  libva-dev
  libvulkan1
  libwayland-dev
  libx11-xcb-dev
  libxkbcommon-x11-dev
  libzstd-dev
  libsqlite3-dev
  clang
  lld
  libstdc++-14-dev
)

sudo apt-get update -qq
sudo apt-get install -y --no-install-recommends "${deps[@]}"

# Restore deterministic file mtimes from git history so Cargo's mtime-based
# fingerprint matches cached workspace crate artifacts across CI runners.
python3 - <<'PY'
import os
import subprocess

BASE_EPOCH = 1577836800  # 2020-01-01T00:00:00Z

tracked = subprocess.check_output(
    ["git", "-c", "core.quotepath=false", "ls-files", "-z"]
).split(b"\0")

mtimes = {}
for raw_path in tracked:
    if raw_path:
        mtimes[raw_path.decode("utf-8", "surrogateescape")] = BASE_EPOCH

log = subprocess.check_output(
    ["git", "-c", "core.quotepath=false", "log", "--pretty=format:COMMIT:%ct", "--name-only", "-z"]
)
seen = set()
current_ts = None
for token in log.split(b"\0"):
    if not token:
        continue
    text = token.decode("utf-8", "surrogateescape")
    if text.startswith("COMMIT:") or "\nCOMMIT:" in text:
        for part in text.splitlines():
            if part.startswith("COMMIT:"):
                current_ts = int(part[7:])
            elif part and current_ts is not None and part not in seen:
                seen.add(part)
                if part in mtimes:
                    mtimes[part] = current_ts
    elif current_ts is not None and text not in seen:
        seen.add(text)
        if text in mtimes:
            mtimes[text] = current_ts

updated = 0
for path, ts in mtimes.items():
    if os.path.isfile(path) and not os.path.islink(path):
        os.utime(path, (ts, ts))
        updated += 1

print(f"==> Restored deterministic mtimes for {updated} tracked files ({len(seen)} from git log)")
PY
