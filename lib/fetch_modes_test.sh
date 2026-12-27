#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (C) 2026 Busbar Inc and contributors
#
# THE BOX MUST GET THE COMMIT'S FILES, WITH THE MODES THE COMMIT RECORDS.
#
# A source-built gateway's build.sh is run directly by the launcher, so one that arrives without its
# executable bit fails opaquely ("... is not executable") while container gateways still work. Nor may
# anything that is only in the working tree reach a box, or a published number would not trace to a commit.
#
# It runs THE SHIPPED CODE: the block of run-on-ec2.sh that sends the harness (git archive | ssh tar),
# against this repository's own HEAD, with `ssh` replaced by a shell in a temp home. No network, no EC2.
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SRC_SH="$ROOT/run-on-ec2.sh"

FAIL=0
ok()   { echo "ok   - $1"; }
bad()  { echo "FAIL - $1"; FAIL=1; }

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

awk '/^  glog_echo "fetching \$gw/{p=1} p{print} /^  local _up_rc=/{q=1} q&&/^  fi$/{exit}' "$SRC_SH" > "$work/fetch.sh"
grep -q 'archive "\$BENCH_COMMIT"' "$work/fetch.sh" || { echo "FAIL - could not extract the harness transfer from run-on-ec2.sh"; exit 1; }

HERE="$(git -C "$ROOT" rev-parse --show-toplevel)" SSHOPT=()
glog_echo(){ echo "$*" >> "$work/log"; }
ssh(){ shift; HOME="$box" bash -c "$*"; }
fetch(){ # commit gateway
  local BENCH_COMMIT="$1" gw="$2" ip=box
  box="$work/box-$gw"; mkdir -p "$box"; : > "$work/log"
  eval "$(cat "$work/fetch.sh")"
}

# A gateway whose commit records an executable build.sh, and a plain definition.json beside it.
gw="$(git -C "$HERE" ls-tree -r HEAD -- gateways | awk -F'\t' '/^100755/ && $2 ~ /^gateways\/[^\/]*\/build\.sh$/ {split($2, p, "/"); print p[2]; exit}')"
[ -n "$gw" ] || { echo "FAIL - no gateway at HEAD has an executable build.sh to test with"; exit 1; }

fetch HEAD "$gw" && ok "the harness for $gw is sent" || bad "the harness for $gw was not sent: $(cat "$work/log")"
dest="$box/benchmarking"

[ -x "$dest/gateways/$gw/build.sh" ] \
  && ok "an executable file in the commit arrives executable" \
  || bad "build.sh arrived NOT executable - the launcher cannot run it"

[ -x "$dest/gateways/$gw/definition.json" ] \
  && bad "a plain file was made executable - the mode is being guessed, not carried" \
  || ok "a plain file is not made executable"

want="$(git -C "$HERE" ls-tree -r --name-only HEAD -- "gateways/$gw" lib/rig.sh lib/gateway_build_provenance.py lib/box_qualify_preflight.py | sort)"
got="$(cd "$dest" && find . -type f | sed 's|^\./||' | sort)"
[ "$got" = "$want" ] \
  && ok "exactly the committed gateway directory and the harness files arrive" \
  || bad "the box did not get the expected files: $(diff <(echo "$want") <(echo "$got") | tr '\n' ' ')"

differ=""
while IFS=$'\t' read -r meta path; do
  [ "$(git -C "$HERE" hash-object --no-filters "$dest/$path" 2>/dev/null)" = "${meta##* }" ] || differ="$differ $path"
done < <(git -C "$HERE" ls-tree -r HEAD -- "gateways/$gw" lib/rig.sh)
[ -z "$differ" ] \
  && ok "contents are the commit's, not the working tree's" \
  || bad "contents differ from the commit:$differ"

fetch HEAD no-such-gateway
[ $? -ne 0 ] && grep -q 'FETCH FAILED' "$work/log" \
  && ok "a gateway absent from the commit fails the fetch" \
  || bad "a gateway absent from the commit was accepted"

echo
if [ "$FAIL" = 0 ]; then
  echo "fetch_modes_test: PASS - files arrive as the commit records them."
else
  echo "fetch_modes_test: FAIL"
fi
exit "$FAIL"
