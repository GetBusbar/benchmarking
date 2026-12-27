#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Standalone Rust server from the official v1.115.1 source release.
set -euo pipefail
GW_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SRC="$GW_DIR/src"
COMMIT=e52bd401869cea105660e70d5232ea2a9219e33a # tag v1.115.1
sudo -n NEEDRESTART_MODE=l DEBIAN_FRONTEND=noninteractive apt-get install -y -q git build-essential pkg-config libssl-dev cmake
[ -d "$SRC/.git" ] || git clone --filter=blob:none --no-checkout https://github.com/BerriAI/litellm.git "$SRC"
git -C "$SRC" fetch --depth=1 origin tag v1.115.1
git -C "$SRC" checkout --detach "$COMMIT"
[ "$(git -C "$SRC" rev-parse HEAD)" = "$COMMIT" ]
# otb starts this pinned to the load generator's few cores; the compile may use every core, nothing is measured yet.
if command -v taskset >/dev/null; then taskset -cp "0-$(($(nproc --all) - 1))" $$ >/dev/null || true; fi
( cd "$SRC/litellm/rust" && cargo build --release --locked -p litellm-gateway --bin litellm-gateway )
python3 "$GW_DIR/../../lib/gateway_build_provenance.py" "$SRC" "$SRC/litellm/rust/target/release/litellm-gateway" "$GW_DIR/.build-provenance.json"
