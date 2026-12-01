#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (C) 2026 Busbar Inc and contributors
#
# The process the harness matches, measures and signals must not be a shell: the engine ignores shell
# processes so that a wrapper is never mistaken for the gateway. So this hands over to tini, a
# minimal init, which becomes the root of the tree. -s makes it the subreaper for everything below;
# -g forwards the harness's SIGTERM to the whole process group (controller, runtime entrypoint,
# router, policy engine, executor) at once. apip-tree.sh starts both halves under it.
set -euo pipefail
GW_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
exec /usr/bin/tini -s -g -- "$GW_DIR/apip-tree.sh"
