#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# What an operator meets before any box exists: `kill` and `harvest` must work with whatever region setup
# and bash they have, and a launch that cannot work must be refused with a reason before AWS is touched.
#
# Runs a COPY of run-on-ec2.sh in a temp tree whose lib/ (which the script puts first on PATH) holds only
# stubs: git, ssh, rsync, curl, python3 and bench-aws. The git stub always fails, so a launch can never get
# past the preflight. No network, no AWS.
#
# Run: bash lib/operator_commands_test.sh
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SRC="$ROOT/run-on-ec2.sh"
fail=0
check(){ if [ "$2" = "$3" ]; then echo "ok   - $1"; else echo "FAIL - $1: got [$2] want [$3]"; fail=1; fi; }
says(){ grep -qF -- "$1" "$out" && echo yes || echo no; }

work="$(mktemp -d)"; trap 'rm -rf "$work"' EXIT
repo="$work/repo"; out="$work/out"; export AWS_LOG="$work/aws.log"
mkdir -p "$repo/lib" "$repo/results" "$repo/gateways/alpha" "$work/rig" "$work/state"
cp "$SRC" "$repo/run-on-ec2.sh"
stub(){ { echo '#!/bin/bash'; cat; } > "$repo/lib/$1"; chmod +x "$repo/lib/$1"; }
stub git <<<'exit 1'
stub curl <<<'exit 1'
stub python3 <<<'exit 0'
stub ssh <<<'case "$*" in *run-done*) echo 0 ;; *) echo 1 ;; esac'
stub rsync <<'E'
for d in "$@"; do :; done
case "$*" in *box-*:*.run.log*) s="$*"; s="${s#*ubuntu@}"; echo "log of ${s%%:*}" > "$d" ;; esac
E
stub bench-aws <<'E'
echo "$*" >> "$AWS_LOG"
case "$*" in
  *terminate-instances*) touch "$AWS_LOG.dead" ;;
  *'length('*) [ -e "$AWS_LOG.dead" ] && echo 0 || echo 2 ;;
  *PublicIpAddress*) printf 'gateway-bench-alpha\tbox-1\ti-1\topenai--openai\ngateway-bench-alpha\tbox-2\ti-2\topenai--gemini\n' ;;
  *) printf 'i-1\ti-2\n' ;;
esac
E

run(){ # bash-binary script-args...
  local b="$1"; shift; rm -f "$AWS_LOG" "$AWS_LOG.dead"; : > "$AWS_LOG"
  env -u AWS_DEFAULT_REGION -u AWS_REGION -u OTB_AWS_REGION -u OTB_AWS_KEYCHAIN_SERVICE -u BENCH_KEY_NAME \
    BENCH_RIG_DIR="${RIG-$work/rig}" BENCH_STATE_DIR="$work/state" ${REGION_ENV:-A=1} ${EXTRA:-A=1} \
    "$b" "$repo/run-on-ec2.sh" "$@" > "$out" 2>&1; rc=$?
}

# ── kill and harvest, on this bash and (macOS) on the system's 3.2 ────────────────────────────────
for b in "$BASH" /bin/bash; do
  v="$("$b" -c 'echo "${BASH_VERSINFO[0]}.${BASH_VERSINFO[1]}"')"
  run "$b" kill
  check "kill works with no region variable set (bash $v)" "$rc|$(says 'remaining: 0')|$(grep -c 'terminate-instances.*i-1 i-2' "$AWS_LOG")" "0|yes|1"
  run "$b" harvest
  check "harvest works with no region variable set (bash $v)" "$rc|$(says 'pulled snapshots from 2 box(es), 0 failed')" "0|yes"
done
check "each per-cell box keeps its own run log" \
  "$(cat "$repo/results/history/alpha--openai--openai.run.log" "$repo/results/history/alpha--openai--gemini.run.log" 2>/dev/null | tr '\n' ' ')" "log of box-1 log of box-2 "
for v in BENCH_CANDIDATE_IMAGE=next:2 BENCH_CANDIDATE_ARCHIVE=/tmp/next.tar; do
  EXTRA="$v" run "$BASH" kill
  check "kill works with ${v%%=*} set" "$rc|$(says 'remaining: 0')" "0|yes"
  EXTRA="$v" run "$BASH" harvest
  check "harvest works with ${v%%=*} set" "$rc|$(says 'pulled snapshots from 2 box(es), 0 failed')" "0|yes"
done
REGION_ENV=AWS_REGION=eu-west-1 run "$BASH" kill
check "kill says its answer covers one region" "$(says 'checked eu-west-1 only')" yes
REGION_ENV=OTB_AWS_REGION=ap-south-1 run "$BASH" harvest
check "harvest says which region it looked in" "$(says 'boxes in ap-south-1 only')" yes

# ── launches that must be refused, and why ────────────────────────────────────────────────────────
run "$BASH" alpha
check "an incomplete rig directory is refused by name" "$rc|$(says 'no readable engine-commit')" "1|yes"
echo c0ffee > "$work/rig/engine-commit"
run "$BASH" alpha
check "whichever file is missing" "$rc|$(says 'no readable SHA256SUMS')" "1|yes"
: > "$work/rig/SHA256SUMS"
for v in "3 2" "4 4" "5 0" "5 1" "5 3" "6 0"; do
  { echo "FAKE_VERSINFO=($v)"; sed 's/BASH_VERSINFO/FAKE_VERSINFO/g' "$SRC"; } > "$repo/run-on-ec2.sh"
  case "$v" in "5 1"|"5 3"|"6 0") want=no ;; *) want=yes ;; esac
  run "$BASH" alpha
  check "bash ${v/ /.}: launch refused for lack of 'wait -n -p' = $want, before any AWS call" "$(says 'needs bash 5.1')|$(grep -c . "$AWS_LOG")" "$want|0"
done
cp "$SRC" "$repo/run-on-ec2.sh"
for v in BENCH_CANDIDATE_IMAGE=next:2 BENCH_CANDIDATE_ARCHIVE=/tmp/next.tar; do
  # Past the preflight, which the git stub otherwise always fails first.
  EXTRA="$v BENCH_SKIP_PREFLIGHT=1 BENCH_ALLOW_SEED=1 BENCH_COMMIT=c0ffee BENCH_ENGINE_COMMIT=c0ffee" run "$BASH" alpha
  check "a whole-gateway run with ${v%%=*} set is refused before any AWS call" \
    "$rc|$(says 'REFUSING: BENCH_CANDIDATE_IMAGE/BENCH_CANDIDATE_ARCHIVE is set')|$(grep -c . "$AWS_LOG")" "2|yes|0"
done

# ── the shipped guards, run on their own ──────────────────────────────────────────────────────────
awk '/^KEYNAME="/{p=1} p{print} p&&/^esac/{exit}' "$SRC" > "$work/key.sh"; echo 'echo "$KEYNAME"' >> "$work/key.sh"
check "a per-run key name is used" "$(BENCH_KEY_NAME=gateway-bench-42 bash "$work/key.sh" 2>&1)" gateway-bench-42
check "the default key name" "$(env -u BENCH_KEY_NAME bash "$work/key.sh" 2>&1)" gateway-bench-key
BENCH_KEY_NAME='bad key;rm' bash "$work/key.sh" > "$out" 2>&1; rc=$?
check "a key name with shell characters is refused" "$rc|$(says 'REFUSING: invalid BENCH_KEY_NAME')" "2|yes"

awk '/^BENCH_QUALIFY="/{p=1} p{print} p&&/^fi/{exit}' "$SRC" > "$work/band.sh"
for v in 8 5 0.5 8.01 20 0 -8 nan inf x; do
  case "$v" in 8|5|0.5) want=0 ;; *) want=2 ;; esac
  BENCH_QUALIFY_BAND_PCT="$v" bash "$work/band.sh" > "$out" 2>&1; rc=$?
  check "BENCH_QUALIFY_BAND_PCT=$v exits $want" "$rc" "$want"
done
bash "$work/band.sh"; check "the default band is accepted" "$?" 0

KNOWN_HOSTS=/dev/null KEYFILE=/dev/null; eval "$(grep '^SSHOPT=(' "$SRC")"
check "an ssh session whose path vanished ends itself within 2 minutes" \
  "$(ssh -G "${SSHOPT[@]}" box.invalid 2>/dev/null | grep -E '^serveralive' | sort | tr '\n' ' ')" "serveralivecountmax 8 serveraliveinterval 15 "

if [ "$fail" -eq 0 ]; then echo "operator_commands_test.sh: PASS"; else echo "operator_commands_test.sh: FAIL"; fi
exit "$fail"
