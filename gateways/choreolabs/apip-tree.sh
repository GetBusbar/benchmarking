#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (C) 2026 Busbar Inc and contributors
#
# Start the controller and the runtime from their unpacked official images (build.sh) as ONE process
# tree under tini (apip-gateway.sh), which is the root the harness matches, pins, measures and signals. Each image runs its
# own entrypoint with its own ENV and WORKDIR, as `docker run` would, plus the environment the harness
# hands this gateway (env). Exits when either half exits, taking the other with it.
set -euo pipefail

GW_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BASE="${APIP_ROOTFS_BASE:-/var/lib/otb-rootfs/$(basename "$GW_DIR")}"
CHROOT="$BASE/chroot"
[ -x "$CHROOT" ] || { echo "apip-gateway: $BASE not prepared; build.sh has not run" >&2; exit 1; }

# Every process running inside one of our unpacked trees, found by its root directory rather than by
# name or parentage, so nothing reparented away from this script escapes it.
in_trees() {
  local p r
  for p in /proc/[0-9]*; do
    r="$(readlink "$p/root" 2>/dev/null)" || continue
    case "$r" in "$BASE/controller" | "$BASE/runtime") echo "${p#/proc/}" ;; esac
  done
}

# The harness escalates to SIGKILL two seconds after SIGTERM, and a SIGKILL here cannot be passed on.
# So the stop is bounded: SIGTERM both halves (the runtime's entrypoint then stops its router, policy
# engine and executor), give them one second, then SIGKILL whatever is still inside the trees.
stop() {
  kill -TERM ${RUNTIME:-} ${CONTROLLER:-} 2>/dev/null || true
  for _ in 1 2 3 4 5 6 7 8 9 10; do
    [ -z "$(in_trees)" ] && break
    sleep 0.1
  done
  local left
  left="$(in_trees)"
  [ -z "$left" ] || kill -KILL $left 2>/dev/null || true
  wait 2>/dev/null || true
  exit "${1:-0}"
}
trap stop TERM INT

# A previous attempt the harness had to SIGKILL may have left its children holding the ports.
left="$(in_trees)"
[ -z "$left" ] || kill -KILL $left 2>/dev/null || true

# The rendered config and artifacts, delivered as the documented immutable-gateway layout.
# /bench itself belongs to the bench user (build.sh); its contents are replaced on every launch.
find "$BASE/controller/bench" "$BASE/runtime/bench" -mindepth 1 -delete
mkdir -p "$BASE/controller/bench/artifacts"
cp "$GW_DIR/config.gen.toml" "$BASE/controller/bench/config.toml"
cp "$GW_DIR/config.gen.toml" "$BASE/runtime/bench/config.toml"
cp "$GW_DIR"/artifact-*.gen.yaml "$BASE/controller/bench/artifacts/"

# Image ENV first; anything already set here wins, as `docker run -e` wins over image ENV. PATH is the
# exception a container also makes: the image's, never the host's.
start() { # start <rootfs> <command...>
  local root="$1" wd kv k envs=()
  shift
  wd="$(cat "$root.workdir")"
  wd="${wd:-/}"
  while IFS= read -r kv; do
    k="${kv%%=*}"
    if [ "$k" = PATH ] || [ -z "${!k+x}" ]; then envs+=("$kv"); fi
  done <"$root.env"
  env "${envs[@]}" HOME=/home/wso2 "$CHROOT" "$root" /bin/sh -c 'cd "$0" && exec "$@"' "$wd" "$@" &
}

start "$BASE/controller" /app/controller -config /bench/config.toml
CONTROLLER=$!
start "$BASE/runtime" /usr/bin/tini -- /usr/local/bin/docker-entrypoint.sh --pol.config /bench/config.toml
RUNTIME=$!

set +e
wait -n "$CONTROLLER" "$RUNTIME"
stop $?
