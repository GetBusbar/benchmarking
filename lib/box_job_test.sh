#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Drives run-on-ec2.sh's box job, fan-out loop and teardown with ssh, scp, rsync, git, python3 and AWS
# stubbed: which snapshot counts as this run's, when a box is really gone, which boxes get terminated,
# and which failures abort the field.
#
# It runs the SHIPPED code: everything from `teardown()` to the trap lines, and everything from the
# box-qualification settings to the end of the script. Only the AWS key/SG setup and the publish
# helpers above it are replaced. No network, no AWS.
#
# Run: bash lib/box_job_test.sh   (needs bash 5.1+, like the launch path itself)
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SRC="$ROOT/run-on-ec2.sh"
fail=0
check(){ if [ "$2" = "$3" ]; then echo "ok   - $1"; else echo "FAIL - $1: got [$2] want [$3]"; fail=1; fi; }
has(){ grep -qF -- "$2" "$1" 2>/dev/null && echo yes || echo no; }

work="$(mktemp -d)"
trap 'chmod -R u+w "$work"; rm -rf "$work"' EXIT
# The boxes are in us-east-2 (the AWS stub) while this shell says otherwise, as when a Keychain region wins.
export AWS_DEFAULT_REGION=eu-west-1; unset OTB_AWS_REGION AWS_REGION
export SC="$work/sc" FIELD="$work/field"
bin="$work/bin"; mkdir -p "$bin"

# ── the shipped code ──────────────────────────────────────────────────────────────────────────────
awk '/^teardown\(\) \{/{p=1} /^pids=\(\)/{p=0} p' "$SRC" > "$work/teardown.sh"
awk '/^BENCH_QUALIFY="/{p=1} /^log "fanning out/{p=0} p' "$SRC" > "$work/job.sh"
awk '/^log "fanning out/{p=1} p' "$SRC" > "$work/loop.sh"
grep '^unit_slug() ' "$SRC" > "$work/slug.sh"
for f in teardown job loop slug; do
  [ -s "$work/$f.sh" ] || { echo "FAIL - could not extract the $f code from run-on-ec2.sh"; exit 1; }
done

cat > "$work/field.sh" <<'E'
set -uo pipefail
HERE="$FIELD" RUN_ID=run1 KNOWN_HOSTS="$FIELD/kh" AMI=ami-1 ITYPE=m7g.4xlarge KEYNAME=key KEYFILE="$FIELD/key.pem"
SG=sg-1 SGNAME=sgname BENCH_STATE_DIR="$FIELD/state" CREATED_KEY=1 CREATED_SG=1 BENCH_COMMIT=c0ffee BENCH_ENGINE_COMMIT=c0ffee BENCH_ENGINE_DIRTY=0
BENCH_RIG_DIR="$FIELD/rig" ARCH=arm64 HW_LABEL=hw PUBLISH=1 PUBLISH_REMOTE=origin PUBLISH_BRANCH=main RSYNC_SSH=ssh
BENCH_MAX_MIN="${BENCH_MAX_MIN:-720}" HARVEST_GRACE_MIN=120 OTB_QUALIFY_BASELINE=100
SSHOPT=(-o Stub=yes)
log(){ echo "[log] $*"; }
publish_gateway(){ printf '%s' "$2" > "$SC/$1.published"; return "$(cat "$SC/$1.publish_rc" 2>/dev/null || echo 0)"; }
publish_lock_acquire(){ return 0; }; publish_lock_release(){ return 0; }
push_with_rebase(){ echo "push $1" >> "$SC/git.log"; return 0; }
GATEWAYS=("$@"); CELL_MODE=0; for u in "$@"; do [[ "$u" == *@* ]] && CELL_MODE=1; done
BENCH_CELL_OUT="$FIELD/results/cells/run1"
# Simulated time: a sleep inside a box job, and a slow remote call (the ssh stub), advance that box's clock,
# and SECONDS reads it. A sleep that returned at once and moved nothing would hide what a limit really counts.
unset SECONDS; SECONDS=0
sleep(){ [ -n "${iid:-}" ] || return 0; local c="$SC/$gw.clock"; echo $(( $(cat "$c" 2>/dev/null || echo 0) + $1 )) > "$c"; SECONDS="$(cat "$c")"; }
source "$WORK/slug.sh"; source "$WORK/teardown.sh"; pids=()
if [ "$MODE" = job ]; then source "$WORK/job.sh"; bench_gateway "$1"; exit $?; fi
trap teardown EXIT; trap '_on_signal 130' INT; trap '_on_signal 143' TERM
source "$WORK/job.sh"; source "$WORK/loop.sh"
E

# ── the stubs. A box is `box-<gw>`, its instance `i-<gw>`; its behaviour is files under $SC. ──────
stub(){ { echo '#!/usr/bin/env bash'; cat; } > "$bin/$1"; chmod +x "$bin/$1"; }
stub pkill <<'E'
exec /usr/bin/env -i PATH=/usr/bin:/bin pkill "$@"
E
stub mv <<'E'
case "$*" in *box-qualify/kept-*) [ -e "$SC/mark_rename_fails" ] && exit 1 ;; esac
exec /bin/mv "$@"
E
stub scp <<<'case "$*" in *box-qualify-preflight*) exit 1 ;; *benchmarking/rig/*) [ ! -e "$SC/rig_copy_fails" ] ;; esac'
stub git <<'E'
echo "$*" >> "$SC/git.log"
case "$*" in
  *ls-tree*) p="$*"; p="${p##* -- }"; p="${p%% *}/definition.json"
             case "$*" in *--name-only*) echo "$p" ;; *) printf '100644 blob abc\t%s\n' "$p" ;; esac ;;
  *"diff --cached --quiet"*) exit 1 ;;
esac
exit 0
E
stub python3 <<'E'
echo "$*" >> "$SC/python.log"
case "$*" in *json.dump*box.json*) exit "$(cat "$SC/boxjson_rc" 2>/dev/null || echo 0)" ;;
  *history/append.py*) ls "$SC/live" | grep -c . > "$SC/live_at_append"
    [ ! -e "$SC/term_at_append" ] || kill -TERM "$PPID" ;; esac
exit 0
E
stub ssh <<'E'
gw="$*"; gw="${gw#*ubuntu@box-}"; gw="${gw%% *}"; cmd="$*"; cmd="${cmd#*ubuntu@box-"$gw"}"
case "$cmd" in
  *'printf "DONE'*)
    n=$(( $(cat "$SC/$gw.n" 2>/dev/null || echo 0) + 1 )); echo "$n" > "$SC/$gw.n"
    t="$(sed -n "${n}p" "$SC/$gw.poll")"; [ -n "$t" ] || t="$(tail -1 "$SC/$gw.poll")"
    late="$(cat "$SC/$gw.slow" 2>/dev/null || echo 0)"
    case "$t" in NAP) t=SSHFAIL; late=18000 ;; esac   # this machine slept 5 h and its network is not back yet
    echo $(( $(cat "$SC/$gw.clock" 2>/dev/null || echo 0) + late )) > "$SC/$gw.clock"
    echo "$t" > "$SC/$gw.cur"
    case "$t" in
      SSHFAIL) exit 255 ;;
      UPON\ *) set -- $t   # UPON <file> <reply>: hold this box until <file> is there
        for _ in $(seq 1 200); do [ -e "$SC/$2" ] && break; /bin/sleep 0.05; done; shift 2; t="$*" ;;
    esac
    case "$t" in DONE*)
      [ ! -e "$SC/$gw.disk_breaks" ] || chmod a-w "$FIELD/results/box-qualify"
      [ ! -e "$SC/$gw.log_breaks" ] || { rm -f "$FIELD/results/fanout-$gw.log"; mkdir "$FIELD/results/fanout-$gw.log"; } ;;
    esac
    printf '%s\n' "${t//|/$'\n'}" ;;
  ' true') [ "$(cat "$SC/$gw.cur" 2>/dev/null)" != SSHFAIL ] ;;
  *BOX_QUALIFICATION_FAILED*) exit 1 ;;
  *systemd/shutdown/scheduled*) [ ! -e "$SC/$gw.no_timer" ] ;;
  *'shutdown -h'*) [ ! -e "$SC/$gw.no_rearm" ] || exit 255; echo "$gw $cmd" >> "$SC/shutdown.log" ;;
  *'cat > '*|*'tar -xf'*) cat >/dev/null ;;
esac
E
stub rsync <<'E'
for d in "$@"; do :; done
case "$*" in
  *box-*:*/results/snapshots/*)
    gw="$*"; gw="${gw#*ubuntu@box-}"; gw="${gw%%:*}"
    touch "$SC/$gw.pulling"
    [ ! -e "$SC/$gw.rsync_hangs" ] || { for _ in $(seq 1 200); do /bin/sleep 0.05; done; exit 12; }
    [ -e "$SC/$gw.rsync_fail" ] && exit "$(cat "$SC/$gw.rsync_fail")"
    mkdir "$d" 2>/dev/null; [ -d "$d" ] || exit 11
    cp -p "$SC/$gw.snaps/"* "$d" 2>/dev/null; exit 0 ;;
esac
exit 23
E
stub bench-aws <<'E'
echo "$*" >> "$SC/aws.log"
id="$*"; id="${id#*--instance-ids }"; id="${id%% *}"
case "$*" in
  *run-instances*) t="$*"; t="${t#*gateway-bench-}"; t="${t%%\"*}"; touch "$SC/live/i-$t"
    case "$*" in *AvailabilityZone*) printf 'i-%s\nus-east-2b\n' "$t" ;; *) echo "i-$t" ;; esac ;;
  *terminate-instances*) for a in "$@"; do case "$a" in i-*) rm -f "$SC/live/$a" ;; esac; done ;;
  *PublicIpAddress*) echo "box-${id#i-}" ;;
  *State.Name*)
    s="$(cat "$SC/${id#i-}.state" 2>/dev/null || echo running)"
    case "$s" in
      ERROR) echo "benchmark AWS request failed: RequestLimitExceeded" >&2; exit 1 ;;
      NOTFOUND) echo "benchmark AWS request failed: InvalidInstanceID.NotFound" >&2; exit 1 ;;
      *) echo "$s" ;;
    esac ;;
  *key-name*) ls "$SC/live" | grep -c . ;;
  *tag:run*running,pending*|*tag:run*) ls "$SC/live" ;;
esac
exit 0
E

box(){ # gw poll-replies...   a fresh box: its replies, and one finished snapshot
  local gw="$1"; shift
  printf '%s\n' "$@" > "$SC/$gw.poll"; mkdir -p "$SC/$gw.snaps"
  echo '{}' > "$SC/$gw.snaps/result_${gw}_2026-12-27.json"
}
reset(){ chmod u+w "$FIELD/results/box-qualify" 2>/dev/null; rm -rf "$SC" "$FIELD"; mkdir -p "$SC/live" "$FIELD/results/snapshots" "$FIELD/results/history" "$FIELD/rig"; : > "$SC/aws.log"; : > "$SC/git.log"; }
go(){ # mode unit...   -> $rc, output in $out
  local mode="$1"; shift; out="$work/out"
  MODE="$mode" WORK="$work" PATH="$bin:$PATH" bash "$work/field.sh" "$@" > "$out" 2>&1; rc=$?
}
snaps="$FIELD/results/snapshots"; bq="$FIELD/results/box-qualify"
marks(){ (cd "$bq" && ls | grep -E '^(pending|kept)-' | tr '\n' ' '); }
rescue(){ grep "KEPT RUNNING: i-$1 " "$2" 2>/dev/null | grep "OTB_AWS_REGION=us-east-2 .*harvest $1\$" | grep -c '120 min.* UTC'; }   # gw file
yes_if(){ [ "$@" ] && echo yes || echo no; }
runs(){ local i; for i in $(seq 1 "$1"); do echo "RUNNING|[cell_$i/36]"; done; }   # that many polls, a new cell in each

# ── which snapshot is this run's ──────────────────────────────────────────────────────────────────
reset; box alpha RUNNING "DONE 0"
echo '{}' > "$snaps/result_alpha_2026-11-01.json"; echo '{}' > "$snaps/result_alpha_2026-12-01.json"
go job alpha
check "a clean run succeeds" "$rc" 0
check "only the snapshot on the box is recorded as this run's" "$(cat "$bq/measured-files-run1.txt")" "$snaps/result_alpha_2026-12-27.json"
check "the qualification band never judges an older snapshot" "$(grep -c 'box_band.py.*2026-1[12]-01' "$SC/python.log")" 0
check "nothing but this run's snapshot is published" "$(cat "$SC/alpha.published")" "$snaps/result_alpha_2026-12-27.json"

reset; box alpha RUNNING "DONE 0"
cp "$SC/alpha.snaps/"* "$snaps/"
go job alpha
check "a snapshot another tool already copied here still counts as this run's" "$rc" 0
check "and is recorded" "$(cat "$bq/measured-files-run1.txt")" "$snaps/result_alpha_2026-12-27.json"

reset; box alpha "DONE 0"; rm "$SC/alpha.snaps/"*
echo '{}' > "$snaps/result_alpha_2026-12-01.json"
go job alpha
check "a box with no snapshot fails, whatever is on disk here" "$rc" 1
check "and says so" "$(has "$out" "NO FRESH SNAPSHOT for alpha")" yes
check "and is terminated" "$(ls "$SC/live")" ""

reset; box alpha "DONE 1"
echo '{}' > "$snaps/result_alpha_2026-12-01.json"
go job alpha
check "an INCOMPLETE run sets aside its own snapshot only" "$(ls "$FIELD/results/incomplete" 2>/dev/null)|$(ls "$snaps")" "result_alpha_2026-12-27.json|result_alpha_2026-12-01.json"

# ── is the box gone, or only the path to it ───────────────────────────────────────────────────────
for state in running ERROR; do
  reset; box alpha RUNNING SSHFAIL SSHFAIL SSHFAIL "DONE 0"; echo "$state" > "$SC/alpha.state"
  go job alpha
  check "ssh drops for three polls while EC2 answers '$state': the run is kept and finishes" "$rc" 0
done
for state in terminated shutting-down stopping stopped NOTFOUND; do
  reset; box alpha RUNNING SSHFAIL; echo "$state" > "$SC/alpha.state"
  go job alpha
  check "EC2 confirms '$state': the wait ends at the first failed poll" "$rc|$(cat "$SC/alpha.n")" "1|2"
done

# ── the time limits ───────────────────────────────────────────────────────────────────────────────
reset; box alpha RUNNING; echo 120 > "$SC/alpha.slow"
BENCH_STALL_MIN=60 go job alpha
t="$(cat "$SC/alpha.clock")"
check "a 60 min stall limit fires after 60 min, however slow each poll is" "$rc|$(has "$out" STALLED)|$(yes_if "$t" -ge 3600 -a "$t" -le 3900)" "1|yes|yes"
check "and a box that answers but makes no progress is terminated" "$(ls "$SC/live")" ""

reset; box alpha RUNNING NAP "RUNNING|[cell 2/36] openai>openai: served" "DONE 0"
go job alpha
check "this machine sleeping for 5 h does not end a run whose box answers again" "$rc" 0

for state in running ERROR; do
  reset; box alpha RUNNING SSHFAIL; echo "$state" > "$SC/alpha.state"; box beta $(runs 30) "DONE 0"
  BENCH_STALL_MIN=5 go field alpha beta
  check "no ssh at the stall limit while EC2 answers '$state': the box may have finished, so it is kept" "$(ls "$SC/live")|$(has "$out" STALLED)" "i-alpha|yes"
  check "with its rescue command ($state)" "$(yes_if "$(rescue alpha "$out")" -gt 0)|$(rescue alpha "$bq/kept-run1-i-alpha")" "yes|1"
  check "without aborting the field ($state)" "$(has "$out" "FIELD ABORT")|$(cat "$bq/measured-run1.txt")" "no|beta"
  check "and without cutting short a run that may still be going ($state)" "$(has "$SC/shutdown.log" alpha)" no
  check "and the run ends non-zero, naming it ($state)" "$(yes_if "$rc" -ne 0)|$(grep -c 'NOT PULLED.*alpha' "$out")" "yes|1"
done
reset; box alpha RUNNING SSHFAIL
BENCH_STALL_MIN=100000 BENCH_MAX_MIN=30 go field alpha
check "the same at the overall limit" "$(ls "$SC/live")|$(has "$out" "hit max wait")" "i-alpha|yes"
reset; box alpha RUNNING SSHFAIL; touch "$SC/alpha.no_timer"
BENCH_STALL_MIN=5 go field alpha
check "but a box whose own shutdown timer was never confirmed is terminated" "$(ls "$SC/live")|$(has "$out" "FIELD ABORT")" "|yes"

# ── a finished box whose snapshot could not be pulled ─────────────────────────────────────────────
reset; box alpha "DONE 0"; echo 12 > "$SC/alpha.rsync_fail"
go field alpha
check "a failed pull of a finished run is a failure" "$([ "$rc" -ne 0 ] && echo yes)" yes
check "the box is left running for harvest" "$(ls "$SC/live")|$(grep -c 'terminate-instances.*i-alpha' "$SC/aws.log")" "i-alpha|0"
check "its own shutdown timer is re-armed" "$(has "$SC/shutdown.log" "shutdown -h +120")" yes
check "its mark holds the whole rescue text, with the region the box is in" "$(marks)|$(rescue alpha "$bq/kept-run1-i-alpha")" "kept-run1-i-alpha |1"
check "a kept box is named at the end and does not abort" "$(grep -c 'NOT PULLED.*alpha' "$out")|$(has "$out" "FIELD ABORT")" "1|no"
check "the operator is told which box, how to rescue it and when it goes" \
  "$(grep 'harvest alpha' "$out" | grep -c 'i-alpha.*120 min')" "$(grep -c 'harvest alpha' "$out")"
check "the message is there at all" "$([ "$(grep -c 'harvest alpha' "$out")" -gt 0 ] && echo yes)" yes
check "the key and security group it needs are kept" "$(grep -cE 'delete-key-pair|delete-security-group|wait instance-terminated' "$SC/aws.log")" 0

reset; box alpha "DONE 0"; echo 23 > "$SC/alpha.rsync_fail"
go field alpha
check "rsync's 'some files were not written' after a finished run is a failed pull, not an empty box" "$(ls "$SC/live")" i-alpha

reset; box alpha "DONE 126"; echo 23 > "$SC/alpha.rsync_fail"
go field alpha
check "the same code from a run that never measured is an empty box, and it is terminated" "$(ls "$SC/live")|$(has "$out" "NO FRESH SNAPSHOT")" "|yes"

reset; box alpha "DONE 1"; echo 12 > "$SC/alpha.rsync_fail"
go field alpha
check "a FAILED run's box is still terminated when its pull fails" "$(ls "$SC/live")" ""

reset; box alpha "DONE 0"; echo 12 > "$SC/alpha.rsync_fail"; box beta $(runs 40) "DONE 0"
go field alpha beta
check "a kept box does not stop its peers, which finish and are terminated" "$(ls "$SC/live")|$(cat "$bq/measured-run1.txt")" "i-alpha|beta"
check "and the run still ends non-zero" "$(yes_if "$rc" -ne 0)" yes

reset; box alpha "DONE 0"; echo 12 > "$SC/alpha.rsync_fail"
go field 'alpha@openai>openai'
check "a per-cell box is kept the same way" "$(ls "$SC/live")|$(yes_if "$rc" -ne 0)|$(grep -c 'NOT PULLED.*alpha@openai>openai' "$out")" "i-alpha|yes|1"

reset; box alpha "DONE 0"; echo 12 > "$SC/alpha.rsync_fail"; touch "$SC/alpha.no_timer" "$SC/alpha.no_rearm"
go field alpha
check "a finished box whose timer nobody could confirm is kept, with a warning to end it by hand" "$(ls "$SC/live")|$(yes_if "$(grep -c 'WARNING.*i-alpha.*yourself' "$out")" -gt 0)" "i-alpha|yes"

# Nothing between "it finished" and "its snapshot is here" may end a finished box: not a broken disk or log
# here, not a peer's failure, not a Ctrl-C.
reset; box alpha "DONE 0"; echo 12 > "$SC/alpha.rsync_fail"; touch "$SC/alpha.disk_breaks"
go field alpha
if [ -w "$bq" ]; then echo "skip - running as root, so a read-only directory cannot stand in for a broken disk"; else
  check "no mark can be written: the box is kept all the same, with its key and group" "$(ls "$SC/live")|$(grep -cE 'delete-key-pair|delete-security-group' "$SC/aws.log")" "i-alpha|0"
  check "and its rescue text is on the terminal" "$(yes_if "$(rescue alpha "$out")" -gt 0)" yes
fi
reset; box alpha "DONE 0"; echo 12 > "$SC/alpha.rsync_fail"; touch "$SC/alpha.log_breaks"
go field alpha
check "the fanout log cannot be written: the box is kept all the same" "$(ls "$SC/live")" i-alpha

for renames in yes no; do
  reset; box alpha "DONE 0"; touch "$SC/alpha.rsync_hangs"; box beta "UPON alpha.pulling DONE 1"
  [ "$renames" = yes ] || touch "$SC/mark_rename_fails"
  go field alpha beta
  check "a peer aborts the field during the pull (the mark can be renamed: $renames): the finished box is kept, the peer is not" \
    "$rc|$(has "$out" "FIELD ABORT")|$(ls "$SC/live")" "1|yes|i-alpha"
  check "teardown says so and leaves the key and security group ($renames)" \
    "$(yes_if "$(rescue alpha "$out")" -gt 0)|$(grep -cE 'delete-key-pair|delete-security-group' "$SC/aws.log")" "yes|0"
done
reset; box alpha "DONE 0"; touch "$SC/alpha.rsync_hangs"; box beta RUNNING; out="$work/out"
MODE=field WORK="$work" PATH="$bin:$PATH" BENCH_STALL_MIN=100000 bash "$work/field.sh" alpha beta > "$out" 2>&1 & pid=$!
for _ in $(seq 1 200); do [ -e "$SC/alpha.pulling" ] && break; /bin/sleep 0.05; done; kill -TERM "$pid"; wait "$pid"; rc=$?
check "an interrupt during the pull: the finished box is kept, the running one is not" "$rc|$(ls "$SC/live")" "143|i-alpha"
check "no mark is left for the box that was terminated" "$(marks)" "kept-run1-i-alpha "

for how in "" mark_rename_fails; do
  reset; box alpha "DONE 0"; [ -z "$how" ] || touch "$SC/$how"
  go field alpha
  check "once the snapshot is here the box is terminated and nothing is kept${how:+ ($how)}" \
    "$rc|$(ls "$SC/live")|$(marks)|$(grep -c 'delete-security-group' "$SC/aws.log")" "0|||1"
done

# ── a per-cell box whose identity file cannot be written ──────────────────────────────────────────
reset; box alpha "DONE 0"; echo 1 > "$SC/boxjson_rc"
go job 'alpha@openai>openai'
check "a box is terminated by its own job when box.json cannot be written" "$rc|$(ls "$SC/live")" "1|"
check "its identity names the region it is in, not this shell's default" "$(grep 'json.dump.*box.json' "$SC/python.log" | grep -oE 'us-east-2|eu-west-1')" us-east-2

# ── the rig copy ──────────────────────────────────────────────────────────────────────────────────
reset; box alpha "DONE 0"; touch "$SC/rig_copy_fails"
go job alpha
check "a failed rig copy is said in the fanout log" "$rc|$(grep -c '\[alpha\] RIG COPY FAILED' "$FIELD/results/fanout-alpha.log")" "1|1"

# ── what aborts the field ─────────────────────────────────────────────────────────────────────────
reset; box alpha "DONE 0"; echo 1 > "$SC/alpha.publish_rc"
box beta "UPON alpha.published RUNNING" $(runs 40) "DONE 0"
go field alpha beta
check "a publish-only failure does not abort the field" "$(has "$out" "FIELD ABORT")" no
check "the other gateway finishes" "$(sort "$bq/measured-run1.txt" | tr '\n' ' ')" "alpha beta "
check "the run still exits non-zero" "$rc" 1
check "and names what was not published" "$(grep -c 'NOT PUBLISHED.*alpha' "$out")" 1

reset; box alpha "DONE 0"; box beta "UPON alpha.published DONE 1"
go field alpha beta
check "a failed run aborts the field" "$rc|$(has "$out" "FIELD ABORT")" "1|yes"
check "every box is terminated" "$(ls "$SC/live")" ""
check "the finished gateway still gets its history line" "$(grep 'append.py' "$SC/python.log")" "$FIELD/history/append.py $snaps/result_alpha_2026-12-27.json"
check "and the history is pushed" "$(has "$SC/git.log" "push final publish")" yes
check "the boxes are terminated before the history is written" "$(cat "$SC/live_at_append" 2>/dev/null)" 0

reset; box alpha "DONE 0"; box beta "UPON alpha.published DONE 1"; touch "$SC/term_at_append"
go field alpha beta
check "after an abort's teardown the history push can be interrupted again" "$rc|$(has "$SC/git.log" "push final publish")|$(ls "$SC/live")" "143|no|"

reset; box alpha "DONE 75"
go field alpha
check "a box refused by qualification still exits 75" "$rc" 75
reset; box alpha "DONE 0"
go field alpha
check "a clean field exits 0 and terminates its box" "$rc|$(ls "$SC/live")" "0|"
check "a clean field cleans up its key and security group" "$(grep -cE 'delete-key-pair|delete-security-group' "$SC/aws.log")" 2

if [ "$fail" -eq 0 ]; then echo "box_job_test.sh: PASS"; else echo "box_job_test.sh: FAIL"; fi
exit "$fail"
