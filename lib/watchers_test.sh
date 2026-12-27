#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Runs the real watch-*.sh and run-mutants-ec2.sh in a scratch tree where aws, ssh, rsync, curl, git,
# sleep and the python helpers are stubs, and checks what ends up on disk and what was terminated.
# No AWS, no network, no real waiting.
#
# Run: bash lib/watchers_test.sh
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
REAL_PYTHON="$(command -v python3)"
export REAL_PYTHON
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
fail=0
IID=i-0123456789abcdef0
IP=192.0.2.1

check() { if [ "$2" = "$3" ]; then echo "ok   - $1"; else echo "FAIL - $1: got [$2] want [$3]"; fail=1; fi; }
nonzero() { if [ "$1" -ne 0 ]; then echo yes; else echo no; fi; }
logged() { grep -qF -- "$1" "$CALLS" && echo yes || echo no; }
said() { grep -qF -- "$1" "$FX/out" && echo yes || echo no; }
count() { grep -cF -- "$1" "$CALLS"; }
held() { ls "$REPO/$1" 2>/dev/null | tr '\n' ' ' | sed 's/ $//'; }

# trusts_first <who>: the host key is authenticated before anything connects, and every connection checks it
# and ends itself when the path to the box vanishes.
trusts_first() {
  check "$1 authenticates the box's host key first" "$(grep -E '^(ssh|rsync|ssh_trust) ' "$CALLS" | head -1 | cut -d' ' -f1)" ssh_trust
  check "$1 never skips host key checking" "$(grep -E '^(ssh|rsync) ' "$CALLS" | grep -vc 'StrictHostKeyChecking=yes')" 0
  check "$1 never waits on a connection that is gone" "$(grep -E '^(ssh|rsync) ' "$CALLS" | grep -vc 'ServerAliveInterval=15 -o ServerAliveCountMax=8')" 0
}
never_connected() { check "$1 never connects to a box it could not authenticate" "$(nonzero "$RC")$(grep -cE '^(ssh|rsync) ' "$CALLS")" yes0; }

# scene <name>: a fresh tree. A stub answers from $FX/<what>, or $FX/<what>.<n> for its n-th call; .rc is
# its exit status, .unread ends the reader of the script's output first (run_unread), and .signal a signal it
# then sends the script under test.
scene() {
  echo "-- $1"
  REPO="$TMP/$1"; FX="$REPO/fx"; CALLS="$FX/calls"
  export REPO FX CALLS
  mkdir -p "$REPO/lib" "$REPO/bin" "$REPO/state" "$REPO/results/snapshots" "$FX"
  : > "$CALLS"
  cp "$ROOT"/watch-*.sh "$ROOT/run-mutants-ec2.sh" "$REPO/"
  echo "fixture, not a private key" > "$REPO/state/gateway-bench-key.pem"
  printf '%s\t%s\n' "$IID" "$IP" > "$FX/rows"
  echo "$IID" > "$FX/launch"; echo sg-0123 > "$FX/sg"
  box engine-mutants "$RUN" "$RUN"

  cat > "$REPO/bin/answer" <<'STUB'
#!/usr/bin/env bash
n=$(( $(cat "$FX/$1.count" 2>/dev/null || echo 0) + 1 )); echo "$n" > "$FX/$1.count"
if [ -e "$FX/$1.$n" ]; then cat "$FX/$1.$n"; elif [ -e "$FX/$1" ]; then cat "$FX/$1"; fi
if [ -e "$FX/$1.$n.unread" ]; then r="$(cat "$FX/reader")"; kill "$r"; while kill -0 "$r" 2>/dev/null; do /bin/sleep 0.05; done; fi
for s in "$FX/$1.$n.signal" "$FX/$1.signal"; do [ ! -e "$s" ] || kill -s "$(cat "$s")" "$(cat "$FX/pid")"; done
[ ! -e "$FX/$1.$n.rc" ] || exit "$(cat "$FX/$1.$n.rc")"
[ ! -e "$FX/$1.rc" ] || exit "$(cat "$FX/$1.rc")"
STUB
  cat > "$REPO/lib/bench-aws" <<'STUB'
#!/usr/bin/env bash
echo "$(basename "$0") $*" >> "$CALLS"
case "$2" in
  describe-instances)
    case "$*" in
      *Name=key-name*) answer bykey ;;
      *State.Name*) answer state ;;
      *KeyName*) answer box ;;
      *"].PublicIpAddress"*) echo 192.0.2.1 ;;
      *) answer rows ;;
    esac ;;
  create-security-group) answer sg ;;
  create-key-pair) echo "PRIVATE KEY fixture" ;;
  get-parameter) echo ami-0123 ;;
  run-instances) answer launch ;;
  terminate-instances|delete-*) answer "$2" ;;
esac
STUB
  cat > "$REPO/bin/python3" <<'STUB'
#!/usr/bin/env bash
case "${1:-}" in
  */lib/ssh_trust.py)   # the real helper runs bench-aws by name, so the caller must have put lib/ on PATH
    echo "ssh_trust $*" >> "$CALLS"; [ "$(command -v bench-aws)" = "$REPO/lib/bench-aws" ] || exit 1
    answer trust || exit 1; echo pinned > "$4" ;;
  */cell-verdict.py) echo "cell-verdict $*" >> "$CALLS"; answer verdict.err >&2; answer verdict ;;
  *) exec "$REAL_PYTHON" "$@" ;;
esac
STUB
  cat > "$REPO/bin/ssh" <<'STUB'
#!/usr/bin/env bash
echo "ssh $*" >> "$CALLS"
case "$*" in
  *"ls -t "*) answer newest ;;
  *rundone=*) answer poll ;;
  *"cat ~/benchmarking/.run-done"*) answer rundone ;;
  *pgrep*) answer mutants ;;
  *" true") answer reachable ;;
  *"bash -s"*) cat >> "$FX/remote" ;;
esac
STUB
  cat > "$REPO/bin/rsync" <<'STUB'
#!/usr/bin/env bash
echo "rsync $*" >> "$CALLS"
src="${*: -2:1}"; dst="${*: -1}"
case "$src" in
  *'result_busbar_*.json') answer final || exit; echo '{}' > "$dst/result_busbar_fixture.json" ;;
  *mutants.out/) answer report || exit; echo report > "$dst/outcomes.json" ;;
  *result_busbar_x.json) answer newer || exit; echo '{}' > "$dst" ;;
  *) mkdir -p "$(dirname "$dst")"; echo '{}' > "$dst" ;;
esac
STUB
  cat > "$REPO/bin/sleep" <<'STUB'
#!/usr/bin/env bash
n=$(( $(cat "$FX/slept" 2>/dev/null || echo 0) + 1 )); echo "$n" > "$FX/slept"
[ "$n" -lt 12 ] || kill -TERM "$PPID"
STUB
  printf '#!/usr/bin/env bash\necho 198.51.100.7\n' > "$REPO/bin/curl"
  printf '#!/usr/bin/env bash\ncase "$*" in *rev-parse*) echo %040d ;; *) echo origin/dev ;; esac\n' 1 > "$REPO/bin/git"
  cp "$REPO/lib/bench-aws" "$REPO/bin/aws"
  chmod +x "$REPO"/bin/* "$REPO/lib/bench-aws"
}

# box <Name tag> <key name> <group name>: what EC2 says about the box watch-mutants.sh is pointed at.
RUN=engine-mutants-1700000000-42-7
box() { printf '%s\t%s\t%s\tsg-0123\t2026-12-27 10:00:00+00:00\n' "$@" > "$FX/box"; }

# run <script> [args]: sets RC and leaves the output in $FX/out.
run() {
  local script="$1"; shift
  # shellcheck disable=SC2016
  PATH="$REPO/bin:$PATH" BENCH_STATE_DIR="$REPO/state" \
    "$BASH" -c 'echo $$ > "$FX/pid"; exec "$BASH" "$@"' _ "$REPO/$script" "$@" > "${OUT:-$FX/out}" 2>&1
  RC=$?
}
# run_unread <script> [args]: the same, with the output going through a pipe to a reader that can be ended.
run_unread() {
  mkfifo "$FX/pipe"
  ( cat "$FX/pipe" > "$FX/out" & echo $! > "$FX/reader"; wait ) 2>/dev/null &
  OUT="$FX/pipe" run "$@"; wait
}
no_bare_aws() { check "only lib/bench-aws talks to AWS" "$(grep -c '^aws ' "$CALLS")" 0; }

# ── watch-orphans.sh ─────────────────────────────────────────────────────────────────────────────
scene orphans-clean
printf '0\nrundone=0\n' > "$FX/poll"
run watch-orphans.sh busbar
check "a clean run ends the watch" "$RC" 0
check "a clean run lands in results/snapshots" "$(held results/snapshots)" result_busbar_fixture.json
check "its box is terminated" "$(logged 'terminate-instances --instance-ids i-0123456789abcdef0')" yes
trusts_first watch-orphans.sh
no_bare_aws

scene orphans-unread
printf '0\nrundone=0\n' > "$FX/poll"; touch "$FX/poll.1.unread"
run_unread watch-orphans.sh busbar
check "nobody reading the output does not keep a finished box running" "$RC$(count terminate-instances)" 01

scene orphans-untrusted
echo 1 > "$FX/trust.rc"
printf '0\nrundone=0\n' > "$FX/poll"
run watch-orphans.sh busbar
never_connected watch-orphans.sh
check "a box it could not authenticate is not terminated" "$(logged terminate-instances)" no

scene orphans-failed-run
printf '0\nrundone=137\n' > "$FX/poll"
run watch-orphans.sh busbar
check "a failed run never lands in results/snapshots" "$(held results/snapshots)" ""
check "a failed run is salvaged" "$(held results/snapshots-salvage/busbar)" result_busbar_fixture.json
check "a failed run's log is kept" "$(held results/history)" busbar.run.log
check "a failed run is not called final" "$(said FINAL)" no
check "a failed run is not success" "$(nonzero "$RC")$(said 'all orphans resolved')" yesno

scene orphans-per-cell-box
printf '%s\t%s\topenai--openai\n' "$IID" "$IP" > "$FX/rows"
printf '0\nrundone=0\n' > "$FX/poll"
mkdir -p "$REPO/results/partial"; echo whole-run > "$REPO/results/partial/busbar.json"
run watch-orphans.sh busbar
check "a lone cell never lands in results/snapshots" "$(held results/snapshots)" ""
check "a lone cell goes beside its siblings" "$(held results/cells/harvest/busbar/openai--openai)" result_busbar_fixture.json
check "a lone cell leaves the whole run's partial alone" "$(cat "$REPO/results/partial/busbar.json")" whole-run

scene orphans-whole-box-text-none
printf '%s\t%s\tNone\n' "$IID" "$IP" > "$FX/rows"
printf '0\nrundone=0\n' > "$FX/poll"
run watch-orphans.sh busbar
check "an absent cell tag (None) is a whole run" "$(held results/snapshots)" result_busbar_fixture.json

scene orphans-aws-error
echo 1 > "$FX/rows.1.rc"; : > "$FX/rows.1"
printf '0\nrundone=0\n' > "$FX/poll"
run watch-orphans.sh busbar
check "an AWS error is not read as a gone box" "$(said 'no running box')$(said ': box gone')" nono
check "the box is still harvested after an AWS error" "$(held results/snapshots)" result_busbar_fixture.json

scene orphans-nothing-found
: > "$FX/rows"
run watch-orphans.sh busbar
check "finding no box at all is not success" "$(nonzero "$RC")" yes
check "finding no box at all is not 'resolved'" "$(said 'all orphans resolved')" no

# ── watch-busbar.sh ──────────────────────────────────────────────────────────────────────────────
poll() { printf 'alive=%s\ncells=1\ndeadline=0\nrundone=%s\n' "$1" "$2"; }

scene busbar-clean
poll 2 "" > "$FX/poll.1"; poll 0 "" > "$FX/poll.2"; poll 0 0 > "$FX/poll"
run watch-busbar.sh "$IP"
check "a clean run ends the watch" "$RC" 0
check "a clean run lands in results/snapshots" "$(held results/snapshots)" result_busbar_fixture.json
check "nothing is terminated" "$(logged terminate-instances)" no
trusts_first watch-busbar.sh
no_bare_aws

scene busbar-untrusted
echo 1 > "$FX/trust.rc"
poll 0 0 > "$FX/poll"
run watch-busbar.sh "$IP"
never_connected watch-busbar.sh

scene busbar-engine-died
poll 2 "" > "$FX/poll.1"; poll 0 "" > "$FX/poll"
run watch-busbar.sh "$IP"
check "otb gone without .run-done is not a finished run" "$(held results/snapshots)" ""
check "and the watch reports failure" "$(nonzero "$RC")" yes

scene busbar-failed-run
poll 2 "" > "$FX/poll.1"; poll 0 1 > "$FX/poll"
run watch-busbar.sh "$IP"
check "a failed run never lands in results/snapshots" "$(held results/snapshots)" ""
check "a failed run is salvaged" "$(held results/snapshots-salvage/busbar)" result_busbar_fixture.json
check "and the watch reports failure" "$(nonzero "$RC")" yes

scene busbar-per-cell-box
printf '%s\t%s\topenai--openai\n' "$IID" "$IP" > "$FX/rows"
poll 0 0 > "$FX/poll"
run watch-busbar.sh "$IP"
check "a lone cell never lands in results/snapshots" "$(held results/snapshots)" ""
check "a lone cell goes beside its siblings" "$(held results/cells/harvest/busbar/openai--openai)" result_busbar_fixture.json

# ── watch-cells.sh ───────────────────────────────────────────────────────────────────────────────
run_cells() {
  IP=$IP KEY="$REPO/state/gateway-bench-key.pem" GW=busbar BASELINE="$1" STATE="$FX/state.json" WORK="$FX/work" \
    run watch-cells.sh
}
cells_scene() {
  scene "$1"
  echo '{}' > "$REPO/results/snapshots/baseline.json"
  echo /home/ubuntu/benchmarking/results/snapshots/result_busbar_x.json > "$FX/newest"
}

cells_scene cells-relay
echo 'RELAY: cell 1 (openai>openai): same' > "$FX/verdict"
run_cells results/snapshots/baseline.json
check "a new cell is relayed" "$RC$(said 'RELAY: cell 1')" 0yes
check "the box's host key is authenticated first" "$(grep -E '^(ssh|rsync|ssh_trust) ' "$CALLS" | head -1 | cut -d' ' -f1)" ssh_trust
check "no connection skips host key checking" "$(grep -E '^(ssh|rsync) ' "$CALLS" | grep -vc 'StrictHostKeyChecking=yes')" 0
check "nor waits when the path to the box is gone" "$(grep -E '^(ssh|rsync) ' "$CALLS" | grep -vc 'ServerAliveInterval=15 -o ServerAliveCountMax=8')" 0

cells_scene cells-last-pull-failed-once
echo 0 > "$FX/rundone"; echo 12 > "$FX/newer.1.rc"
run_cells results/snapshots/baseline.json
check "a finished run is judged on a snapshot that was read" "$RC$(said RUN-DONE=0)$(count 'rsync ')$(count 'cell-verdict ')" 2yes21

cells_scene cells-list-failed-once
echo 0 > "$FX/rundone"; : > "$FX/newest.1"; echo 255 > "$FX/newest.1.rc"
run_cells results/snapshots/baseline.json
check "also when it was only the listing that failed" "$RC$(said RUN-DONE=0)$(count 'rsync ')$(count 'cell-verdict ')" 2yes11

cells_scene cells-last-pull-always-fails
echo 0 > "$FX/rundone"; echo 12 > "$FX/newer.rc"
MAXUNREACH=3 run_cells results/snapshots/baseline.json
check "a finished run whose snapshot cannot be read is not reported as judged" "$RC$(said RUN-DONE=0)$(said 'were not read')$(count 'cell-verdict ')" 4yesyes0

cells_scene cells-untrusted
echo 1 > "$FX/trust.rc"
run_cells results/snapshots/baseline.json
check "an unauthenticated box is refused" "$(nonzero "$RC")" yes
check "an unauthenticated box is never connected to" "$(grep -cE '^(ssh|rsync) ' "$CALLS")" 0

cells_scene cells-ambiguous
printf '%s\t%s\n%s\t%s\n' "$IID" "$IP" "$IID" "$IP" > "$FX/rows"
run_cells results/snapshots/baseline.json
check "an ambiguous address is refused" "$(nonzero "$RC")$(grep -cE '^(ssh|rsync) ' "$CALLS")" yes0

cells_scene cells-verdict-crash
echo 1 > "$FX/verdict.rc"; echo 'AttributeError: fixture' > "$FX/verdict.err"
run_cells results/snapshots/baseline.json
check "a crashed verdict tool ends the watch with an error" "$RC" 1
check "a crashed verdict tool's message is shown" "$(said 'AttributeError: fixture')" yes
check "a crash during the run is not the end of the run" "$(said RUN-DONE)" no

cells_scene cells-verdict-crash-at-the-end
echo 1 > "$FX/verdict.rc"; echo 'AttributeError: fixture' > "$FX/verdict.err"
echo 'RELAY: cell 1 (openai>openai): same' > "$FX/verdict"; echo 0 > "$FX/rundone"
run_cells results/snapshots/baseline.json
check "what a crashed verdict tool did relay is not lost" "$(said 'RELAY: cell 1')" yes
check "a finished run is reported although the verdict tool crashed" "$(said RUN-DONE=0)" yes
check "and the crash still shows, in the output and the status" "$(said 'AttributeError: fixture')$RC" yes1

cells_scene cells-baseline-absolute
echo 'RELAY: cell 1 (openai>openai): same' > "$FX/verdict"
run_cells "$REPO/results/snapshots/baseline.json"
check "an absolute BASELINE is used as given" "$(logged "--baseline $REPO/results/snapshots/baseline.json ")" yes

cells_scene cells-baseline-missing
echo 'RELAY: cell 1 (openai>openai): new' > "$FX/verdict"
run_cells results/snapshots/nope.json
check "a missing BASELINE is refused up front" "$RC$(said RELAY)" 1no

# ── run-mutants-ec2.sh and watch-mutants.sh ──────────────────────────────────────────────────────
scene mutants-clean
rm "$REPO/state/gateway-bench-key.pem"
mkdir -p "$REPO/results/mutants"; echo old > "$REPO/results/mutants/outcomes.json"
printf '1\nrc=\n' > "$FX/mutants.1"; printf '0\nrc=2\n' > "$FX/mutants"   # 2 = finished, some mutants missed
run run-mutants-ec2.sh
check "a finished run succeeds" "$RC" 0
check "it opens ssh for this machine only" "$(logged '--group-id sg-0123 --protocol tcp --port 22 --cidr 198.51.100.7/32')" yes
check "it deletes its own group" "$(logged 'delete-security-group --group-id sg-0123')" yes
check "it deletes its own key" "$(logged delete-key-pair)$(held state | grep -c pem)" yes0
check "it terminates its box" "$(logged 'terminate-instances --instance-ids i-0123456789abcdef0')" yes
check "the report is this run's, in its own directory" "$(held "results/mutants/$IID")" "mutants.log outcomes.json"
check "an earlier report is left alone" "$(cat "$REPO/results/mutants/outcomes.json")" old
check "the report is written where it is pulled from" "$(grep -c -- '--output .*bench/engine' "$FX/remote")" 1
trusts_first run-mutants-ec2.sh
no_bare_aws

scene mutants-untrusted
echo 1 > "$FX/trust.rc"
run run-mutants-ec2.sh
never_connected run-mutants-ec2.sh
check "and terminates it: no work is on it yet" "$(logged terminate-instances)" yes

# kept_box: the box, its key and its group are all left alone.
kept_box() { check "$1" "$(count terminate-instances)$(count delete-security-group)$(count delete-key-pair) $(held state)" "000 gateway-bench-key.pem $IID.known_hosts $IID.pem"; }

scene mutants-unreachable
printf '1\nrc=\n' > "$FX/mutants.1"
run run-mutants-ec2.sh
kept_box "a box that stops answering ssh is left running, with its key and group"
check "and the run is not a success" "$(nonzero "$RC")" yes
check "the way back to it is printed" "$(said "watch-mutants.sh $IID $IP")" yes
check "with the time it has left" "$(said "$IID shuts itself down 720 minutes after launch")" yes
check "and how to let a new address in" "$(said 'authorize-security-group-ingress --group-id sg-0123 --protocol tcp --port 22 --cidr')" yes

for answer in running error; do
  scene "mutants-unreachable-$answer"
  printf '1\nrc=\n' > "$FX/mutants.1"
  [ "$answer" = running ] && echo running > "$FX/state" || { echo 'RequestLimitExceeded' > "$FX/state"; echo 1 > "$FX/state.rc"; }
  run run-mutants-ec2.sh
  kept_box "and so is one of which EC2 says '$(cat "$FX/state")'"
done

# ended: EC2 says that the box is over; its id may already be unknown.
ended() { if [ "$1" = unknown ]; then echo 'error: InvalidInstanceID.NotFound' > "$FX/state"; echo 1 > "$FX/state.rc"; echo 1 > "$FX/terminate-instances.rc"; else echo "$1" > "$FX/state"; fi; }
for how in terminated unknown; do
  scene "mutants-box-ended-$how"
  printf '1\nrc=\n' > "$FX/mutants.1"; ended "$how"
  run run-mutants-ec2.sh
  check "a box that EC2 already ended ($how) leaves no key or group behind" \
    "$(nonzero "$RC")$(count delete-security-group)$(count delete-key-pair)$(held state | grep -c "$IID.pem")$(said 'TERMINATE FAILED')" yes110no
done

scene mutants-interrupt-unread
printf '1\nrc=\n' > "$FX/mutants"
touch "$FX/mutants.2.unread"; echo TERM > "$FX/mutants.2.signal"
run_unread run-mutants-ec2.sh
check "an interrupt that ended the reader of the output too still terminates the box and cleans up" \
  "$RC$(count terminate-instances)$(count delete-security-group)$(count delete-key-pair)" 143111

scene mutants-unread
printf '0\nrc=0\n' > "$FX/mutants"; touch "$FX/mutants.1.unread"
run_unread run-mutants-ec2.sh
check "a run whose reader is gone still brings its report home" "$RC$(count terminate-instances) $(held "results/mutants/$IID")" "01 mutants.log outcomes.json"

scene mutants-lost-before-the-pull
printf '0\nrc=0\n' > "$FX/mutants"
echo 1 > "$FX/report.rc"; echo 255 > "$FX/reachable.2.rc"
run run-mutants-ec2.sh
kept_box "a finished run whose box cannot be reached for the report is left running"

scene mutants-no-report
printf '0\nrc=1\n' > "$FX/mutants"
echo 1 > "$FX/report.rc"
run run-mutants-ec2.sh
check "a reachable box that has no report is terminated" "$(nonzero "$RC")$(logged terminate-instances)" yesyes

scene mutants-interrupted-launch
rm "$FX/launch"; echo INT > "$FX/launch.signal"; echo 130 > "$FX/launch.rc"
: > "$FX/bykey.1"; echo "$IID" > "$FX/bykey"
run run-mutants-ec2.sh
check "a box launched as Ctrl-C arrived is found by its key name" "$(grep -cE 'key-name,Values=engine-mutants-[0-9-]+ .*Values=pending,running ' "$CALLS")" 2
check "and terminated" "$(logged "terminate-instances --instance-ids $IID")" yes
check "before its group and key are deleted" "$(grep -oE 'terminate-instances|wait instance-terminated|delete-[a-z-]+' "$CALLS" | tr '\n' ' ')" \
  "terminate-instances wait instance-terminated delete-security-group delete-key-pair "

scene mutants-interrupted-launch-unknown
rm "$FX/launch"; echo INT > "$FX/launch.signal"; echo 130 > "$FX/launch.rc"
echo 1 > "$FX/bykey.rc"
run run-mutants-ec2.sh
check "a launch that could not be looked up is said to be possibly running" "$(grep -cE 'may be running .*engine-mutants-[0-9]+-[0-9]+-[0-9]+' "$FX/out")" 1

scene mutants-interrupted-group
: > "$FX/sg"; echo INT > "$FX/sg.signal"; echo 130 > "$FX/sg.rc"
run run-mutants-ec2.sh
check "a group whose creation was cut short is named" "$(grep -cE 'security group engine-mutants-[0-9]+-[0-9]+-[0-9]+ may exist' "$FX/out")" 1
check "and no box is looked for before a launch" "$(count key-name,Values=)" 0

scene mutants-hangup
printf '1\nrc=\n' > "$FX/mutants"
echo HUP > "$FX/mutants.signal"; echo HUP > "$FX/terminate-instances.signal"
run run-mutants-ec2.sh
check "a closed terminal ends the run as a signal" "$RC" 129
check "and a second one does not cut the cleanup short" "$(count terminate-instances)$(count delete-security-group)$(count delete-key-pair)" 111

scene mutants-terminate-failed
printf '0\nrc=0\n' > "$FX/mutants"
echo 1 > "$FX/terminate-instances.rc"
run run-mutants-ec2.sh
check "a failed terminate is announced" "$(said "TERMINATE FAILED for $IID")" yes

scene mutants-baseline-broken
printf '0\nrc=4\n' > "$FX/mutants"
run run-mutants-ec2.sh
check "a failed mutants run is a failure" "$(nonzero "$RC")$(said 'exit=4')" yesyes

scene mutants-killed
printf '0\nrc=\n' > "$FX/mutants"
run run-mutants-ec2.sh
check "a mutants run that recorded no status is a failure" "$(nonzero "$RC")" yes

scene watch-mutants-clean
printf '0\nrc=0\n' > "$FX/mutants"
echo key > "$REPO/state/$IID.pem"
run watch-mutants.sh "$IID" "$IP"
trusts_first watch-mutants.sh
check "the runner's group and key go once the box is gone" "$(grep -oE 'terminate-instances|wait instance-terminated|delete-.*' "$CALLS" | tr '\n' ' ')" \
  "terminate-instances wait instance-terminated delete-security-group --group-id sg-0123 delete-key-pair --key-name $RUN "
check "and so does the local key, but not the shared one" "$(held state)" "gateway-bench-key.pem $IID.known_hosts"
check "a finished run succeeds and its box is terminated" "$RC$(logged terminate-instances)" 0yes
check "the report goes to the run's own directory" "$(held "results/mutants/$IID")" "mutants.log outcomes.json"
no_bare_aws

scene watch-mutants-failed
printf '0\nrc=70\n' > "$FX/mutants"
run watch-mutants.sh "$IID" "$IP"
check "a failed mutants run is a failure" "$(nonzero "$RC")$(said 'exit=70')" yesyes

scene watch-mutants-untrusted
echo 1 > "$FX/trust.rc"
run watch-mutants.sh "$IID" "$IP"
check "a box it could not authenticate is not terminated" "$(nonzero "$RC")$(logged terminate-instances)" yesno
check "and how to let a new address in is printed" "$(said 'authorize-security-group-ingress --group-id sg-0123 --protocol tcp --port 22 --cidr')" yes

scene watch-mutants-shared-key
printf '0\nrc=0\n' > "$FX/mutants"
box engine-mutants gateway-bench-key gateway-bench-sg
run watch-mutants.sh "$IID" "$IP"
check "a shared key and group are never deleted" "$(logged terminate-instances)$(count ' delete-')$(held state | grep -c gateway-bench-key)" yes01

scene watch-mutants-shared-group
printf '0\nrc=0\n' > "$FX/mutants"
box engine-mutants "$RUN" default
run watch-mutants.sh "$IID" "$IP"
check "nor is a group of another name beside the runner's key" "$(count delete-security-group)$(count delete-key-pair)" 01

scene watch-mutants-delete-failed
printf '0\nrc=0\n' > "$FX/mutants"
echo 1 > "$FX/delete-security-group.rc"; echo 1 > "$FX/delete-key-pair.rc"
run watch-mutants.sh "$IID" "$IP"
check "a group and a key it could not delete are named" "$(said "could not delete security group sg-0123")$(said "could not delete key pair $RUN")" yesyes

scene watch-mutants-terminate-failed
printf '0\nrc=0\n' > "$FX/mutants"
echo 1 > "$FX/terminate-instances.rc"
run watch-mutants.sh "$IID" "$IP"
check "a failed terminate is announced and keeps the key and group" "$(said "TERMINATE FAILED for $IID")$(count ' delete-')" yes0

for reached in never once; do
  scene "watch-mutants-reached-$reached"
  [ "$reached" = never ] || printf '1\nrc=\n' > "$FX/mutants.1"
  echo key > "$REPO/state/$IID.pem"
  run watch-mutants.sh "$IID" "$IP"
  kept_box "a box reached $reached over ssh and then lost is left running"
  check "and the way back to it is printed" "$(said "watch-mutants.sh $IID $IP")$(said "$IID shuts itself down")$(said 'authorize-security-group-ingress --group-id sg-0123')" yesyesyes
done

for how in terminated unknown; do
  scene "watch-mutants-box-ended-$how"
  echo key > "$REPO/state/$IID.pem"; ended "$how"
  run watch-mutants.sh "$IID" "$IP"
  check "a box that EC2 already ended ($how) leaves no key or group behind" \
    "$(nonzero "$RC")$(count delete-security-group)$(count delete-key-pair)$(held state | grep -c "$IID.pem")$(said 'TERMINATE FAILED')" yes110no
done

scene watch-mutants-box-ended-before
box engine-mutants "$RUN" None; ended terminated; echo 1 > "$FX/trust.rc"
run watch-mutants.sh "$IID" "$IP"
check "a group that EC2 no longer lists with the box is named" "$(count delete-security-group)$(count delete-key-pair)$(said "security group $RUN may still exist")" 01yes

scene watch-mutants-interrupt-unread
printf '1\nrc=\n' > "$FX/mutants"
touch "$FX/mutants.2.unread"; echo TERM > "$FX/mutants.2.signal"
run_unread watch-mutants.sh "$IID" "$IP"
check "an interrupt that ended the reader of the output too still terminates the box and cleans up" \
  "$RC$(count terminate-instances)$(count delete-security-group)$(count delete-key-pair)" 143111

scene watch-mutants-hangup
printf '1\nrc=\n' > "$FX/mutants"
echo HUP > "$FX/mutants.2.signal"; echo HUP > "$FX/terminate-instances.signal"
run watch-mutants.sh "$IID" "$IP"
check "a closed terminal ends the watch as a signal" "$RC" 129
check "and a second one does not cut the cleanup short" "$(count terminate-instances)$(count delete-security-group)$(count delete-key-pair)" 111

scene watch-mutants-other-box
box gateway-bench-busbar gateway-bench-key gateway-bench-sg
printf '0\nrc=0\n' > "$FX/mutants"
run watch-mutants.sh "$IID" "$IP"
check "a box that is not a mutants box is refused" "$(nonzero "$RC")$(said "not a mutants box")" yesyes
check "and neither connected to nor terminated" "$(grep -cE '^(ssh|rsync) ' "$CALLS")$(count terminate-instances)" 00

if [ "$fail" -eq 0 ]; then echo "watchers_test.sh: PASS"; else echo "watchers_test.sh: FAIL"; fi
exit "$fail"
