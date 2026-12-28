#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Runs on the bench box before the engine starts, while the box still has real DNS (engine v1.2 cuts
# all outbound names to the mock once the gateway is set up). Higress's official image is hosted on
# Alibaba Cloud Hangzhou (higress-registry.cn-hangzhou.cr.aliyuncs.com), where cross-region pulls
# occasionally hit transient `dial tcp ... i/o timeout` errors. Pre-pull the manifest's pinned image
# here with bounded exponential backoff so `otb`'s one-shot `pull_docker_image` sees it cached via
# `docker image inspect` and does not fail the cell on a transient pull timeout.
set -euo pipefail
cd "$(dirname "$0")"

IMAGE="$(python3 -c 'import json; print(json.load(open("definition.json"))["launch"]["image"])')"
ATTEMPTS="${HIGRESS_PULL_ATTEMPTS:-5}"
BACKOFF_S="${HIGRESS_PULL_BACKOFF_S:-5}"

D=docker; docker info >/dev/null 2>&1 || D="sudo -n docker"

if $D image inspect --format '{{.Id}}' "$IMAGE" >/dev/null 2>&1; then
  echo "higress prefetch: $IMAGE already cached"
  exit 0
fi

delay="$BACKOFF_S"
for attempt in $(seq 1 "$ATTEMPTS"); do
  if $D pull "$IMAGE"; then
    echo "higress prefetch: pulled $IMAGE (attempt $attempt/$ATTEMPTS)"
    exit 0
  fi
  if [ "$attempt" -lt "$ATTEMPTS" ]; then
    echo "higress prefetch: docker pull failed (attempt $attempt/$ATTEMPTS); retrying in ${delay}s" >&2
    sleep "$delay"
    delay=$((delay * 2))
  fi
done

echo "higress prefetch: docker pull $IMAGE failed after $ATTEMPTS attempts" >&2
exit 1
