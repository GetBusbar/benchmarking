#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (C) 2026 Busbar Inc and contributors
#
# Unpack this gateway's two official images, once, before the first launch.
#
# The project ships its gateway as TWO images that run side by side: a controller (the xDS control
# plane) and a runtime (Envoy, its policy engine and a Python policy executor). It publishes no
# single-container build, and the harness measures one process tree per gateway. So this pulls both
# official images by digest and unpacks their filesystems, unchanged, and apip-gateway.sh starts the
# image's own entrypoints inside them as ONE process tree on the pinned cores. Nothing is rebuilt and
# no binary is ours; memory and CPU are measured across controller, router, policy engine and
# executor together, as a container would be.
#
# Run by the engine as the launch spec's pre-launch step: pulling and unpacking must never overlap a
# measurement window.
set -euo pipefail

GW_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# PINNED to the multi-arch index digests of the GA release ai-gateway/v2026.09.24 (source commit
# ae2a5addc986a465390c9c406138dbafb475a881), so ARCH=x86 pulls the same release for its own arch.
# The release's source commit, recorded for provenance (and read by the site as this row's version).
COMMIT="${APIP_COMMIT:-ae2a5addc986a465390c9c406138dbafb475a881}" # tag 2026.09.24
CONTROLLER_IMAGE="${APIP_CONTROLLER_IMAGE:-ghcr.io/wso2/api-platform/gateway-controller:2026.09.24@sha256:17aaac2a9d7c601044f24a70f8cad41bca9e2923cc4a407279337eb56c4c3038}"
RUNTIME_IMAGE="${APIP_RUNTIME_IMAGE:-ghcr.io/wso2/api-platform/gateway-runtime:2026.09.24@sha256:7a9be5d2cef1891ef811a290373747c3172e9c125669ee2a70087e670aba3671}"

# Outside the repository on purpose: the unpacked trees carry bind mounts of /proc and /dev, and a
# tree inside the checkout could be swept by a recursive delete of the gateway directory.
BASE="${APIP_ROOTFS_BASE:-/var/lib/otb-rootfs/$(basename "$GW_DIR")}"
ME="$(id -u):$(id -g)"

unmount_all() { # deepest first, so a nested mount never blocks its parent
  local root="$1" m
  [ -d "$root" ] || return 0
  # Trees bound without make-rslave still propagate: unmounting inside them would unmount the host's own.
  for m in "$root/proc" "$root/dev" "$root/sys"; do
    if mountpoint -q "$m"; then sudo -n mount --make-rslave "$m"; fi
  done
  awk -v r="$root/" 'index($2, r) == 1 { print $2 }' /proc/self/mounts | sort -r | while read -r m; do
    sudo -n umount -l "$m"
  done
}

unpack() { # unpack <image> <rootfs>
  local image="$1" root="$2" cid
  docker pull -q "$image" >/dev/null
  unmount_all "$root"
  sudo -n rm -rf --one-file-system "$root"
  sudo -n mkdir -p "$root"
  cid="$(docker create "$image")"
  docker export "$cid" | sudo -n tar -x -C "$root"
  docker rm -f "$cid" >/dev/null
  # The image runs as its own unprivileged user (uid 10001). What that user owns, the bench user owns
  # here, so the same paths are writable and nothing else is.
  sudo -n find "$root" -xdev -uid 10001 -exec chown -h "$ME" {} +
  # The image's ENV and WORKDIR, which `docker export` does not carry; the launcher applies them the
  # way the container runtime would.
  docker image inspect --format '{{range .Config.Env}}{{println .}}{{end}}' "$image" | sed '/^$/d' > "$root.env"
  docker image inspect --format '{{.Config.WorkingDir}}' "$image" > "$root.workdir"
  # What a container runtime provides at start: loopback name resolution and the kernel filesystems.
  printf '127.0.0.1 localhost\n::1 localhost\n' | sudo -n tee "$root/etc/hosts" >/dev/null
  sudo -n mkdir -p "$root/proc" "$root/sys" "$root/dev" "$root/bench"
  sudo -n chown "$ME" "$root/bench"
  # rslave: on a systemd host / is shared, so without it an unmount here also unmounts the host's.
  sudo -n mount --bind /proc "$root/proc"
  sudo -n mount --make-rslave "$root/proc"
  sudo -n mount --rbind /dev "$root/dev"
  sudo -n mount --make-rslave "$root/dev"
  sudo -n mount --rbind /sys "$root/sys"
  sudo -n mount --make-rslave "$root/sys"
  sudo -n mount -o remount,bind,ro "$root/sys" 2>/dev/null || true
}

# tini roots the measured process tree (apip-gateway.sh).
sudo -n NEEDRESTART_MODE=l DEBIAN_FRONTEND=noninteractive apt-get install -y -q tini >/dev/null

sudo -n mkdir -p "$BASE"
sudo -n chown "$ME" "$BASE"
unpack "$CONTROLLER_IMAGE" "$BASE/controller"
unpack "$RUNTIME_IMAGE" "$BASE/runtime"

# The controller refuses to start without its at-rest encryption key. The project's own setup script
# (gateway/scripts/setup.sh) provisions it as 32 random bytes; this does the same, where the compose
# file would mount it.
mkdir -p "$BASE/controller/app/data/aesgcm-keys"
( umask 177; head -c 32 /dev/urandom > "$BASE/controller/app/data/aesgcm-keys/default-aesgcm256-v1.bin" )

# Likewise its HTTPS listener certificate: the controller builds the HTTPS listener it enables by
# default from it, and without it no listener is published at all. setup.sh self-signs one; so do we.
# The rig drives plain HTTP; this listener is never measured.
sudo -n install -d -o "$(id -u)" -g "$(id -g)" "$BASE/controller/app/listener-certs"
openssl req -x509 -newkey rsa:2048 -nodes -days 30 -subj /CN=localhost \
  -keyout "$BASE/controller/app/listener-certs/default-listener.key" \
  -out "$BASE/controller/app/listener-certs/default-listener.crt" 2>/dev/null

# chroot(2) without root: a private copy of chroot carrying only CAP_SYS_CHROOT. Executables started
# through it keep no capability and run as the bench user, so the harness signals and measures them
# exactly as it does any other native gateway.
install -m 0700 "$(command -v chroot)" "$BASE/chroot"
sudo -n setcap cap_sys_chroot+ep "$BASE/chroot"

{
  echo "controller $CONTROLLER_IMAGE"
  echo "runtime $RUNTIME_IMAGE"
} > "$BASE/images"
echo "build: unpacked $CONTROLLER_IMAGE and $RUNTIME_IMAGE into $BASE"
