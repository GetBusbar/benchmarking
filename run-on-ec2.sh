#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (C) 2026 Busbar Inc and contributors
#
# One-click, FAIR-BY-ISOLATION: launch ONE fresh Graviton box PER GATEWAY, all in parallel, each from
# a fresh copy of THIS repo. Every gateway is measured on a pristine machine - no chance one gateway's
# leftover page cache, disk, or docker state skews the next. Same total cost as a single sequential box
# (N boxes for ~1/N the wall-clock), and much faster end to end.
#
#   run-on-ec2.sh                                   # all gateways, one box each, in parallel
#   run-on-ec2.sh <name> <name>                     # a subset, one box each
#
# Requires the Keychain SDK credential, boto3, ssh, rsync. Each box is m7g.4xlarge (16 real Graviton3 cores): the
# gateway-under-test is pinned to 4 cores (= an m7g.xlarge, the class AIGatewayBench uses); the mock +
# load generator get 6 cores each, so the harness can never steal cycles from the gateway. EVERY
# gateway build/pulls itself on its box from the ref pinned in its own gateways/<name>/definition.json.
set -uo pipefail
export PATH="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib:$PATH"
if [ -n "${OTB_AWS_REGION:-}" ]; then export AWS_DEFAULT_REGION="$OTB_AWS_REGION"; fi
# For messages only, in the order lib/aws_sdk.py resolves it. The region may come from the credentials
# alone, with none of these variables set, and a Keychain credential's region outranks AWS_DEFAULT_REGION.
REGION_LABEL="${OTB_AWS_REGION:-${AWS_REGION:-}}"
[ -n "$REGION_LABEL${OTB_AWS_KEYCHAIN_SERVICE:-}" ] || REGION_LABEL="${AWS_DEFAULT_REGION:-}"
REGION_LABEL="${REGION_LABEL:-the default region of the AWS credentials}"
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"   # this repo (benchmarking) root

# Per-invocation run id: every box THIS run launches is tagged run=$RUN_ID, and teardown filters on
# it so a second (or concurrent) invocation never terminates the first run's boxes or pulls the rug on
# its results. The global `kill` subcommand stays the cross-run cleanup.
RUN_ID="${RUN_ID:-$(date +%Y%m%d-%H%M%S)-$$}"
CREATED_KEY=0; CREATED_SG=0   # only delete the shared key/SG on exit if THIS invocation created them

# Box self-terminate safety net: `shutdown -h +N` is the leaked-box backstop, armed at cloud-init
# (minutes before the matrix clock starts, since apt + docker + rsync + gateway build take ~5-10 min
# first) so the box clock leads the matrix clock by that same startup lead. This is the ONLY ceiling on
# a run: the engine has no wall-clock cap of its own, so whatever this says is how long a grid gets.
#
# WHY IT IS 720 AND NOT 480. It was 480, sized for a 36-cell grid at the pace the field ran in 2026-07.
# busbar 1.5.0 measures at ~15-17 min/cell, so its grid needs ~9-10 h, and on 2026-08-02 the box hit
# `shutdown -h` at exactly 8 h with 24 of 36 cells done - the run was over before it started and nobody
# compared the ETA to the box's own lifetime. A ceiling only protects against a LEAKED box; sizing it
# under the work it is meant to survive turns the cost net into the thing that kills the measurement.
# So: keep it comfortably above the slowest grid the field runs, and let `watch-busbar.sh` be the thing
# that shouts when a run's ETA crosses it. Raise it further, do not lower it, for a slower entrant.
BENCH_MAX_MIN="${BENCH_MAX_MIN:-720}"
# How long a FINISHED box keeps itself alive so its results can still be pulled. The boot-time
# backstop is sized for the work; this one is sized for the harvest, and the box swaps to it as soon as
# it writes `.run-done`. Bounded, so a forgotten box still cannot bleed cost indefinitely.
HARVEST_GRACE_MIN="${HARVEST_GRACE_MIN:-120}"

# WHAT THE BOXES MEASURE, resolved ONCE for the whole run.
#
# Every box clones this repo at this exact commit. Resolving per box would let a push mid-run split
# the field across two revisions and publish them beside each other as though they were comparable.
# The default is the orchestrator's own HEAD, which must be pushed: a commit that exists only here
# cannot be cloned, and that failure is loud rather than silently measuring something else.
BENCH_REPO="${BENCH_REPO:-$(git -C "$(dirname "${BASH_SOURCE[0]}")" remote get-url origin)}"
BENCH_COMMIT="${BENCH_COMMIT:-$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse HEAD 2>/dev/null)}"

# `kill` and `harvest` stop cost and rescue data. Neither launches anything or stamps anything, so
# none of the launch gates below (dirty tree, unpushed commit, ENGINE_PIN tag/tree proofs) may stand
# between the operator and them: a dirty checkout mid-incident must not be what keeps boxes billing.
_NOGATE=0
case "${1:-}" in kill|--kill|harvest) _NOGATE=1 ;; esac

if [ "$_NOGATE" = 0 ]; then
  # The fan-out waits with `wait -n -p` (bash 5.1). An older bash fails that call AFTER the boxes are
  # launched, reads it as "all jobs finished", and tears the fleet down.
  if [ "$(( BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] ))" -lt 501 ]; then
    echo "REFUSING: launching needs bash 5.1 or newer (this is $BASH_VERSION); only 'kill' and 'harvest' work on an older one" >&2
    exit 1
  fi
  : "${BENCH_RIG_DIR:?Set BENCH_RIG_DIR to the verified CI artifact directory}"
  for _f in engine-commit SHA256SUMS; do
    [ -r "$BENCH_RIG_DIR/$_f" ] && continue
    echo "REFUSING: BENCH_RIG_DIR=$BENCH_RIG_DIR has no readable $_f (it must hold otb-*, mock-*, engine-commit and SHA256SUMS)" >&2
    exit 1
  done
fi

# ── LAUNCH PRECONDITIONS: two git facts, checked before a single box is created ───────────────────
#
# Both failures below happened on 2026-07-30, back to back, and each cost a full fan-out:
#
#   DIRTY TREE   Two agents held uncommitted edits when the run launched, so the snapshots recorded
#                `engine.commit=<sha> with uncommitted edits`. C8 rejected the whole board on arrival
#                - correctly, because a commit that does not describe the working tree does not
#                identify the instrument, and an unidentifiable instrument is not reproducible. The
#                measurement itself was fine; it was simply unusable.
#
#   UNPUSHED     HEAD was committed but not pushed. Every box fetches the harness BY SHA from origin,
#                so all 14 died with `FETCH FAILED (rc=22)` about ninety seconds in. The comment above
#                already said the commit "must be pushed" and that the failure is loud - it is, but it
#                is loud AFTER fourteen instances exist and have been paid for.
#
# Both are one git command. Checking them here turns two lost fan-outs into two lines of output. Skip
# with BENCH_SKIP_PREFLIGHT=1 for a deliberate experiment on a local revision.
if [ "$_NOGATE" = 0 ] && [ -z "${BENCH_SKIP_PREFLIGHT:-}" ]; then
  _here="$(dirname "${BASH_SOURCE[0]}")"
  # An unresolvable commit is not a reason to skip the checks: it is the first failure they exist for.
  if [ -z "$BENCH_COMMIT" ]; then
    echo "PREFLIGHT FAILED: could not resolve the commit to measure (git rev-parse HEAD failed and BENCH_COMMIT is unset)." >&2
    exit 1
  fi
  # DIRTY MEANS WHAT `BENCH_ENGINE_DIRTY` MEANS, not something stricter.
  #
  # This checked a bare `status --porcelain`, but the stamp it is protecting (BENCH_ENGINE_DIRTY, in
  # THE ENGINE STAMP block below) is computed as `status --porcelain -- . ':(exclude)results'` - the
  # repo has already decided that churn under results/ does NOT make `engine.commit` unidentifiable. Without that exclusion the preflight refused
  # exactly the state the script itself creates: a `PUBLISH=0` run leaves results uncommitted BY DESIGN
  # ("results are still pulled and left in the working tree for the operator to inspect"), and
  # regenerating charts writes PNGs there. A gate that blocks its own documented workflow gets disabled,
  # and then it protects nothing.
  # A git that cannot answer is not a clean tree.
  if ! _pf_status="$(git -C "$_here" status --porcelain -- . ':(exclude)results' 2>&1)"; then
    echo "PREFLIGHT FAILED: git status failed, so the tree cannot be shown clean: $_pf_status" >&2
    exit 1
  fi
  if [ -n "$_pf_status" ]; then
    echo "PREFLIGHT FAILED: the harness tree is DIRTY outside results/, so \`engine.commit\` would not identify what ran." >&2
    echo "  C8 rejects a board measured on a dirty tree - it is not reproducible. Commit or stash first:" >&2
    git -C "$_here" status --short -- . ':(exclude)results' 2>/dev/null | sed 's/^/    /' >&2
    exit 1
  fi
  # CHECK THE COMMIT THE BOXES ACTUALLY FETCH, which is $BENCH_COMMIT and NOT necessarily HEAD.
  #
  # This tested HEAD while printing $BENCH_COMMIT in the failure, so the two could differ. That is not
  # cosmetic: BENCH_COMMIT is an overridable env var, and the dangerous direction passes the gate -
  # `BENCH_COMMIT=<local unpushed sha>` with a pushed HEAD would sail through here and then kill all
  # fourteen boxes with FETCH FAILED ninety seconds in, which is the precise failure this exists to
  # prevent. The harmless direction (an older pushed BENCH_COMMIT under an unpushed HEAD) was refused.
  if ! git -C "$_here" branch -r --contains "$BENCH_COMMIT" 2>/dev/null | grep -q .; then
    echo "PREFLIGHT FAILED: BENCH_COMMIT ($BENCH_COMMIT) is not on any remote branch." >&2
    echo "  Every box receives the committed source archive; publish its SHA to $BENCH_REPO before launching" >&2
    echo "  a commit that exists only on this machine. Push it first (or set BENCH_COMMIT to a pushed sha)." >&2
    exit 1
  fi
fi

# ── INCREMENTAL PER-GATEWAY PUBLISH (matrix-sole-source) ──────────────────────────────────────────
# Each gateway's entire benchmark is one atomic matrix run, and gateways publish independently: we
# commit + push each gateway's result the moment its box finishes cleanly (DONE, all suites pulled,
# promote guard passed), rather than the operator publishing everything by hand at the end. The board
# fills in gateway-by-gateway; deploy-website.yml regenerates data.json from all committed results/ on
# every push to main. `run-on-ec2.sh busbar` re-runs and publishes only busbar, following the same path.
#
# PUBLISH gates the auto-push. Default ON for the field run; set PUBLISH=0 for a local/dry run so a
# development run never pushes. When off, results are still pulled and left uncommitted in the working
# tree for the operator to inspect and publish by hand.
PUBLISH="${PUBLISH:-1}"
# Branch to push results to. Defaults to the checked-out branch; note the public board (deploy-website.yml)
# deploys from `main` only, so a run from any other branch publishes nowhere until it is merged.
# Overridable for a test branch.
PUBLISH_BRANCH="${PUBLISH_BRANCH:-$(git -C "$HERE" rev-parse --abbrev-ref HEAD 2>/dev/null || echo main)}"
PUBLISH_REMOTE="${PUBLISH_REMOTE:-origin}"
# What is checked out now: a branch ref, or "detached". A publish commits to and pushes whatever is checked
# out when a box finishes, which can be hours from here.
LAUNCH_REF="$(git -C "$HERE" symbolic-ref -q HEAD 2>/dev/null || echo detached)"
# on_launch_ref <tag> <log_fn>: 0 while the checkout is still on LAUNCH_REF, else say so and return 1.
on_launch_ref() {
  local _now; _now="$(git -C "$HERE" symbolic-ref -q HEAD 2>/dev/null || echo detached)"
  [ "$_now" = "$LAUNCH_REF" ] && return 0
  "$2" "$1 publish: REFUSED - this run was launched from $LAUNCH_REF and $HERE is now on $_now, whose commits would be pushed to $PUBLISH_REMOTE/$PUBLISH_BRANCH with the results. The results are on disk: switch back and publish them by hand"
  return 1
}
# Serialize all git operations across the parallel per-gateway boxes: commit + push touch the shared
# index/refs, so two boxes finishing at once would race (one's `git add` sees the other's half-staged
# tree, or two concurrent pushes collide). A single lock dir makes publish strictly one-at-a-time.
#
# Keyed on the checkout path ($HERE), not on RUN_ID: two invocations against the same working tree
# (e.g. a field run still finishing while an operator re-runs one gateway) must contend for the SAME
# lock, since they would otherwise `git add`/`git commit`/`git rebase`/`git push` against the same
# index and HEAD concurrently.
PUBLISH_LOCK="${TMPDIR:-/tmp}/gateway-bench-publish-$(printf '%s' "$HERE" | tr -c 'A-Za-z0-9' '_').lock"

# push_with_rebase <tag> <log_fn>: fetch/rebase-then-push, retried in a bounded loop. Other checkouts and
# merges move the same branch during a run of many hours, so we fetch
# the remote tip and rebase our local commit(s) onto it before each push, retrying up to 5 times (re-fetch
# and re-rebase each pass) to survive a ref that moves again between our fetch and our push. MUST be
# called while holding the publish lock (callers already do). Prints via $2, returns 0 on a successful
# push, 1 if all attempts failed (commit stays local, logged loudly, never stranded silently).
# Conflict safety: each gateway commits only its OWN result paths, so a rebase rarely conflicts. We rebase
# with -X theirs so the rebase can never halt mid-way leaving a detached, conflicted, un-pushable state; a
# genuine conflict is logged loudly rather than stranding the publish. During a rebase, "ours" is the
# upstream being replayed onto and "theirs" is the local commit being replayed, so `-X theirs` keeps our
# freshly-committed side on overlap, the desired outcome for per-gateway result JSON (this run's fresh
# result wins). For the append-only results/history/*.jsonl it would drop the lines upstream appended, so
# .gitattributes gives those merge=union, which overrides -X and keeps both sides.
push_with_rebase() {
  local _tag="$1" _log="$2" _attempt=0 _max=5
  while [ "$_attempt" -lt "$_max" ]; do
    _attempt=$((_attempt+1))
    on_launch_ref "$_tag" "$_log" || return 1
    # Pull the remote tip in and replay our local commit(s) on top. Non-interactive; -X theirs so an
    # overlapping commit never aborts the rebase.
    if ! git -C "$HERE" fetch "$PUBLISH_REMOTE" "$PUBLISH_BRANCH" >/dev/null 2>&1; then
      "$_log" "$_tag publish: fetch $PUBLISH_REMOTE/$PUBLISH_BRANCH FAILED (attempt $_attempt/$_max) - retrying"
      sleep 3; continue
    fi
    # `git rebase` refuses to start with a dirty tracked file ("cannot rebase: You have unstaged
    # changes."). All bench_gateway jobs share ONE repo at $HERE, and the incremental pull loops
    # `mv -f` a fresh results/matrix/<other>.json over a previously-committed tracked file outside the
    # publish lock, so while this box holds the lock and rebases, a peer box can leave an unstaged
    # tracked change that would otherwise abort our rebase. `-c rebase.autostash=true` stashes the
    # peer's unstaged change before the rebase and pops it after (autostash is unset globally/locally on
    # the rig, so set it per invocation rather than depend on repo config).
    if ! _rebase_err="$(git -C "$HERE" -c rebase.autostash=true rebase -X theirs "$PUBLISH_REMOTE/$PUBLISH_BRANCH" 2>&1)"; then
      # Distinguish a GENUINE merge conflict (a rebase is left in progress - .git/rebase-merge exists)
      # from a start-time refusal. With autostash on, the "unstaged changes" refusal no longer happens,
      # but if a stash POP fails after a clean rebase the tree can carry a conflicted stash - either way,
      # if a rebase is mid-flight abort it to a clean pushable HEAD; else it never started, so nothing to
      # abort. Both retry (a transient peer-dirty state clears on the next pass).
      local _gitdir; _gitdir="$(git -C "$HERE" rev-parse --git-dir 2>/dev/null)"
      if [ -d "$HERE/$_gitdir/rebase-merge" ] || [ -d "$HERE/$_gitdir/rebase-apply" ] || [ -d "$_gitdir/rebase-merge" ] || [ -d "$_gitdir/rebase-apply" ]; then
        git -C "$HERE" rebase --abort >/dev/null 2>&1 || true
        "$_log" "$_tag publish: rebase onto $PUBLISH_REMOTE/$PUBLISH_BRANCH CONFLICTED (attempt $_attempt/$_max) - aborted rebase, retrying"
      else
        "$_log" "$_tag publish: rebase could not start (attempt $_attempt/$_max; likely a peer's unstaged results write - autostash should absorb it): ${_rebase_err%%$'\n'*} - retrying"
      fi
      sleep 3; continue
    fi
    if git -C "$HERE" push "$PUBLISH_REMOTE" "HEAD:$PUBLISH_BRANCH" >/dev/null 2>&1; then
      return 0
    fi
    # Push rejected - the ref moved again between our fetch and our push. Loop to re-fetch + re-rebase.
    "$_log" "$_tag publish: push rejected (ref moved; attempt $_attempt/$_max) - re-fetch + rebase + retry"
    sleep 3
  done
  "$_log" "$_tag publish: push to $PUBLISH_REMOTE/$PUBLISH_BRANCH FAILED after $_max attempts (commit is local; retry by hand or re-run)"
  return 1
}

# ── serialize the publish critical section ──────────────────────────────────────────────────────
# The Darwin orchestrator has no util-linux `flock`, so the mkdir spin-lock is the live publish path on
# it. On a timeout, abort (return non-zero, counted as a publish issue) rather than proceeding unlocked.
# The cleanup rmdir only fires when this publish owns the lock, verified by a unique per-publish token
# written into the lockdir (RUN_ID:tag:BASHPID:random, distinct per publish subshell), so one holder can
# never rmdir a peer's lock out from under it. flock stays the fast path where available (Linux boxes /
# any host with util-linux).
#
# Usage:  publish_lock_acquire "<tag>" <log_fn>  || return 1   # (subshell: `exit 1`)
#         ... critical section ...
#         publish_lock_release
# Sets PUBLISH_LOCK_FD (flock path) or PUBLISH_LOCK_OWNED=1 + PUBLISH_LOCK_TOKEN (mkdir path) for release.
publish_lock_acquire() {
  local _tag="$1" _log="$2" _rand
  PUBLISH_LOCK_FD=""; PUBLISH_LOCK_OWNED=0; PUBLISH_LOCK_TOKEN=""
  _rand="$(od -An -N8 -tx1 /dev/urandom | tr -d ' \n')" || return 1
  PUBLISH_LOCK_TOKEN="${RUN_ID:-run}:${_tag}:${BASHPID:-$$}:${_rand}"
  # Python's kernel flock is available on macOS and Linux. The inherited descriptor
  # keeps the lock alive after the helper exits, and SIGKILL releases it automatically.
  if ! { exec 9>>"$PUBLISH_LOCK"; }; then
    "$_log" "$_tag publish: cannot open publish lock $PUBLISH_LOCK"
    return 1
  fi
  if ! python3 "$HERE/lib/publish_lock.py" 9 "${PUBLISH_LOCK}.d" "$PUBLISH_LOCK_TOKEN" "${PUBLISH_LOCK_TIMEOUT:-600}"; then
    exec 9>&-
    "$_log" "$_tag publish: could not acquire the publish lock; refusing unlocked publication"
    return 1
  fi
  PUBLISH_LOCK_FD=9; PUBLISH_LOCK_OWNED=1
}

publish_lock_release() {
  if [ "${PUBLISH_LOCK_OWNED:-0}" = 1 ]; then
    local _owner=""; _owner=$(cat "${PUBLISH_LOCK}.d/token" 2>/dev/null || echo "")
    if [ -n "${PUBLISH_LOCK_TOKEN:-}" ] && [ "$_owner" = "$PUBLISH_LOCK_TOKEN" ]; then
      rm -f "${PUBLISH_LOCK}.d/token" 2>/dev/null || true
      rmdir "${PUBLISH_LOCK}.d" 2>/dev/null || true
    fi
    PUBLISH_LOCK_OWNED=0; PUBLISH_LOCK_TOKEN=""
  fi
  if [ -n "${PUBLISH_LOCK_FD:-}" ]; then
    exec 9>&-
    PUBLISH_LOCK_FD=""
  fi
}

# `run-on-ec2.sh kill` - terminate every gateway-bench box IN ONE REGION right now, reliably. Uses xargs so the
# instance IDs are split into separate args: piping `--output text` straight into `--instance-ids`
# passes one tab-joined blob, which AWS rejects as InvalidInstanceID.Malformed and silently no-ops. Run
# this if a run is ever interrupted and you want a guaranteed cleanup.
if [[ "${1:-}" == "kill" || "${1:-}" == "--kill" ]]; then
  echo "terminating all gateway-bench instances in $REGION_LABEL ..."
  # EVERY STEP'S FAILURE IS REPORTED AND MAKES THE EXIT NON-ZERO. This used to discard the describe
  # error and the terminate output, print "done" and exit 0, so expired credentials terminated nothing
  # while the operator (or a wrapper) believed the fleet was gone.
  _kill_rc=0
  if ! _kill_ids="$(bench-aws ec2 describe-instances --filters "Name=tag:purpose,Values=gateway-bench" \
      "Name=instance-state-name,Values=running,pending,stopping,stopped" \
      --query 'Reservations[].Instances[].InstanceId' --output text)"; then
    echo "KILL FAILED: describe-instances failed (see above) - NOTHING was terminated" >&2
    exit 1
  fi
  _kill_ids="$(printf '%s\n' "$_kill_ids" | tr '\t' '\n' | grep -E '^i-' || true)"
  if [ -n "$_kill_ids" ]; then
    printf '%s\n' "$_kill_ids" | xargs -n 25 bench-aws ec2 terminate-instances --output text --instance-ids >/dev/null \
      || { echo "KILL: terminate-instances reported a failure (see above)" >&2; _kill_rc=1; }
  fi
  left=$(bench-aws ec2 describe-instances --filters "Name=tag:purpose,Values=gateway-bench" \
    "Name=instance-state-name,Values=running,pending" --query 'length(Reservations[].Instances[])' --output text) || left=""
  echo "done - running/pending remaining: ${left:-?}"
  echo "  (checked $REGION_LABEL only; repeat with OTB_AWS_REGION=<region> for each other region a run used)"
  case "${left:-?}" in 0) : ;; *) echo "KILL: could not confirm every box is gone (remaining: ${left:-?})" >&2; _kill_rc=1 ;; esac
  # Local side of an interrupted run: stray per-gateway fanout logs, cached rig binaries (in case the
  # next run needs a different arch or a fresh rig), and any left-behind pull-staging files. None of
  # this is committed data - real results only ever land via a promote-guarded mv - so it is always
  # safe to clear.
  rm -f "$HERE"/results/fanout-*.log
  rm -f "$HERE"/results/*/.incoming-*.json "$HERE"/results/config/.incoming-*.txt
  rm -rf "$HERE"/bin
  echo "local cleanup: fanout logs, cached rig binaries, and pull-staging files cleared"
  exit "$_kill_rc"
fi

# ── ARCHITECTURE: the easy flip ───────────────────────────────────────────────────────────────────
# ARCH=arm64 (default) runs the whole field on Graviton (m7g); ARCH=x86 runs it on Intel (m7i). One
# knob picks the instance family AND the matching Ubuntu AMI. Every gateway builds/pulls for that arch
# on its own box, and the arch is recorded INSIDE each result JSON ("arch": …) so runs from different
# arches never get confused. NOTE: results paths are NOT arch-namespaced (they are results/<suite>/<gw>.json
# for every arch), so a back-to-back run on the other arch OVERWRITES the file; the arch tag inside the
# JSON is the dedupe key. To keep both arches' data, copy results/ aside between the two runs.
ARCH="${ARCH:-arm64}"

# ── THE ENGINE STAMP ──────────────────────────────────────────────────────────────────────────────
# Every box in a field run must measure with the SAME harness, because a defect in the instrument is
# a defect in all thirteen columns at once. Captured HERE, once, from the tree that is about to be
# rsynced, and carried to each box as an env var: the copy that lands on the box has no .git, so it
# cannot work its own commit out. The engine records it in each snapshot, and the site's C8 check refuses a
# board whose snapshots disagree.
#
# A DIRTY TREE IS RECORDED AS DIRTY. Uncommitted edits mean the commit does not identify what ran, so
# the run is marked non-reproducible rather than being filed under a commit it does not match. The
# site's C8 check refuses to publish a dirty run, which is right: nobody can reproduce it.
#
# results/ IS EXCLUDED, because it holds this run's own OUTPUT. A whole field run was stamped dirty -
# and correctly refused by C8 - because the operator had created results/runlog-<stamp>/ to record
# the run's provenance before launching it. The directory that existed to make the run reproducible
# was the thing that marked it irreproducible. Run artefacts cannot change what the engine does, so
# they cannot make a commit stop identifying it.
#
# Everything else still counts, including UNTRACKED files: a new gateways/<name>/ directory is
# untracked and absolutely does change what runs.
# THE STAMP MUST NAME THE COMMIT THE BOXES ACTUALLY RAN, which is $BENCH_COMMIT - the tree they fetch
# by `git ls-tree` - and NOT this machine's HEAD.
#
# These are the same value only when BENCH_COMMIT is left to default. Override it to pin a run to an
# older engine (the whole point of pinning: re-measure lagging gateways on the harness the rest of the
# board already used) and the two diverge silently: the boxes build the pinned tree and the artifact is
# stamped with whatever the operator's checkout happened to be sitting on.
#
# That is not cosmetic. The engine stamp is C8's entire input. On 2026-08-03 thirteen gateways were
# re-measured pinned to 80030c2f specifically so the board would be ONE instrument; they were stamped
# 7fd350ed - a local commit that touched no engine file - and the board concluded it was mixed and
# blanked the one row that was genuinely on the pinned engine. The measurements were right and the
# label was wrong, which is the worst shape of this bug: nothing looks broken, and the conclusion is
# inverted. A stamp that can name a commit the run never used is not provenance.
#
# BUT THE ENGINE IS `engine/` AND `mock/`, NOT THE REPOSITORY.
#
# Deriving the engine stamp from the tree commit says "any commit is a new instrument", and that is
# false in the direction that costs the most. A commit that bumps one gateway's pinned version -
# aisix v0.5.0 -> v0.7.0, busbar 1.5.1 -> 1.5.2 - changes what that ONE gateway is, and changes the
# harness not at all. Under the old rule re-measuring that gateway stamped a commit nobody else on
# the board carried, so C8 called a board mixed that was not mixed, and the only way to publish the
# new version was to re-run all fourteen. That is a five-hundred-dollar accounting error: the board
# would have been re-measuring an instrument that had not moved, to fix a label that was wrong.
#
# So the two are separate values. BENCH_COMMIT is the TREE the boxes fetch (gateway pins, configs,
# harness scripts). BENCH_ENGINE_COMMIT is the INSTRUMENT, and it may lag the tree - that is the
# normal case, because gateway updates land after an engine freeze and the whole point of the freeze
# is that they do not disturb it.
#
# The decoupling is only safe if it is PROVEN rather than asserted, so when the two differ the engine
# subtrees must be byte-identical. Git object ids are content hashes, so this is a proof, not a diff
# read by a model or a human: identical tree ids mean identical bytes in every file underneath. If
# they differ by so much as a comment the run is refused, because then the pinned binary genuinely is
# not this tree's engine and the stamp would be the same lie in a new place.
BENCH_COMMIT="${BENCH_COMMIT:-$(git -C "$HERE" rev-parse HEAD 2>/dev/null || echo '')}"
# The frozen instrument, from ENGINE_PIN - so the common case (a gateway version bump, re-measured
# against the board's engine) needs nothing passed on the command line. Falling back to the tree
# commit keeps a repo without the file working exactly as before.
_engine_pin=""; _engine_tag=""
if [ -r "$HERE/ENGINE_PIN" ]; then
  read -r _engine_pin _engine_tag _ < "$HERE/ENGINE_PIN" || true
  # A PIN THAT DOES NOT PARSE IS REFUSED, NOT IGNORED. Clearing it silently fell back to the tree
  # commit, so a CRLF or an uppercase sha quietly switched the frozen-instrument check off.
  case "$_engine_pin" in
    "") echo "WARNING: ENGINE_PIN is present but empty - falling back to the tree commit as the engine" >&2; _engine_tag="" ;;
    *[!0-9a-f]*)
      if [ "$_NOGATE" = 0 ]; then
        echo "REFUSING: ENGINE_PIN's first field '$_engine_pin' is not a lowercase hex commit id." >&2
        echo "  Fix the file (no CRLF, no uppercase); the pin is the instrument's identity and is not guessed." >&2
        exit 1
      fi
      _engine_pin=""; _engine_tag="" ;;
  esac
fi
# THE TAG IS A LABEL AND THE SHA IS THE AUTHORITY, so a moved tag is caught rather than followed.
# Annotated tags resolve to a tag OBJECT, not a commit, so the deref is required - without it this
# compares a tag id against a commit id and refuses every single time.
# A tag that does not resolve here cannot be checked at all. The SHA stays the authority, so this is
# said loudly rather than refused (a clone without tags must still be able to run the pinned engine).
if [ "$_NOGATE" = 0 ] && [ -n "$_engine_tag" ] && ! git -C "$HERE" rev-parse -q --verify "refs/tags/$_engine_tag" >/dev/null 2>&1; then
  echo "WARNING: ENGINE_PIN names tag $_engine_tag, which does not resolve in this checkout - the label is UNVERIFIED (git fetch --tags to check it); the commit $_engine_pin remains the authority" >&2
fi
if [ "$_NOGATE" = 0 ] && [ -n "$_engine_tag" ] && git -C "$HERE" rev-parse -q --verify "refs/tags/$_engine_tag" >/dev/null 2>&1; then
  _tag_commit="$(git -C "$HERE" rev-parse "refs/tags/${_engine_tag}^{commit}" 2>/dev/null || echo '')"
  if [ "$_tag_commit" != "$_engine_pin" ]; then
    echo "REFUSING: ENGINE_PIN names tag $_engine_tag, but that tag no longer points at the pinned commit." >&2
    echo "  ENGINE_PIN commit : $_engine_pin" >&2
    echo "  $_engine_tag resolves to : ${_tag_commit:-<unresolvable>}" >&2
    echo "  A tag was moved. Restore it, or update ENGINE_PIN deliberately and re-run the whole board." >&2
    exit 1
  fi
fi
BENCH_ENGINE_COMMIT="${BENCH_ENGINE_COMMIT:-${_engine_pin:-$BENCH_COMMIT}}"
if [ "$_NOGATE" = 0 ] && [ -n "$BENCH_ENGINE_COMMIT" ] && [ "$BENCH_ENGINE_COMMIT" != "$BENCH_COMMIT" ]; then
  for _sub in engine mock Cargo.toml Cargo.lock .cargo rust-toolchain.toml; do
    # --verify -q prints nothing for a path absent from the commit; a bare rev-parse echoes its
    # argument first, so two absences would compare as different strings.
    _tree_sub="$(git -C "$HERE" rev-parse --verify -q "${BENCH_COMMIT}:${_sub}" 2>/dev/null || echo 'absent')"
    _eng_sub="$(git -C "$HERE" rev-parse --verify -q "${BENCH_ENGINE_COMMIT}:${_sub}" 2>/dev/null || echo 'absent')"
    if [ "$_tree_sub" != "$_eng_sub" ]; then
      # Only these cfg(test)-gated fixtures are exempt; release source and build
      # inputs still have to match the commit recorded by the frozen binary.
      if [ "$_sub" = engine ] && git -C "$HERE" diff --quiet "$BENCH_ENGINE_COMMIT" "$BENCH_COMMIT" -- engine ':!engine/src/tests/manifest_real_field_tests.rs' ':!engine/src/tests/suite_tests.rs' ':!engine/src/tests/run_tests.rs'; then
        echo "[pin] only cfg(test) fixtures changed; frozen release sources are unchanged"
        continue
      fi
      echo "REFUSING: $_sub/ differs between the tree this run fetches and the engine it claims." >&2
      echo "  tree   $BENCH_COMMIT -> $_sub = $_tree_sub" >&2
      echo "  engine $BENCH_ENGINE_COMMIT -> $_sub = $_eng_sub" >&2
      echo "  BENCH_ENGINE_COMMIT may only lag BENCH_COMMIT while the harness itself is untouched." >&2
      echo "  Rebuild the rig release from the engine you intend to measure on, and pin to that." >&2
      exit 1
    fi
  done
  echo "[pin] tree ${BENCH_COMMIT:0:12}, engine ${BENCH_ENGINE_COMMIT:0:12} - release engine/mock sources and build inputs match"
fi
# Same predicate as the PREFLIGHT dirty check above. A git status that FAILS is recorded as dirty: an
# unreadable tree is not evidence of a clean one, and dirty=false is the claim C8 trusts.
if ! _eng_status="$(git -C "$HERE" status --porcelain -- . ':(exclude)results' 2>/dev/null)" || [ -n "$_eng_status" ]; then BENCH_ENGINE_DIRTY=1; else BENCH_ENGINE_DIRTY=0; fi
export BENCH_COMMIT BENCH_ENGINE_COMMIT BENCH_ENGINE_DIRTY
case "$ARCH" in
  arm64|aarch64|graviton)
    ARCH=arm64
    # 4xlarge (16 cores): the gateway-under-test still gets EXACTLY 4 pinned cores (the fair,
    # comparable basis - perf/RPS/memory are unchanged vs the old 2xlarge), but the mock + load
    # generator get 6 cores each instead of 2. At 2 cores the mock topped out ~48k frames/sec, so a
    # 1024-stream sweep (~51k fps needed) saturated the MOCK, not the gateway, and mock-late frames
    # showed up as gateway "stalls". With 6 mock cores the ceiling is ~3x, so the high-concurrency
    # streaming rungs measure the gateway, not the rig.
    ITYPE="${ITYPE:-m7g.4xlarge}"
    SSM="/aws/service/canonical/ubuntu/server/24.04/stable/current/arm64/hvm/ebs-gp3/ami-id"
    CPU_LABEL="Graviton3" ;;
  x86|x86_64|amd64|intel)
    ARCH=x86
    ITYPE="${ITYPE:-m7i.4xlarge}"
    SSM="/aws/service/canonical/ubuntu/server/24.04/stable/current/amd64/hvm/ebs-gp3/ami-id"
    case "$ITYPE" in
      m7a.*) CPU_LABEL="AMD EPYC (Genoa)" ;;
      *)     CPU_LABEL="Intel (Sapphire Rapids)" ;;
    esac ;;
  amd|epyc|m7a)
    ARCH=x86
    ITYPE="${ITYPE:-m7a.4xlarge}"
    SSM="/aws/service/canonical/ubuntu/server/24.04/stable/current/amd64/hvm/ebs-gp3/ami-id"
    CPU_LABEL="AMD EPYC (Genoa)" ;;
  *) echo "unknown ARCH='$ARCH' (use arm64, x86, or amd)"; exit 2 ;;
esac
if [ "$_NOGATE" = 0 ]; then
  python3 "$HERE/lib/verify_rig.py" "$BENCH_RIG_DIR" "$BENCH_ENGINE_COMMIT" "$ARCH" || exit 1
fi

# THE BOX HAS NO HISTORY, SO THE ORCHESTRATOR HANDS IT ONE.
#
# The engine qualifies its box by driving the mock directly and comparing against a rolling baseline
# of previous observations, which it reads from the results directory. That is right where the engine
# runs beside the record; in the field it does not. Every gateway gets a fresh instance that fetches
# its manifest and the rig and nothing else, so that directory is empty, the baseline is absent, and
# the qualification SEEDS instead of judging - which is what every snapshot in results/ shows, on
# every box, for every gateway, since the check was written. An inert guard: a box running well under
# the field's rate would have seeded a fresh baseline, passed, and had a whole gateway column
# measured on it.
#
# The observation is the RIG's own loopback throughput at a fixed concurrency, not the gateway's, so
# the baseline pools across ALL gateways rather than being per gateway: it is the box being
# qualified, and the boxes are identical by construction. Median, so one anomalous past box cannot
# move it. Empty (and skipped) when there is no history yet, which is exactly the first run.
#
# THE ENGINE'S OWN ADMISSION RULE (suite.rs qualify_history_on_disk): only a record whose
# rig.box_qualify.outcome is "pass" or "seed" contributes, and only a numeric observed_rps. A grep of
# every "observed_rps" took failed boxes' observations too (dragging the median toward the boxes the
# gate exists to reject) and read an unmeasured `null` as an empty value that awk counted as 0.
OTB_QUALIFY_BASELINE=""
if [ "$_NOGATE" = 0 ]; then
  OTB_QUALIFY_BASELINE="$(python3 "$HERE/lib/qualification_baseline.py" "$HERE" "$BENCH_RIG_DIR" "$BENCH_ENGINE_COMMIT" "$ARCH" "$ITYPE")" || exit 1
fi

if [ -n "$OTB_QUALIFY_BASELINE" ]; then
  export OTB_QUALIFY_BASELINE
  echo "box qualification baseline: ${OTB_QUALIFY_BASELINE} rps (instrument-matched control/history)"
elif [ "$_NOGATE" = 0 ] && [ "${BENCH_ALLOW_SEED:-0}" != 1 ]; then
  # A field without an instrument-matched calibration would let every box "seed" and pass, so the
  # qualification would judge nothing. Calibrate the exact binaries first (results/calibrations).
  echo "REFUSING: no calibration or history matches engine $BENCH_ENGINE_COMMIT and these exact binaries; box qualification would judge nothing. Calibrate first, or set BENCH_ALLOW_SEED=1 deliberately." >&2
  exit 1
else
  echo "box qualification: no prior observations, this run seeds the baseline"
fi

# THE CORE SPLIT BELOW (gateway 0-3, loadgen 4-9, mock 10-15) AND THIS LABEL BOTH ASSUME A 4xlarge
# (16 vCPUs). An ITYPE override to any other size would pin onto CPUs that do not exist (or leave
# cores idle) while the snapshot still claimed "16 cores / 64 GB", so it is refused, and the memory
# figure is claimed only for the two instance types it is true of.
case "$ITYPE" in
  *.4xlarge) ;;
  *) [ "$_NOGATE" = 1 ] || { echo "REFUSING: ITYPE=$ITYPE - the core split (0-3 / 4-9 / 10-15) and the published hardware label require a 16-vCPU *.4xlarge" >&2; exit 2; } ;;
esac
# The known 4xlarge types keep the exact string published snapshots carry (gen-data picks
# the board's hardware stamp by frequency, so a reworded label would split it).
case "$ITYPE" in m7g.4xlarge|m7i.4xlarge|m7a.4xlarge) _HW_SIZE="16 cores / 64 GB" ;; *) _HW_SIZE="16 vCPUs, memory not asserted" ;; esac
HW_LABEL="AWS ${ITYPE} (${CPU_LABEL}, ${_HW_SIZE}). Gateway-under-test pinned to 4 cores (the comparable basis); mock and load generator on 6 cores each so the mock never bottlenecks the streaming sweep. Ubuntu 24.04. One dedicated box per gateway."
# LONG-LIVED STATE DOES NOT LIVE IN $TMPDIR, BECAUSE THE OS REAPS IT MID-RUN.
#
# On 2026-07-30 macOS purged this directory DURING a ten-hour field run and took two things with it:
#   - the ssh PRIVATE KEY, after which the last running box was unreachable. AWS never re-issues a
#     private key, so its results were nearly stranded on a machine scheduled to self-terminate;
#     recovery took EC2 Instance Connect to push a temporary key and re-authorise a fresh one.
#   - the charts virtualenv, which it did not delete outright - it left the directory standing with a
#     gutted pip and a hollow matplotlib, so the final publish logged "matplotlib not importable" and
#     shipped YESTERDAY's charts beside today's numbers.
#
# Neither is temporary data. The keypair is reused across invocations BY DESIGN (see the keypair
# comment below: recreating it invalidates every box a concurrent run launched), and the venv is a
# build cache. $TMPDIR reaps by age, so the longer a run lasts the more likely it is to lose them -
# it fails exactly when the stakes are highest. $BENCH_STATE_DIR is overridable for CI or a sandbox.
BENCH_STATE_DIR="${BENCH_STATE_DIR:-$HOME/.cache/gateway-bench}"
mkdir -p "$BENCH_STATE_DIR" 2>/dev/null || true
KEYNAME="${BENCH_KEY_NAME:-gateway-bench-key}"
case "$KEYNAME" in
  ""|*[!A-Za-z0-9._-]*) echo "REFUSING: invalid BENCH_KEY_NAME='$KEYNAME' (allowed: A-Za-z0-9._-)" >&2; exit 2 ;;
esac
KEYFILE="$BENCH_STATE_DIR/${KEYNAME}.pem"; SGNAME="gateway-bench-sg-$(date +%s)-$$-$RANDOM"
# Migrate a key from the old $TMPDIR location rather than silently minting a new one: a mint deletes
# and recreates the AWS keypair, which would lock us out of any box a run in flight had launched.
if [[ ! -s "$KEYFILE" && -s "${TMPDIR:-/tmp}/${KEYNAME}.pem" ]]; then
  mv "${TMPDIR:-/tmp}/${KEYNAME}.pem" "$KEYFILE" && chmod 600 "$KEYFILE"
fi
KNOWN_HOSTS="$BENCH_STATE_DIR/$SGNAME.known_hosts"
# ServerAlive*: every time limit below is checked BETWEEN ssh calls, so a session whose path silently
# vanished must end itself (here after 2 minutes) or it can outlive the box's harvest window.
SSHOPT=(-o BatchMode=yes -o StrictHostKeyChecking=yes -o "UserKnownHostsFile=$KNOWN_HOSTS" -o ConnectTimeout=12 -o ServerAliveInterval=15 -o ServerAliveCountMax=8 -i "$KEYFILE")
printf -v RSYNC_SSH '%q ' ssh "${SSHOPT[@]}"

# NOTE ON PLACEMENT: `harvest` sits HERE, below KEYFILE/SSHOPT, not up with `kill`. It needs the ssh
# identity to reach a box; `kill` only needs the AWS API and can therefore live earlier. The first
# version of this block was written beside `kill` and would have run every rsync with an empty $SSHOPT
# - the same shape as the dead gates this script's own audit keeps turning up.
# `run-on-ec2.sh harvest [gw ...]` - PULL FROM BOXES A DEAD ORCHESTRATOR LEFT BEHIND.
#
# Every pull in this script lives inside the foreground process that launched the boxes. The boxes do
# not: they run detached under setsid, so they finish the grid and write their snapshots whether or not
# anyone is still listening. If the orchestrator dies - a closed terminal, a slept laptop, a dropped
# SSH session - nothing pulls, and the box's own shutdown timer eventually terminates it with
# DeleteOnTermination=true on the root volume. Finished measurements, deleted on a timer.
#
# That happened on 2026-07-29: four gateways completed 36-cell runs and sat unharvested because the
# publisher had stopped. There was no way to reattach, so they were pulled by hand with ad-hoc rsync.
# This is that recovery, written down: find the live boxes by their shared tag, pull whatever each one
# has on disk, and say plainly what it found. Safe to run at any time, including mid-run - it copies,
# it never terminates, and a partial snapshot is worth having now that the engine writes them
# incrementally.
if [[ "${1:-}" == "harvest" ]]; then
  shift
  want=("$@")
  echo "harvest: looking for gateway-bench boxes in $REGION_LABEL only (OTB_AWS_REGION=<region> selects another) ..."
  # An AWS failure is not "no boxes": saying there is nothing to rescue while finished runs sit on
  # self-terminating boxes is the one wrong answer this command can give.
  if ! rows=$(bench-aws ec2 describe-instances --filters "Name=tag:purpose,Values=gateway-bench" \
    "Name=instance-state-name,Values=running" \
    --query 'Reservations[].Instances[].[Tags[?Key==`Name`]|[0].Value,PublicIpAddress,InstanceId,Tags[?Key==`cell`]|[0].Value]' \
    --output text); then
    echo "HARVEST FAILED: describe-instances failed (see above) - could not look for boxes" >&2
    exit 1
  fi
  rows=$(printf '%s\n' "$rows" | grep -E '^gateway-bench-' || true)
  if [ -z "$rows" ]; then echo "harvest: no running boxes found"; exit 0; fi

  mkdir -p "$HERE/results/snapshots" "$HERE/results/config" "$HERE/results/history"
  found=0; failed=0
  while read -r tag ip iid celltag; do
    [ -n "$ip" ] || continue
    gw="${tag#gateway-bench-}"
    # A per-cell box's lone cell must not land in results/snapshots/, where it would layer onto the
    # board as a scoped re-run: it goes beside its siblings for lib/merge_cells.py instead.
    snapdest="$HERE/results/snapshots"; runlog="$HERE/results/history/$gw.run.log"
    case "${celltag:-None}" in None|'') ;; *) snapdest="$HERE/results/cells/harvest/$gw/$celltag"; mkdir -p "$snapdest"
      runlog="$HERE/results/history/$gw--$celltag.run.log" ;; esac
    # An explicit gateway list narrows it; no list means every box that is up.
    if [ "${#want[@]}" -gt 0 ]; then
      case " ${want[*]} " in *" $gw "*) ;; *) continue ;; esac
    fi
    echo "harvest: $gw at $ip"
    if ! python3 "$HERE/lib/ssh_trust.py" "$iid" "$ip" "$KNOWN_HOSTS"; then
      echo "harvest: host authentication failed for $gw" >&2
      failed=1; continue
    fi
    # `|| true` on each: one unreachable box must not stop the others being rescued, which is the whole
    # point of running this at all. rc=23 is rsync's "source absent" - a box with nothing written yet.
    # The SNAPSHOT pull's status is kept, though: it is the data this command exists to rescue, and a
    # failed pull must be reported as one, not counted as a box "pulled from".
    # Check .run-done BEFORE pulling into results/snapshots/: an unfinished box's mid-run checkpoint
    # must go into results/snapshots-salvage/ so it can never be mistaken for a scoped re-run.
    done_rc=$(ssh -n "${SSHOPT[@]}" ubuntu@"$ip" 'cat ~/benchmarking/.run-done 2>/dev/null' 2>/dev/null || true)
    if [ "$snapdest" = "$HERE/results/snapshots" ] && [ "$done_rc" != "0" ]; then
      snapdest="$HERE/results/snapshots-salvage/$gw"
      mkdir -p "$snapdest"
    fi
    _snap_rc=0
    rsync -az --timeout=60 -e "$RSYNC_SSH" \
      "ubuntu@$ip:~/benchmarking/results/snapshots/result_${gw}_*.json" \
      "$snapdest/" 2>/dev/null || _snap_rc=$?
    rsync -az --timeout=60 -e "$RSYNC_SSH" \
      "ubuntu@$ip:~/benchmarking/results/config/$gw.txt" "$HERE/results/config/" 2>/dev/null || true
    rsync -az --timeout=60 -e "$RSYNC_SSH" \
      "ubuntu@$ip:~/benchmarking/results/history/$gw.jsonl" "$HERE/results/history/" 2>/dev/null || true
    # The run log is the only record of WHY a metric came back absent, and it is not in the snapshot.
    rsync -az --timeout=60 -e "$RSYNC_SSH" \
      "ubuntu@$ip:~/benchmarking/.run.log" "$runlog" 2>/dev/null || true
    n=$(ls -1 "$snapdest"/result_"$gw"_*.json 2>/dev/null | wc -l | tr -d ' ')
    # `grep -c` prints 0 AND exits 1 on no match, so a local `|| echo 0` appended a second 0. Keep
    # grep's own count; "?" only when the box could not be asked at all.
    cells=$(ssh -n "${SSHOPT[@]}" ubuntu@"$ip" 'grep -cE "^\[cell " ~/benchmarking/.run.log 2>/dev/null; true' 2>/dev/null | head -1 | tr -d '\r\n ')
    case "$_snap_rc" in
      0)  echo "harvest: $gw -> $n snapshot(s) on disk, ${cells:-?} cells logged, run-done=${done_rc:-<still running or unreachable>}"
          found=$((found + 1)) ;;
      23) echo "harvest: $gw -> no snapshot on the box yet ($n already on disk here), ${cells:-?} cells logged, run-done=${done_rc:-<still running or unreachable>}" ;;
      *)  echo "harvest: $gw -> SNAPSHOT PULL FAILED (rsync rc=$_snap_rc) - nothing rescued from $ip; the $n file(s) on disk predate this harvest" >&2
          failed=$((failed + 1)) ;;
    esac
  done <<< "$rows"

  echo "harvest: pulled snapshots from $found box(es), $failed failed. Nothing was terminated - use 'run-on-ec2.sh kill' for that."
  echo "harvest: regenerate and check the board before publishing:"
  echo "  node site/gen-data.mjs && node site/check-consistency.mjs && python3 bench-audit.py"
  [ "$failed" -eq 0 ] || exit 1
  exit 0
fi

log(){ echo "[$(date +%H:%M:%S)] $*"; }

# Default field: every gateway with a manifest under gateways/ (discovered from disk, alphabetical;
# same source as run-all.sh - add/remove a dir and both follow). Envoy AI Gateway is absent (k8s-native).
DEFAULT_GATEWAYS=()
for d in "$HERE"/gateways/*/definition.json; do DEFAULT_GATEWAYS+=("$(basename "$(dirname "$d")")"); done
if [[ $# -gt 0 ]]; then GATEWAYS=("$@"); else GATEWAYS=("${DEFAULT_GATEWAYS[@]}"); fi
# PER-CELL UNITS (run-field.py --placement per-cell). An argument `<gw>@<ingress>><egress>[,...]` is one
# box that walks only those cells (OTB_CELLS for that box alone). Its snapshot is pulled into
# $BENCH_CELL_OUT/<gw>/<first cell>/ beside a box.json naming the instance - never into
# results/snapshots/, where a lone cell would layer onto the board as a scoped re-run - and it is not
# published or appended to history here: run-field.py merges a gateway's cells (lib/merge_cells.py)
# into the one snapshot that is.
CELL_MODE=0
for _u in "${GATEWAYS[@]}"; do [[ "$_u" == *@* ]] && CELL_MODE=1; done
if [ "$CELL_MODE" = 1 ] && [ "$_NOGATE" != 1 ]; then
  [ -n "${BENCH_CELL_OUT:-}" ] || { echo "REFUSING: per-cell units need BENCH_CELL_OUT (set by run-field.py --placement per-cell)" >&2; exit 2; }
  for _u in "${GATEWAYS[@]}"; do [[ "$_u" == *@?* ]] || { echo "REFUSING: mixed per-gateway and per-cell arguments ($_u)" >&2; exit 2; }; done
  mkdir -p "$BENCH_CELL_OUT"
elif [ "$_NOGATE" != 1 ] && [ -n "${BENCH_CANDIDATE_IMAGE:-}${BENCH_CANDIDATE_ARCHIVE:-}" ]; then
  # Only the per-cell merge stamps a snapshot as a candidate's; a whole-gateway run would publish it as the gateway's own.
  echo "REFUSING: BENCH_CANDIDATE_IMAGE/BENCH_CANDIDATE_ARCHIVE is set, and this run would publish that image's numbers as the gateway's result. Unset both, or check a candidate with run-field.py --placement per-cell --candidate-image" >&2
  exit 2
fi
# unit_slug <cells>: the tag- and path-safe name of a unit (its first cell; AWS tags cannot hold '>').
unit_slug() { local c="${1%%,*}"; printf '%s' "${c//>/--}"; }

# ── shared AWS setup (key + SG), done once ────────────────────────────────────────────────────────
# The keypair + local private key are created together and then REUSED across invocations. We must
# NOT delete-and-recreate on every run: a second (or concurrent) invocation that recreates the AWS
# keypair invalidates the private key that boxes from a still-running invocation were launched with,
# so every later `ssh`/rsync to those boxes fails with "Permission denied (publickey)" and their
# results can never be pulled. Reuse the existing keyfile when present; only (re)create the pair when
# the local key is missing (first run, or a wiped $TMPDIR), keeping AWS + local in lockstep.
# (Re)create the pair when the local key is missing OR the AWS keypair no longer exists - the latter
# happens when the keypair was cleaned up out-of-band (teardown, `kill`, manual) while the local .pem
# lingered; reusing that stale local key launches every box into "key pair does not exist". Checking
# AWS too keeps them in lockstep.
# REGISTERED BEFORE THE FIRST AWS RESOURCE IS CREATED, not after.
#
# This trap used to sit ~70 lines below, past the key-pair and security-group creation and past two
# `exit 1` paths (a checkip failure after 3 retries, and a fatal authorize-security-group-ingress).
# Exiting through either of those left a freshly created key pair and SG on AWS with CREATED_KEY=1 /
# CREATED_SG=1 set and nothing registered to act on them. They cost nothing, but the leaked KEY is not
# harmless: the private half lives only in $TMPDIR, so once that is cleaned every later run finds the
# pair in AWS, reuses it, and cannot ssh to anything until someone deletes it by hand.
#
# Bash binds a function body at CALL time, so defining teardown here - while CREATED_KEY and CREATED_SG
# are still 0 and $SG is unset - is safe: it is a no-op until those flip, and it becomes live the
# instant they do. That is the whole point of moving it.
# TIDINESS + COST: on ANY exit (normal, error, Ctrl-C, SIGTERM) terminate ONLY the boxes THIS run
# launched - filtered by tag:run=$RUN_ID, NOT the shared purpose=gateway-bench tag - so a second or
# concurrent invocation never terminates another run's still-live boxes before their results are
# pulled. (SIGKILL can't be trapped; the boxes' own `shutdown -h` timer is the backstop.)
# IDs are split via xargs - piping --output text straight into --instance-ids passes a tab-joined
# blob that no-ops. The shared keypair/SG are deleted only if THIS invocation created them (otherwise
# a concurrent run's ssh/rsync would break with "Permission denied (publickey)"). `run-on-ec2.sh kill`
# terminates boxes only: a key pair or security group this function could not delete stays until it is
# removed by hand, which is why each such case is printed.
# A box that may hold the only copy of a result is left running, with the key and security group that reach it.
teardown() {
  # TEARDOWN CANNOT BE INTERRUPTED. A Ctrl-C reaches every process in the terminal's group, and the
  # orchestrator then sends this shell a TERM; either one landing here used to kill the terminate
  # mid-way and leave the fleet billing until its 12 h backstop. PIPE, because the same Ctrl-C ends the `tee`
  # this run is piped to, and then the first line printed below would kill this shell before the terminate.
  trap '' INT TERM HUP PIPE
  # Say so when the terminate cannot be done or confirmed: a silent failure here is a fleet left billing
  # until its 12 h backstop, with nothing on the operator's screen to say it happened.
  local _ids _pass
  for _pass in 1 2; do
  if ! _ids="$(bench-aws ec2 describe-instances --filters "Name=tag:run,Values=$RUN_ID" \
      "Name=instance-state-name,Values=running,pending" --query 'Reservations[].Instances[].InstanceId' --output text 2>/dev/null)"; then
    echo "TEARDOWN: describe-instances FAILED - could not list run=$RUN_ID boxes; run './run-on-ec2.sh kill' to be sure none is left billing" >&2
  fi
  read_kept
  _ids="$(printf '%s\n' "$_ids" | tr '\t' '\n' | grep -E '^i-' | not_kept)"
  if [ -n "$_ids" ] && ! printf '%s\n' "$_ids" | xargs -n25 bench-aws ec2 terminate-instances --output text --instance-ids >/dev/null 2>&1; then
    echo "TEARDOWN: terminate-instances FAILED for run=$RUN_ID ($(printf '%s' "$_ids" | tr '\n' ' ')) - run './run-on-ec2.sh kill'" >&2
  fi
  # A SECOND PASS catches a run-instances call that was already in flight when the jobs were stopped:
  # it can create a box after the first describe, and nothing else would ever terminate it.
  [ "$_pass" = 1 ] && [ "${#pids[@]}" -gt 0 ] && sleep 20
  done
  # THE SHARED KEY IS ONLY DELETED WHEN NOTHING ELSE IS USING IT. "This invocation created it" is not
  # "this invocation is its only user": a later invocation (the documented re-run-one-gateway-while-the-
  # field-finishes workflow) reuses the pair, and deleting it - with the local .pem, whose private half
  # AWS never re-issues - locks that run out of its own boxes. Any live box launched with this key name
  # (ours are shutting-down by now, so they do not count) keeps it; an AWS error keeps it too.
  if [[ "$CREATED_KEY" == 1 ]]; then
    local _key_users
    if _key_users="$(bench-aws ec2 describe-instances --filters "Name=key-name,Values=$KEYNAME" \
        "Name=instance-state-name,Values=running,pending" --query 'length(Reservations[].Instances[])' --output text 2>/dev/null)" \
        && [ "$_key_users" = 0 ]; then
      bench-aws ec2 delete-key-pair --key-name "$KEYNAME" >/dev/null 2>&1 || true; rm -f "$KEYFILE" "$KEYFILE.awsid"
    else
      echo "TEARDOWN: keeping key pair $KEYNAME and $KEYFILE - other live boxes use it (or AWS could not say)" >&2
    fi
  fi
  local _kept=0 _m
  for _m in "$(box_mark kept)"i-*; do [ -e "$_m" ] && { _kept=1; cat "$_m" >&2; }; done
  for _m in $_kept_ids; do
    [ -e "$(box_mark kept "$_m")" ] || { _kept=1; echo "TEARDOWN: $_m is kept too; its mark could not be written, so its KEPT RUNNING line is only in the output above" >&2; }
  done
  rm -f "$(box_mark pending)"i-*
  if [ "$_kept" = 1 ]; then
    [[ "$CREATED_SG" == 1 ]] && echo "TEARDOWN: keeping security group $SG ($SGNAME) for the box above; remove it once that box is gone" >&2
  elif [[ "$CREATED_SG" == 1 ]]; then
    # The just-terminated instances are `shutting-down`, not `running/pending`, but they STILL hold
    # ENI associations to this SG for a short window - so an IMMEDIATE delete-security-group fails with
    # DependencyViolation (swallowed by `|| true`) and the SG persists (a first-run-only cost leak). Wait
    # for the instances THIS run launched to reach `terminated` (ENIs detached) before deleting the SG.
    # Best-effort + time-bounded so teardown never hangs; this group belongs only to this run.
    local _tids
    _tids=$(bench-aws ec2 describe-instances --filters "Name=tag:run,Values=$RUN_ID" \
      --query 'Reservations[].Instances[].InstanceId' --output text 2>/dev/null | tr '\t' '\n' | grep -E '^i-' | tr '\n' ' ')
    if [[ -n "${_tids// }" ]]; then
      # bench-aws ec2 wait has its own ~600s ceiling; wrap in a timeout where available (Linux) so a wedged wait
      # can't hang teardown. macOS has no `timeout` - fall back to the bare wait (its own ceiling applies).
      if command -v timeout >/dev/null 2>&1; then
        timeout 300 bench-aws ec2 wait instance-terminated --instance-ids $_tids >/dev/null 2>&1 || true
      else
        bench-aws ec2 wait instance-terminated --instance-ids $_tids >/dev/null 2>&1 || true
      fi
    fi
    bench-aws ec2 delete-security-group --group-id "$SG" >/dev/null 2>&1 || echo "TEARDOWN: could not delete owned security group $SG ($SGNAME); remove it after its interfaces detach" >&2
  fi
}
# A FINISHED BOX HOLDS THE ONLY COPY OF ITS RESULT until its snapshot is here, so teardown must leave it to its
# own shutdown timer. The box jobs are subshells that may be dead by then; they say so twice (keep_box):
#   the mark  a file with the box's rescue text, written as pending-* at launch, renamed to kept-* to keep it
#   KEEP_FD   a pipe opened before the first launch, carrying the instance id. It needs no disk and the kernel
#             holds what a killed job wrote, so a mark that cannot be renamed still never costs the box.
KEEP_FD=""; _kept_ids=" "
box_mark() { printf '%s' "$HERE/results/box-qualify/$1-$RUN_ID-${2:-}"; }   # pending|kept [instance id]
read_kept() {
  local l
  [ -n "$KEEP_FD" ] || return 0
  while IFS= read -r -t 0.2 -u "$KEEP_FD" l; do
    case "$l" in +*) _kept_ids+="${l#+} " ;; -*) _kept_ids="${_kept_ids/ ${l#-} / }" ;; esac
  done
  return 0
}
# not_kept: instance ids on stdin, minus the kept ones.
not_kept() {
  local i
  while read -r i; do
    [ -e "$(box_mark kept "$i")" ] && continue
    case "$_kept_ids" in *" $i "*) ;; *) printf '%s\n' "$i" ;; esac
  done
}

# EXIT runs teardown; a signal only has to EXIT (which runs it, once). A handler that ran teardown and
# returned let bash resume where the signal landed - the fan-out loop went on launching boxes after
# their peers had been terminated, and a Ctrl-C during `wait` carried on into the history append and
# the final publish. The background bench_gateway jobs are stopped first so none of them keeps
# polling (or publishing from) a box teardown is about to terminate.
_stop_jobs() {
  # The box jobs are subshells; their in-flight ssh/AWS children are stopped with them so none keeps
  # launching or polling a box that teardown is about to terminate.
  local _p
  for _p in "${pids[@]}"; do pkill -TERM -P "$_p" 2>/dev/null; kill "$_p" 2>/dev/null; done
}
_on_signal() {
  # Ignored, not reset: a second signal must not interrupt the teardown that EXIT is about to run.
  trap '' INT TERM HUP PIPE
  echo "[$(date +%H:%M:%S)] interrupted (signal $1) - stopping box jobs and tearing down run=$RUN_ID" >&2
  [ "${#pids[@]}" -gt 0 ] && _stop_jobs
  exit "$1"
}
pids=()
# Whoever reads this run's output may go away; that must end neither the run nor, as they inherit this, a box job.
trap '' PIPE
trap teardown EXIT
trap '_on_signal 130' INT
trap '_on_signal 143' TERM

# EXISTENCE IS NOT CORRESPONDENCE, and assuming it was cost a whole launch on 2026-07-31.
#
# The old test asked only whether the local key file exists and whether AWS still has a keypair of
# that name. Both were true and they did not MATCH: an earlier recovery had minted a fresh local key
# (after $TMPDIR was reaped) while the AWS keypair still carried the ORIGINAL public key. Fourteen
# boxes launched with a public key whose private half no longer existed anywhere, and every one of
# them failed with "ssh never came up" - a message that describes the symptom and hides the cause.
#
# The pair is now bound by the KeyPairId AWS assigned when we created it, recorded in a sidecar. If
# the sidecar is missing (a key that arrived by some other route, like that recovery) or names a
# different id (the AWS pair was deleted and recreated), the local key CANNOT open a box launched
# with the current pair, so both are rebuilt. Rebuilding is safe here and destructive later, which is
# why it happens once at startup rather than on a failure mid-run.
KEYID_FILE="$KEYFILE.awsid"
# ONLY "THE PAIR DOES NOT EXIST" MAY TRIGGER A REBUILD. Any other describe failure (throttling, network,
# expired credentials) read as "no keypair" deleted and recreated the shared pair, which locks every
# in-flight run's boxes out of ssh. Refuse to start instead.
_aws_keyid=""
if ! _aws_keyid="$(bench-aws ec2 describe-key-pairs --key-names "$KEYNAME" --query 'KeyPairs[0].KeyPairId' --output text 2>&1)"; then
  case "$_aws_keyid" in
    *InvalidKeyPair.NotFound*) _aws_keyid="" ;;
    *) echo "FATAL: describe-key-pairs failed ($_aws_keyid) - refusing to rebuild a key pair that may be in use; retry" >&2; exit 1 ;;
  esac
fi
_local_keyid="$(cat "$KEYID_FILE" 2>/dev/null || true)"
if [[ ! -s "$KEYFILE" || -z "$_aws_keyid" || "$_aws_keyid" == "None" || "$_local_keyid" != "$_aws_keyid" ]]; then
  if [[ -s "$KEYFILE" && -n "$_aws_keyid" && "$_local_keyid" != "$_aws_keyid" ]]; then
    echo "[key] local key does not correspond to AWS keypair $KEYNAME (recorded '${_local_keyid:-none}' vs live '$_aws_keyid') - rebuilding both, or every box would refuse it"
  fi
  bench-aws ec2 delete-key-pair --key-name "$KEYNAME" >/dev/null 2>&1 || true
  rm -f "$KEYFILE" "$KEYID_FILE"
  # Create the private key under a 077 umask so it is 600 from birth - no sub-millisecond window at the
  # default umask between create and chmod. The chmod stays as a belt-and-braces backstop.
  if ! ( umask 077; bench-aws ec2 create-key-pair --key-name "$KEYNAME" --query KeyMaterial --output text > "$KEYFILE" ) \
     || ! grep -q 'PRIVATE KEY' "$KEYFILE" 2>/dev/null; then
    echo "FATAL: create-key-pair failed or returned no private key - refusing to launch boxes nobody could ssh into" >&2
    bench-aws ec2 delete-key-pair --key-name "$KEYNAME" >/dev/null 2>&1 || true
    rm -f "$KEYFILE"
    exit 1
  fi
  chmod 600 "$KEYFILE"
  CREATED_KEY=1
  # Record the id the key belongs to, so the NEXT run can tell correspondence from mere existence. A
  # missing sidecar makes the next run rebuild the pair, so a failure here is said out loud.
  bench-aws ec2 describe-key-pairs --key-names "$KEYNAME" --query 'KeyPairs[0].KeyPairId' --output text > "$KEYID_FILE" 2>/dev/null \
    || echo "WARNING: could not record the key pair id in $KEYID_FILE - the next run will rebuild the pair" >&2
fi
# Reuse a caller-supplied tagged security group when BENCH_SG_ID is set (avoids per-cell SG
# create/authorize/delete churn in parallel CI suites); otherwise create one run-local SG.
if [ -n "${BENCH_SG_ID:-}" ]; then
  case "$BENCH_SG_ID" in
    sg-[0-9a-f]*) SG="$BENCH_SG_ID" ;;
    *) echo "REFUSING: invalid BENCH_SG_ID=$BENCH_SG_ID" >&2; exit 1 ;;
  esac
else
# Each invocation owns its security group
SG=$(OTB_BENCH_RUN_ID="$RUN_ID" bench-aws ec2 create-security-group --group-name "$SGNAME" --description "gateway bench run-local SSH" ${BENCH_VPC_ID:+--vpc-id "$BENCH_VPC_ID"} --query GroupId --output text) || exit 1
[[ "$SG" == sg-* ]] || { echo "FATAL: create-security-group returned no group id" >&2; exit 1; }
CREATED_SG=1
# The SDK creates this group atomically with purpose=gateway-bench for scoped IAM access.
# Fetch our public IP for the SSH ingress rule. A transient checkip hiccup that returns an empty/
# malformed MYIP would make `--cidr "/32"` get rejected by AWS and swallowed by `|| true`; on a
# freshly-created SG that leaves NO port-22 rule, so ssh to every box times out and the whole run
# records a field-wide false "did not serve" while burning N boxes. Retry, then fail
# loudly if we still don't have a valid IPv4 - do NOT authorize a malformed CIDR.
MYIP=""
for _try in 1 2 3; do
  MYIP=$(curl -fsS --max-time 10 https://checkip.amazonaws.com | tr -d '[:space:]')
  [[ "$MYIP" =~ ^([0-9]{1,3}\.){3}[0-9]{1,3}$ ]] && break
  MYIP=""; sleep 2
done
[[ -n "$MYIP" ]] || { echo "FATAL: could not determine a valid public IPv4 from checkip.amazonaws.com (3 tries) - refusing to launch boxes into an SG with no SSH ingress rule" >&2; exit 1; }
# Authorize only this run's current address; all unexpected AWS failures are fatal.
_sg_err=$(bench-aws ec2 authorize-security-group-ingress --group-id "$SG" --protocol tcp --port 22 --cidr "${MYIP}/32" 2>&1) \
  && echo "authorized SSH ingress for ${MYIP}/32 on $SG" \
  || { case "$_sg_err" in
         *InvalidPermission.Duplicate*) echo "SSH ingress for ${MYIP}/32 already present on $SG (ok)" ;;
         *) echo "FATAL: authorize-security-group-ingress for ${MYIP}/32 failed: $_sg_err" >&2
            echo "       (SG rule cap reached, or malformed CIDR - refusing to launch boxes into an SG the current IP cannot reach)" >&2
            exit 1 ;;
       esac; }
fi


AMI="${BENCH_AMI_ID:-}"
if [ -z "$AMI" ]; then AMI=$(bench-aws ssm get-parameter --name "$SSM" --query Parameter.Value --output text); fi

mkdir -p "$HERE"/results/{perf,memory,stream,xlate,governed,matrix,snapshots}

# ── commit + push ONE gateway's result (incremental publish) ──────────────────────────────────────
# Called from bench_gateway the moment that box has cleanly finished (DONE). Commits ONLY this
# gateway's freshly-pulled result files (its per-suite JSONs, its append-only history line, its OOTB
# config sidecar, and any regenerated per-gateway chart) and pushes them, so the board updates just
# this row. No-op (returns 0) when PUBLISH=0 so a local/dry run never pushes. Serialized under a flock
# so the parallel boxes commit + push strictly one-at-a-time (shared index/refs). Best-effort: a push
# failure is logged loudly and returns non-zero (counted as a run issue) but never aborts other boxes.
# publish_paths <gw> <pulled>: the files a gateway's publish stages, one per line. <pulled> is the
# newline-separated list of snapshot files THIS run pulled for it (bench_gateway_once's _new_snaps).
# ONLY THOSE SNAPSHOTS: a result_<gw>_*.json already on disk is not this run's - a run held back with
# BENCH_NO_PUBLISH=1, or one harvested and not yet reviewed - and staging the whole glob committed it
# with the next normal publish of that gateway. For the same reason results/snapshots/<gw>.json and
# results/partial/<gw>.json (the live checkpoints watch-busbar.sh and watch-orphans.sh copy) are skipped.
# Self-contained (HERE only) so lib/publish_paths_test.sh can source and drive it.
publish_paths() {
  local gw="$1" pulled="${2:-}" f
  for f in "$HERE"/results/*/"$gw".json "$HERE"/results/history/"$gw".jsonl "$HERE"/results/config/"$gw".txt; do
    case "$f" in "$HERE"/results/snapshots/*|"$HERE"/results/partial/*) continue ;; esac
    [ -e "$f" ] && printf '%s\n' "$f"
  done
  while IFS= read -r f; do
    case "$f" in "$HERE"/results/snapshots/result_"$gw"_*.json) [ -e "$f" ] && printf '%s\n' "$f" ;; esac
  done <<< "$pulled"
  for f in "$HERE"/results/*"$gw"*.png; do [ -e "$f" ] && printf '%s\n' "$f"; done
  return 0
}

publish_gateway() { # gw pulled-snapshot-list
  local gw="$1" pulled="${2:-}"
  [[ "$PUBLISH" == "1" ]] || { echo "[$gw] PUBLISH=0 - not committing/pushing (result left in the working tree)"; return 0; }
  # Serialize: only one box commits/pushes at a time. flock on a lock fd; fall back to a mkdir spin-lock
  # on hosts without util-linux flock (macOS orchestrator). The subshell holds the lock for its body.
  (
    # Acquire the publish lock (flock fast-path, else PID-owned mkdir spin-lock). On timeout ABORT this
    # publish (exit 1 - counted as an issue) rather than pushing UNLOCKED. The release trap
    # only removes a lock THIS subshell owns.
    trap 'publish_lock_release' EXIT
    publish_lock_acquire "[$gw]" echo || exit 1
    # Stage ONLY this gateway's artifacts (never a sibling box's in-flight files):
    #   - its per-suite result JSONs (results/<suite>/<gw>.json)
    #   - its append-only history line (results/history/<gw>.jsonl)
    #   - its OOTB config sidecar (results/config/<gw>.txt)
    #   - any per-gateway chart the local regen produced for it (results/*<gw>*.png) - usually charts
    #     are regenerated field-wide at the very end, but staging a per-gw one here is harmless.
    local -a paths=()
    local f
    # The snapshot artifact is not named <gw>.json (results/snapshots/result_<gw>_<measured_at>.json),
    # so publish_paths stages the snapshots THIS run pulled by their real filename, and no others.
    while IFS= read -r f; do [ -n "$f" ] && paths+=("$f"); done < <(publish_paths "$gw" "$pulled")
    if [ "${#paths[@]}" -eq 0 ]; then echo "[$gw] publish: no result files to commit (nothing pulled?)"; exit 0; fi
    # Do NOT swallow a staging failure: a failed `git add` (index.lock held, disk full,
    # perms) would otherwise leave an EMPTY stage, `diff --cached --quiet` would "skip commit", the
    # unchanged HEAD would push (trivially succeeds), and the gateway's row would silently NOT update
    # while the publish reported success. On a stage failure, log loudly and exit non-zero so the box's
    # return code counts it as a real publish issue.
    # HOLD THE NUMBERS BACK WHEN ASKED. The snapshot is still pulled and still lands in
    # results/snapshots/ locally; what BENCH_NO_PUBLISH=1 skips is the commit and push, so a run can
    # be reviewed before its numbers become public. Used for a gateway being evaluated before anyone
    # decides it belongs on the board - the definition has to be pushed for the boxes to fetch it,
    # but the measurements do not.
    if [[ "${BENCH_NO_PUBLISH:-0}" == "1" ]]; then
      echo "[$gw] BENCH_NO_PUBLISH=1 - snapshot pulled and kept LOCAL; not committing, not pushing"
      exit 0
    fi
    on_launch_ref "[$gw]" echo || exit 1
    if ! git -C "$HERE" add -- "${paths[@]}"; then
      echo "[$gw] publish: git add FAILED (result staged nothing; NOT pushing an empty change) - aborting this publish"
      exit 1
    fi
    # Nothing actually changed vs HEAD (identical re-run) → skip the empty commit, still try a push in
    # case a prior push failed and left commits unpushed.
    if git -C "$HERE" diff --cached --quiet; then
      echo "[$gw] publish: no content change vs HEAD - skipping commit"
    else
      git -C "$HERE" commit -q -m "bench($gw): publish matrix run result

Incremental per-gateway publish: $gw's box finished cleanly, committing only
its result so the board updates just this row (matrix-sole-source)." \
        || { echo "[$gw] publish: git commit FAILED"; exit 1; }
      echo "[$gw] committed $gw's result"
    fi
    # Other pushes move the remote ref during a long run, so a bare push of our
    # stale HEAD is rejected non-fast-forward; fetch/rebase-then-push in a bounded retry loop (still
    # inside the flock so the whole fetch-rebase-push is serialized across boxes).
    #
    # PUSHED AS IT LANDS, not held to the end of the run.
    #
    # This used to commit here and push only in the final sweep, so nothing appeared until every box
    # had finished - a fourteen-gateway run went dark for its whole duration, and a run that died at
    # box twelve published nothing at all despite eleven gateways having been measured cleanly.
    #
    # The reason given for holding it was that a half-finished run would leave some rows fresh and
    # others stale. That is true and it is also what the board is built to show: every row carries its
    # own measured_at, gen-data ages each row against it, and app.js badges a stale one. A partial
    # board that says which rows are new is honest; a board that shows nothing for an hour is just
    # less useful.
    #
    # What actually made this unsafe was C8 - a board must not mix harness engines, and a run
    # spanning an engine change would have published a mixed board one row at a time. That guard is
    # in the publish path now (site/check-consistency.mjs) and it fails the BUILD rather than the
    # push, so a mixed board never reaches the site regardless of when rows are pushed.
    if push_with_rebase "[$gw]" echo; then
      echo "[$gw] published"
    else
      echo "[$gw] publish: push failed; the commit is local and the final sweep will retry it"
      # Non-zero, as this function's contract says: a row that never reached the remote is a run
      # issue, and the echo above would otherwise make the subshell exit 0.
      exit 1
    fi
  )
}

# ═════════════════════════════════════════════════════════════════════════════════════════════════
# BOX QUALIFICATION: measure a new box before trusting it with a multi-hour run, and reject it if it fails.
# The box is compared with a calibration of the same binaries on the same instance type (OTB_QUALIFY_BASELINE),
# because a bad box's absolute throughput can sit inside the healthy population's range.
#   preflight  on the box, before the gateway is pulled, built or launched: lib/box_qualify_preflight.py drives
#              the mock directly for 3 windows. A median more than BENCH_QUALIFY_BAND_PCT below the baseline or
#              more than 30% above it, or windows more than 15% apart, end the run with sentinel 75, and nothing
#              of the gateway is measured.
#   band       here, after the pull: lib/box_band.py applies the same band to the engine's own reading in the
#              snapshot (rig.box_qualify). Outside it the snapshot is set aside and the box counts as rejected.
# BENCH_QUALIFY=0 switches both off; the engine still records its reading.
#
# A rejected box is terminated and replaced for that gateway alone, until BENCH_QUALIFY_ATTEMPTS boxes have been
# tried (the default, 1, replaces none). Every box this run launches, replacements included, is tagged
# run=$RUN_ID, so a replacement is torn down by the same RUN_ID filter and can never disturb a peer box or a
# concurrent invocation's fleet. If every attempt fails the gateway is not published and the job returns 75.
# ═════════════════════════════════════════════════════════════════════════════════════════════════
BENCH_QUALIFY="${BENCH_QUALIFY:-1}"                       # 0 disables the whole gate (local/dry runs)
BENCH_QUALIFY_BAND_PCT="${BENCH_QUALIFY_BAND_PCT:-8}"     # floor: -band% on the median of 3 preflight windows (the ceiling is a fixed +30%)
BENCH_STALL_MIN="${BENCH_STALL_MIN:-180}"                # minutes without a new cell before a run is ended
BENCH_QUALIFY_ATTEMPTS="${BENCH_QUALIFY_ATTEMPTS:-1}"     # boxes to try per gateway; a field aborts rather than re-buying boxes
BQ_RC_REPLACE=75                                          # bench_gateway_once: "this BOX is bad, retry"
RC_UNPUBLISHED=76                                         # bench_gateway_once: measured and pulled, only the publish failed
RC_KEPT=77                                                # bench_gateway_once: the box was left up, it may hold the only copy
if [ "$BENCH_QUALIFY" = 1 ]; then
  if ! python3 - "$BENCH_QUALIFY_BAND_PCT" <<'PY' 2>/dev/null
import math, sys
v = float(sys.argv[1])
assert math.isfinite(v) and 0.0 < v <= 8.0
PY
  then
    echo "REFUSING: invalid BENCH_QUALIFY_BAND_PCT='$BENCH_QUALIFY_BAND_PCT' (must be in (0, 8]: site/publish-results.py refuses a box more than 8% below its baseline)" >&2
    exit 2
  fi
fi
QUALIFY_DIR="$HERE/results/box-qualify"; mkdir -p "$QUALIFY_DIR"
# Where a gateway that exhausted its box budget is recorded. bench_gateway runs in a background
# subshell, so a file is the only way the final summary can see it.
QUALIFY_SKIPPED="$QUALIFY_DIR/skipped-$RUN_ID.txt"; : > "$QUALIFY_SKIPPED"
# One line per gateway that produced a NEW snapshot in THIS run. Written by the boxes (which are
# subshells, so a variable could not carry it back) and read by the field-wide publish at the end.
# Empty means this run measured nothing anywhere, and nothing it derived may be pushed.
FRESH_SNAPSHOTS="$QUALIFY_DIR/measured-$RUN_ID.txt"; : > "$FRESH_SNAPSHOTS"
# The snapshot FILES those clean runs pulled (one path per line): the only files the history append
# below may read, so a harvested, held-back or set-aside snapshot on disk never becomes this run's history.
FRESH_SNAPSHOT_FILES="$QUALIFY_DIR/measured-files-$RUN_ID.txt"; : > "$FRESH_SNAPSHOT_FILES"

# Gateways that were measured cleanly but whose own publish step failed, for the final summary.
UNPUBLISHED="$QUALIFY_DIR/unpublished-$RUN_ID.txt"; : > "$UNPUBLISHED"
# See read_kept. No box is launched without it.
_keep_pipe="$(mktemp -u "${TMPDIR:-/tmp}/gateway-bench-keep.XXXXXX")"
mkfifo -m 600 "$_keep_pipe" && exec {KEEP_FD}<>"$_keep_pipe" && [ -n "$KEEP_FD" ] \
  || { echo "FATAL: could not open a pipe under ${TMPDIR:-/tmp} (is the disk full?) - refusing to launch" >&2; exit 1; }
rm -f "$_keep_pipe"

# qualify_box <gw> <ip> <glog> <log_fn> <attempt>
#   0  the box is qualified (or the gate is disabled / the fault is the gateway's, not the box's)
#   1  the BOX is bad - terminate it and launch a replacement
qualify_box() {
  # Always 0: the box is judged by the preflight in its own run script and by the band check after the pull
  # (see BOX QUALIFICATION above), and either one returns BQ_RC_REPLACE by itself.
  local gw="$1" ip="$2" glog="$3" _log="$4" attempt="$5"
  "$_log" "qualify: the box is checked before the gateway is started, and again on the pulled snapshot"
  return 0
}

# ── one gateway, up to BENCH_QUALIFY_ATTEMPTS boxes ───────────────────────────────────────────────
# The replacement loop. bench_gateway_once holds exactly one box for its whole lifetime and terminates
# it on return (its RETURN trap), so "launch a replacement" is simply calling it again - the new box
# gets a fresh instance id under the same run=$RUN_ID tag and no peer box is touched.
bench_gateway() {
  local unit="$1" attempt rc gw cells=""
  gw="${unit%%@*}"; [[ "$unit" == *@* ]] && cells="${unit#*@}"
  local glog="$HERE/results/fanout-$gw${cells:+--$(unit_slug "$cells")}.log"
  # One log per gateway run holds everything: glog_echo writes the orchestrator narration here and the
  # box's own .run.log is appended before teardown. This subshell also runs with stderr teed into the
  # same file, so bash's own errors (a quoting mistake, an unbound variable, a failed command) land
  # beside the narration instead of going only to the orchestrator's terminal.
  exec 2> >(tee -a "$glog" >&2)
  for attempt in $(seq 1 "$BENCH_QUALIFY_ATTEMPTS"); do
    bench_gateway_once "$gw" "$attempt" "$cells"; rc=$?
    [ "$rc" = "$BQ_RC_REPLACE" ] || return "$rc"
    if [ "$attempt" -lt "$BENCH_QUALIFY_ATTEMPTS" ]; then
      echo "[$(date +%H:%M:%S)] [$gw] box FAILED qualification on attempt $attempt/$BENCH_QUALIFY_ATTEMPTS - terminated it, launching a replacement box" | tee -a "$glog"
    fi
  done
  # Budget exhausted. Publishing anything now would mean publishing a number measured on hardware we
  # have positively identified as bad - the exact thing this gate exists to prevent. Record the honest
  # failure; the committed result for this gateway stays whatever it was, untouched and unrefreshed.
  echo "[$(date +%H:%M:%S)] [$gw] SKIPPED - $BENCH_QUALIFY_ATTEMPTS boxes in a row failed box qualification; NOT publishing $gw this run (its committed result is unchanged, not overwritten). See the qualify lines above for the measured drift." | tee -a "$glog"
  echo "$gw: $BENCH_QUALIFY_ATTEMPTS/$BENCH_QUALIFY_ATTEMPTS boxes failed qualification - not published" >> "$QUALIFY_SKIPPED"
  return "$BQ_RC_REPLACE"
}

# Liveness probe with retry: a single dropped/timed-out ssh (packet loss, momentarily overloaded
# sshd) on a healthy box must not be read as proof the box is gone - it must be as resilient as
# every other network op in this file. Mirrors the box-ready wait's retry shape (bench_gateway_once's
# `ssh "${SSHOPT[@]}" ubuntu@"$ip" true`, retried), not a new mechanism. Self-contained: only SSHOPT (global)
# and its ip argument, so it can be sourced and tested in isolation like publish_lock_acquire/_release.
box_reachable() { # ip
  local ip="$1" try
  for try in 1 2 3; do
    ssh "${SSHOPT[@]}" ubuntu@"$ip" true 2>/dev/null && return 0
    sleep 5
  done
  return 1
}

# box_gone <instance-id>: 0 only when EC2 CONFIRMS the instance is stopping, stopped or terminated. Failing
# ssh cannot tell a dead box from a dropped uplink here, so an AWS error, `pending` and `running` are "no".
box_gone() {
  local out
  if ! out="$(bench-aws ec2 describe-instances --instance-ids "$1" \
      --query 'Reservations[0].Instances[0].State.Name' --output text 2>&1)"; then
    case "$out" in *InvalidInstanceID.NotFound*) return 0 ;; esac
    return 1
  fi
  case "${out##*$'\n'}" in shutting-down|terminated|stopping|stopped) return 0 ;; esac
  return 1
}

# ── one box, one gateway (runs in the background, self-terminates) ─────────────────────────────────
bench_gateway_once() {
  local gw="$1" attempt="${2:-1}" cells="${3:-}" iid="" ip="" region _placed _by _keep_msg
  local tag="gateway-bench-$gw"
  local slug=""; [ -n "$cells" ] && slug="$(unit_slug "$cells")"
  local glog="$HERE/results/fanout-$gw${slug:+--$slug}.log"
  # Where this unit's snapshot lands: results/snapshots/ for a whole-gateway box, its own directory
  # for a per-cell box (so concurrent boxes of one gateway never count each other's files).
  local snapdir="$HERE/results/snapshots"
  [ -n "$cells" ] && snapdir="$BENCH_CELL_OUT/$gw/$slug"
  local celltag=""; [ -n "$slug" ] && celltag=',{"Key":"cell","Value":"'"$slug"'"}'
  [ "$attempt" = 1 ] && : > "$glog"
  glog_echo(){ echo "[$(date +%H:%M:%S)] [$gw] $*" | tee -a "$glog" || true; }

  # A gateway the pinned commit does not contain is refused BEFORE a box is paid for. (The check after
  # provisioning below could never fire: its pathspec also names lib/rig.sh, so the list was never
  # empty.)
  if [ -z "$(git -C "$HERE" ls-tree -r --name-only "$BENCH_COMMIT" -- "gateways/$gw" 2>/dev/null)" ]; then
    glog_echo "REFUSING: commit ${BENCH_COMMIT:0:12} contains no gateways/$gw - not launching a box for it"
    return 1
  fi

  # provision. COST SAFETY NET: the box self-terminates after BENCH_MAX_MIN minutes no matter what, so
  # even if this orchestrator is killed (its RETURN-trap never fires), the box shuts itself down and
  # `instance-initiated-shutdown-behavior=terminate` makes that a terminate, not a stop. A leaked box can
  # therefore bleed cost for at most BENCH_MAX_MIN, never indefinitely. It is also the ONLY ceiling the
  # run has - the engine caps nothing - so it must sit ABOVE the slowest grid the field measures, never
  # at it. See the BENCH_MAX_MIN block at the top of this file for the run it killed when it did not.
  local _spot_args=()
  if [ "${BENCH_SPOT:-0}" = 1 ]; then
    _spot_args=(--instance-market-options 'MarketType=spot,SpotOptions={SpotInstanceType=one-time,InstanceInterruptionBehavior=terminate}')
  fi
  local _prebaked="${BENCH_PREBAKED_AMI:-0}"
  case "$_prebaked" in 0|1) ;; *) _prebaked=0 ;; esac
  # 0 only when git finds no mention of cargo in this gateway's directory, or no build script declared in its
  # manifest (nothing runs an undeclared one); an error counts as needing it.
  local _needs_cargo=1; git -C "$HERE" grep -qw cargo "$BENCH_COMMIT" -- "gateways/$gw" || { [ $? -ne 1 ] || _needs_cargo=0; }
  git -C "$HERE" grep -q '"build"' "$BENCH_COMMIT" -- "gateways/$gw/definition.json" || { [ $? -ne 1 ] || _needs_cargo=0; }
  local _needs_build=1; git -C "$HERE" grep -q '"build"' "$BENCH_COMMIT" -- "gateways/$gw/definition.json" || { [ $? -ne 1 ] || _needs_build=0; }
  local _ud_extra_pkgs=""
  [ "$_needs_build" = 1 ] && _ud_extra_pkgs=" git build-essential"
  # Overlap bare-box base package installation with the ~42-64s EC2 boot + console host-key wait.
  # shutdown -h runs FIRST so the leaked-box cost safety net is always armed even if apt fails.
  local _user_data
  _user_data="$(cat <<EOF
#!/bin/bash
shutdown -h +${BENCH_MAX_MIN}
exec >>/var/log/otb-userdata.log 2>&1
if [ "${_prebaked}" = 1 ] \\
  && command -v docker >/dev/null \\
  && command -v curl >/dev/null \\
  && command -v jq >/dev/null \\
  && python3 -c "import psutil" 2>/dev/null \\
  && grep -q "1048576" /etc/docker/daemon.json 2>/dev/null; then
  exit 0
fi
for _ in 1 2 3; do
  NEEDRESTART_MODE=l apt-get -o DPkg::Lock::Timeout=60 update -q && break
  sleep 5
done
for _ in 1 2 3; do
  NEEDRESTART_MODE=l DEBIAN_FRONTEND=noninteractive apt-get -o DPkg::Lock::Timeout=60 install -y -q docker.io curl ca-certificates jq python3-psutil${_ud_extra_pkgs} && break
  sleep 5
done
usermod -aG docker ubuntu 2>/dev/null || true
mkdir -p /etc/docker
printf '%s\n' '{ "default-ulimits": { "nofile": { "Name": "nofile", "Hard": 1048576, "Soft": 1048576 } } }' > /etc/docker/daemon.json
systemctl enable --now docker >/dev/null 2>&1 || true
systemctl restart docker >/dev/null 2>&1 || service docker restart >/dev/null 2>&1 || true
EOF
)"
  _placed=$(bench-aws ec2 run-instances --image-id "$AMI" --instance-type "$ITYPE" --key-name "$KEYNAME" \
    --security-group-ids "$SG" ${BENCH_SUBNET_ID:+--subnet-id "$BENCH_SUBNET_ID"} \
    "${_spot_args[@]}" \
    --instance-initiated-shutdown-behavior terminate \
    --user-data "$_user_data" \
    --block-device-mappings '[{"DeviceName":"/dev/sda1","Ebs":{"VolumeSize":200,"VolumeType":"gp3","Encrypted":true,"DeleteOnTermination":true}}]' \
    --tag-specifications '[{"ResourceType":"instance","Tags":[{"Key":"Name","Value":"'"$tag"'"},{"Key":"purpose","Value":"gateway-bench"},{"Key":"run","Value":"'"$RUN_ID"'"}'"$celltag"']}]' \
    --query 'Instances[0].[InstanceId,Placement.AvailabilityZone]' --output text 2>>"$glog") || { glog_echo "run-instances FAILED: $(tail -1 "$glog" | sed 's/.*: //' | cut -c1-140)"; return 1; }
  iid="${_placed%%[[:space:]]*}"
  # self-terminate this box no matter how we exit (until its run has finished: see `_held` below)
  local _end_box="bench-aws ec2 terminate-instances --instance-ids '$iid' >/dev/null 2>&1 || true"
  trap "$_end_box" RETURN
  # The region the box is really in: the credentials alone may have chosen it (see REGION_LABEL).
  region="${OTB_AWS_REGION:-${AWS_REGION:-${AWS_DEFAULT_REGION:-}}}"
  [[ "$_placed" =~ [[:space:]]([a-z]+(-[a-z]+)+-[0-9]+) ]] && region="${BASH_REMATCH[1]}"
  glog_echo "launched $iid${cells:+ for cells $cells}"
  # Written now, while the disk is known to work and nothing depends on it yet (see box_mark).
  TZ=UTC printf -v _by '%(%Y-%m-%d %H:%M)T UTC' "$(( EPOCHSECONDS + (BENCH_MAX_MIN + HARVEST_GRACE_MIN) * 60 ))"
  printf -v _keep_msg 'KEPT RUNNING: %s (%s) may hold the only copy of its finished snapshot. It terminates itself %s min after its run ends, at the latest around %s; if it is still there after that, terminate it by hand. Rescue it now: OTB_AWS_REGION=%q BENCH_STATE_DIR=%q BENCH_KEY_NAME=%q %q harvest %q\n  It admits ssh only from the address this run was started from. From another one, allow that first: OTB_AWS_REGION=%q %q ec2 authorize-security-group-ingress --group-id %q --protocol tcp --port 22 --cidr NEW_ADDRESS/32' \
    "$iid" "$gw" "$HARVEST_GRACE_MIN" "$_by" "$region" "$BENCH_STATE_DIR" "$KEYNAME" "$HERE/run-on-ec2.sh" "$gw" "$region" "$HERE/lib/bench-aws" "$SG"
  printf '%s\n' "$_keep_msg" > "$(box_mark pending "$iid")"
  if [ -n "$cells" ]; then
    # The box's identity travels with its measurement: lib/merge_cells.py folds this into cell_runs[].box.
    mkdir -p "$snapdir"
    python3 -c 'import json,sys;json.dump({"instance_id":sys.argv[1],"run_id":sys.argv[2],"attempt":int(sys.argv[3]),"cells":sys.argv[4].split(","),"region":sys.argv[5],"instance_type":sys.argv[6],"launched_at":sys.argv[7]},open(sys.argv[8],"w"),indent=2)' \
      "$iid" "$RUN_ID" "$attempt" "$cells" "$region" "$ITYPE" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$snapdir/box.json" \
      || { glog_echo "could not write $snapdir/box.json - terminating $iid"; return 1; }
  fi

  bench-aws ec2 wait instance-running --instance-ids "$iid" 2>>"$glog" || { glog_echo "wait running FAILED"; return 1; }
  ip=$(bench-aws ec2 describe-instances --instance-ids "$iid" --query 'Reservations[0].Instances[0].PublicIpAddress' --output text)
  glog_echo "ip=$ip - authenticating SSH against the instance console"
  python3 "$HERE/lib/ssh_trust.py" "$iid" "$ip" "$KNOWN_HOSTS" >>"$glog" 2>&1 || return 1
  glog_echo "authenticated host key - waiting for ssh"
  local ok=0; for _ in $(seq 1 40); do ssh "${SSHOPT[@]}" ubuntu@"$ip" true 2>/dev/null && { ok=1; break; } || sleep 8; done
  [[ $ok == 1 ]] || { glog_echo "ssh never came up"; return 1; }

  glog_echo "verifying deps (user-data base: docker + curl + jq + python3-psutil; build=${_needs_build} cargo=${_needs_cargo};"
  glog_echo "the rig is a prebuilt download, and source-built gateways install their own prereqs)"
  # RETRIED ON A CONNECTION FAILURE, because one timed-out connect must not cost a healthy box.
  #
  # On 2026-07-31 three gateways died here to `ssh: connect to host ...: Operation timed out` - a
  # single transient connect against boxes that were fine. The liveness probe above is already
  # retried for exactly this reason; this call, which does the actual work, was one-shot, so the whole
  # box was torn down on the strength of one answer from a machine still settling.
  #
  # ONLY rc=255 IS RETRIED. That is ssh's own "could not establish the session"; any other non-zero is
  # the REMOTE script failing, and re-running apt because docker refused to start would just fail the
  # same way more slowly while hiding the real reason. The provisioning block is idempotent (every
  # step is a wait, an install, or a retry loop), so repeating it after a lost connection is safe.
  local prov_rc=0
  for _try in 1 2 3; do
  ssh "${SSHOPT[@]}" ubuntu@"$ip" "export BENCH_PREBAKED_AMI=${_prebaked} NEEDS_BUILD=${_needs_build} NEEDS_CARGO=${_needs_cargo};" 'set -e
    # WAIT FOR THE BOX TO FINISH BOOTING BEFORE ASKING IT FOR ROOT.
    #
    # sshd accepts connections before cloud-init has finished writing the sudoers drop-in that gives
    # `ubuntu` passwordless sudo and before EC2 user-data finishes installing base packages. Waiting
    # for cloud-init here overlaps user-data with boot + SSH host-key auth without double-installing.
    cloud-init status --wait >/dev/null 2>&1 || true
    # Belt and braces: cloud-init may be absent or already done, so confirm sudo actually works
    # before relying on it, rather than discovering it three commands later.
    for _ in 1 2 3 4 5 6 7 8 9 10; do sudo -n true 2>/dev/null && break; sleep 3; done
    sudo -n true 2>/dev/null || { echo "PROVISION FAILED: passwordless sudo never became available"; exit 1; }

    have_cargo() { command -v cargo >/dev/null || [ -x "$HOME/.cargo/bin/cargo" ]; }
    base_pkgs_ready() {
      command -v docker >/dev/null \
        && command -v curl >/dev/null \
        && command -v jq >/dev/null \
        && python3 -c "import psutil" 2>/dev/null \
        && { [ "${NEEDS_BUILD:-0}" = 0 ] || (command -v git >/dev/null && command -v gcc >/dev/null); }
    }
    docker_ready() {
      for _ in 1 2 3 4 5 6 7 8 9 10; do
        if sudo -n docker info >/dev/null 2>&1; then return 0; fi
        sudo -n systemctl start docker >/dev/null 2>&1 || true
        sleep 2
      done
      return 1
    }

    # Pre-baked AMI fast path (fail closed): skip apt/rustup only when every required tool,
    # daemon setting (nofile=1048576), psutil, and responsive dockerd are already verified on box.
    export PATH="$HOME/.cargo/bin:$PATH"
    if [ "${BENCH_PREBAKED_AMI:-0}" = 1 ]; then
      if base_pkgs_ready \
        && { [ "${NEEDS_CARGO:-0}" = 0 ] || have_cargo; } \
        && grep -q "1048576" /etc/docker/daemon.json 2>/dev/null \
        && docker_ready; then
        echo "pre-baked AMI verified (docker, curl, jq, psutil, nofile=1048576 ready; build=${NEEDS_BUILD:-0} cargo=${NEEDS_CARGO:-0})"
        exit 0
      fi
      echo "pre-baked AMI check incomplete; falling back to full provisioning"
    else
      # Bare-box user-data fast path (idempotent verify): EC2 user-data already installed base
      # packages, wrote /etc/docker/daemon.json, and restarted docker during boot + SSH auth.
      if base_pkgs_ready \
        && { [ "${NEEDS_CARGO:-0}" = 0 ] || have_cargo; } \
        && grep -q "1048576" /etc/docker/daemon.json 2>/dev/null \
        && docker_ready; then
        sudo -n usermod -aG docker ubuntu >/dev/null 2>&1 || true
        echo "user-data provisioning verified (docker, curl, jq, psutil, nofile=1048576 ready; build=${NEEDS_BUILD:-0} cargo=${NEEDS_CARGO:-0})"
        exit 0
      fi
      echo "user-data provisioning incomplete or cargo needed; finishing remaining setup"
    fi

    # SUDO HERE IS INTERMITTENT, NOT MERELY LATE - AND A ONE-SHOT WAIT DOES NOT COVER THAT.
    #
    # Second attempt at the 2026-07-30 field wipe. The first fix waited for sudo once after apt, on
    # the theory that it lapsed and stayed lapsed. The re-run proved otherwise: the wait PASSED
    # (`sudo -n true` succeeded, no failure message) and the very next sudo failed anyway. So sudo
    # works, then does not, then works - a race against something still mutating the box, most
    # plausibly unattended-upgrades touching the sudo package or its sudoers.d drop-in while we are
    # using it. Fourteen boxes provisioning at once hit it every time; one box alone never did.
    #
    # A value that flickers cannot be established by asking once, however carefully. Retry the CALL.
    # This wrapper is used for every sudo whose failure costs the box; the throwaway probes stay bare.
    sudoq() {
      local i
      for i in 1 2 3 4 5 6 7 8; do
        sudo -n "$@" && return 0
        sleep 2
      done
      # Say which command, because the whole point is that the failure is not about the SUBJECT of
      # the command - a `usermod` that could not get root is not a docker fault or a gateway fault.
      echo "RIG: sudo -n $1 failed 8 times over ~16s (passwordless sudo is flapping on this box)" >&2
      return 1
    }
    if ! base_pkgs_ready; then
      # And do not race the thing that is most likely mutating sudo: let unattended-upgrades finish
      # before we start, rather than discovering it through a sudo that fails for no visible reason.
      # Bounded, because a box that never settles should be lost here rather than measured on.
      for _ in $(seq 1 40); do
        systemctl is-active --quiet unattended-upgrades.service 2>/dev/null || break
        sleep 3
      done
      for _ in $(seq 1 40); do
        sudo -n fuser /var/lib/dpkg/lock-frontend >/dev/null 2>&1 || break
        sleep 3
      done
      # apt itself is contended at boot (unattended-upgrades holds the dpkg lock), so retry rather
      # than fail the whole box on a lock we only had to wait for.
      # NEEDRESTART MUST NOT RESTART SERVICES UNDER A RUNNING PROVISION. Ubuntu 24.04 ships needrestart
      # hooked into apt, and on 2026-07-30 it restarted polkit, dbus and ssh on all fourteen boxes
      # mid-install - after which every sudo in this block failed for a password and the entire field
      # was lost. `l` (list only) lets it report what would need a restart without restarting anything
      # under the session we are provisioning through. It is passed INLINE on each apt call below (it is
      # not exported), so any new apt/dpkg call must carry it too; gateways/*/build.sh do the same.
      for _ in 1 2 3; do sudoq NEEDRESTART_MODE=l apt-get update -q && break; sleep 10; done
      # Base packages: docker (for the image gateways), curl (fetch the prebuilt rig), jq, and
      # python3-psutil (the memory suite reads RSS). Only gateways declaring a native build get git
      # and build-essential; Docker-only boxes never install build-essential, python3-pip, or rustup.
      _extra_pkgs=""
      [ "${NEEDS_BUILD:-0}" != 0 ] && _extra_pkgs=" git build-essential"
      for _ in 1 2 3; do
        sudoq NEEDRESTART_MODE=l DEBIAN_FRONTEND=noninteractive apt-get install -y -q docker.io curl ca-certificates jq python3-psutil $_extra_pkgs && break
        sleep 10
      done
      # A box that came up without docker cannot measure most entrants, and every launch on it fails
      # with "failed to run docker: No such file or directory", which reads as a broken gateway rather
      # than a box that never finished provisioning. Better to lose the box here than to publish its
      # verdicts.
      #
      # RECOVER BEFORE GIVING UP. If the binary is absent after three attempts, the dpkg state is the
      # usual reason (a half-finished install from unattended-upgrades leaves the lock released but the
      # package unconfigured, and further `apt-get install` calls then no-op while returning 0 - which is
      # how a box reaches the measurement phase with no docker and a provisioning step that reported
      # success). `--fix-broken` and `dpkg --configure -a` are the two repairs that address exactly that,
      # so try them once rather than losing the box to a condition that is routinely fixable.
      if ! command -v docker >/dev/null; then
        echo "docker missing after install; attempting dpkg repair"
        sudoq NEEDRESTART_MODE=l dpkg --configure -a >/dev/null 2>&1 || true
        sudoq NEEDRESTART_MODE=l DEBIAN_FRONTEND=noninteractive apt-get install -y -q --fix-broken >/dev/null 2>&1 || true
        sudoq NEEDRESTART_MODE=l DEBIAN_FRONTEND=noninteractive apt-get install -y -q --reinstall docker.io >/dev/null 2>&1 || true
      fi
    fi
    command -v docker >/dev/null || { echo "PROVISION FAILED: docker did not install on this box (after retry and dpkg repair)"; exit 1; }
    # The Rust toolchain is for the SOURCE-BUILT GATEWAYS (gateways/*/build.sh run cargo) ONLY.
    # The engine is not built here: it is the prebuilt otb from the rig release, verified against
    # BENCH_ENGINE_COMMIT in the run script below.
    # Installed at provision time so no toolchain work happens inside a measurement window.
    # Docker-only gateways (NEEDS_CARGO=0) skip rustup completely rather than pulling ~300 MB.
    have_cargo() { command -v cargo >/dev/null || [ -x "$HOME/.cargo/bin/cargo" ]; }
    if [ "${NEEDS_CARGO:-1}" != 0 ]; then
      for _ in 1 2 3; do
        have_cargo && break
        (set -o pipefail; curl -sSf https://sh.rustup.rs | sh -s -- -y -q >/dev/null 2>&1) || sleep 10
      done
      if ! have_cargo; then
        echo "PROVISION FAILED: the Rust toolchain did not install (rustup, 3 attempts)"
        exit 1
      fi
    fi
    # PASSWORDLESS SUDO CAN LAPSE MID-PROVISION, AND IT TOOK THE WHOLE FIELD ON 2026-07-30.
    #
    # All fourteen boxes died here in the same second. `sudo -n` worked for apt, then every sudo below
    # failed with "a terminal is required to read the password" - so the run reported
    # "docker daemon never answered" on fourteen gateways when the daemon was never asked. The apt
    # install triggers needrestart, which restarts polkit, dbus and ssh (the fanout logs show exactly
    # that list); a sudo landing in that window can find PAM mid-restart. One box provisioned alone
    # does NOT reproduce it, which is why fourteen-at-once found it and every prior single-box test
    # did not.
    #
    # Three defences, because the window is environmental and cannot be argued away:
    #   1. NEEDRESTART_MODE=l below stops apt restarting services underneath us at all.
    #   2. This loop WAITS the lapse out instead of losing the box to it - same shape as the
    #      pre-apt wait, which exists for the same class of reason.
    #   3. Every sudo from here on is `-n`. There is no tty on this connection, so a bare `sudo` can
    #      only fail or hang, and it did: those three bare calls were the only ones in this block.
    # And it FAILS AS ITSELF: a sudo failure must never be published as a docker failure.
    for _ in 1 2 3 4 5 6 7 8 9 10; do sudo -n true 2>/dev/null && break; sleep 3; done
    sudo -n true 2>/dev/null || {
      echo "PROVISION FAILED: passwordless sudo lapsed after apt (needrestart window) and did not return in 30s"
      echo "  this is a RIG failure, not the gateway fault, and not a docker fault - the daemon was never asked"
      exit 1
    }
    sudoq usermod -aG docker ubuntu || true
    # FAIRNESS: a container inherits the docker DAEMON fd limit, NOT the host-shell ulimit. Left at
    # the ~1024 default, a containerised gateway fast enough to hold >1024 concurrent connections
    # hits EMFILE and collapses at exactly c=1024. The native side (loadgen, mock, native gateways)
    # is raised to match in the remote run script below - it used to be the job of perf/run.sh, and when
    # that was retired the raise went with it while this comment kept citing it.
    if ! grep -q "1048576" /etc/docker/daemon.json 2>/dev/null; then
      echo "{ \"default-ulimits\": { \"nofile\": { \"Name\": \"nofile\", \"Hard\": 1048576, \"Soft\": 1048576 } } }" | sudoq tee /etc/docker/daemon.json >/dev/null
      sudoq systemctl restart docker || sudoq service docker restart || true
    fi
    # THE BINARY EXISTING IS NOT EVIDENCE THE DAEMON WILL ANSWER, and it was the daemon that was
    # missing when this last bit.
    #
    # litellm-python lost its box on 2026-07-30 to `chmod: cannot access /var/run/docker.sock` followed
    # by `failed to run docker: No such file or directory`, ten seconds into its run - AFTER the
    # `command -v docker` guard above had passed. That guard proves a file is on PATH; it proves
    # nothing about whether dockerd is up and accepting connections on its socket. `systemctl restart
    # docker` is asynchronous and the `|| true` on it means even an outright failure to restart is
    # swallowed, so provisioning could report success while the socket never appeared.
    #
    # So wait for the thing actually needed - a daemon that answers - and fail the box here if it never
    # does. Losing a box during provisioning costs one re-run; publishing INCOMPLETE for a gateway
    # whose box had no docker reads as a broken ENTRANT, which is a false statement about software
    # that somebody else wrote.
    # And it RECOVERS rather than only detecting: three rounds of (wait 30s for the socket, then try a
    # different way of starting it). `systemctl enable --now` is included because a daemon that is
    # installed but not enabled comes back dead after any restart, and `service` covers a box where
    # systemd is not the thing managing it. Only after all three rounds fail is the box lost - the
    # earlier version failed on the first 30s timeout, which would have turned a slow-starting daemon
    # into a discarded gateway.
    _dockok=0
    for _round in 1 2 3; do
      for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do
        if sudo -n docker info >/dev/null 2>&1; then _dockok=1; break; fi
        sleep 2
      done
      [ "$_dockok" = 1 ] && break
      echo "docker daemon not answering (round $_round); attempting to start it"
      sudoq systemctl enable --now docker >/dev/null 2>&1 \
        || sudo -n systemctl restart docker >/dev/null 2>&1 \
        || sudo -n service docker restart >/dev/null 2>&1 || true
    done
    if [ "$_dockok" != 1 ]; then
      # The box is lost either way, so spend a second saying WHY - a bare "the daemon never answered"
      # sends the next person to ssh into a machine that has already been terminated.
      # NAME THE RIGHT CULPRIT. Every probe below runs through sudo, so if sudo itself is refusing,
      # "the daemon never answered" is a claim about docker built entirely from a failure to ASK it -
      # which is how fourteen gateways were reported as docker failures on 2026-07-30. Check the tool
      # before blaming the subject.
      if ! sudo -n true 2>/dev/null; then
        echo "PROVISION FAILED: passwordless sudo is refusing, so the docker daemon was never actually probed"
        echo "  this is a RIG failure. Do NOT read it as a docker or gateway fault."
        exit 1
      fi
      echo "PROVISION FAILED: docker installed but the daemon never answered on /var/run/docker.sock after 3 rounds (~90s)"
      echo "  docker binary : $(command -v docker || echo MISSING)"
      echo "  systemctl     : $(sudo -n systemctl is-active docker 2>&1 | head -1)"
      echo "  socket        : $(ls -l /var/run/docker.sock 2>&1 | head -1)"
      echo "  last journal  : $(sudo -n journalctl -u docker -n 5 --no-pager 2>&1 | tail -5)"
      exit 1
    fi
    python3 -c "import psutil" 2>/dev/null || { echo "PROVISION FAILED: python3-psutil did not install on this box"; exit 1; }' >>"$glog" 2>&1
  prov_rc=$?
  [ "$prov_rc" -ne 255 ] && break
  glog_echo "ssh could not establish a session for provisioning (rc=255, attempt $_try/3) - retrying rather than losing the box"
  sleep 10
  done
  # A FAILED PROVISION MUST END THE BOX, not be discovered as a broken gateway later.
  #
  # This exit code was previously ignored. The remote block runs under `set -e`, so a failed apt
  # aborts it before the `command -v docker` guard above can fire - and the run then continued onto a
  # box with no docker, spent minutes on it, and published INCOMPLETE with "never became ready",
  # which points at the entrant instead of at the box. Losing the box here is the honest outcome:
  # nothing was measured, so nothing about the gateway was learned.
  #
  # Captured on the line immediately after the ssh: anything between them could overwrite $?.
  if [ "$prov_rc" -ne 0 ]; then
    glog_echo "PROVISION FAILED (deps did not install; see above) - tearing down this box rather than measuring on it"
    return 1
  fi

  # THE BOX GETS THE FILES IT NEEDS, AT AN EXACT COMMIT: its own gateway directory and the harness files
  # named here, not this laptop's working tree and not the whole repository.
  #
  # `git archive` reads the commit itself, so a file that is staged or edited here but not committed cannot
  # reach a box, a published number traces to the revision that produced it, and the executable bit a
  # source-built gateway's build.sh needs arrives as the commit records it (lib/fetch_modes_test.sh). A path
  # that is not in the commit fails the archive. Sent over SSH: no repository credentials reach a box.
  glog_echo "fetching $gw + rig.sh @ ${BENCH_COMMIT:0:12} ..."; local _t0=$SECONDS
  local _ship=("gateways/$gw" lib/rig.sh lib/gateway_build_provenance.py lib/box_qualify_preflight.py)
  local _files; _files="$(git -C "$HERE" ls-tree -r --name-only "$BENCH_COMMIT" -- "${_ship[@]}" 2>/dev/null)"
  if ! printf '%s\n' "$_files" | grep -qF "gateways/$gw/"; then
    glog_echo "FETCH FAILED: commit ${BENCH_COMMIT:0:12} contains no gateways/$gw - refusing to measure"
    return 1
  fi
  (set -o pipefail; git -C "$HERE" archive "$BENCH_COMMIT" "${_ship[@]}" | \
    ssh "${SSHOPT[@]}" ubuntu@"$ip" 'set -e; rm -rf ~/benchmarking; mkdir -p ~/benchmarking; tar -xf - -C ~/benchmarking')
  local _up_rc=$?
  if [ "$_up_rc" -ne 0 ]; then
    glog_echo "FETCH FAILED (rc=$_up_rc) - harness incomplete; refusing to measure a partial tree, tearing down this box"
    return 1
  fi
  local _n; _n="$(printf '%s\n' "$_files" | grep -c .)"
  glog_echo "fetched $_n file(s) in $((SECONDS-_t0))s"

  # Identical CI artifacts on every box; no rolling release fetch and no build on the measurement path.
  # lib/verify_rig.py accepts an x86 bundle under any of these names; the box always asks for otb-$ARCH and
  # mock-$ARCH, so a bundle named otherwise is linked under those once its checksums have been verified.
  local _rig_arch="$ARCH" _sfx
  if [ "$ARCH" = x86 ]; then
    for _sfx in x86 amd64 x86_64; do
      if [ -f "$BENCH_RIG_DIR/otb-$_sfx" ] && [ -f "$BENCH_RIG_DIR/mock-$_sfx" ]; then _rig_arch="$_sfx"; break; fi
    done
  fi
  ssh "${SSHOPT[@]}" ubuntu@"$ip" 'mkdir -p ~/benchmarking/rig' >>"$glog" 2>&1 \
    && scp "${SSHOPT[@]}" "$BENCH_RIG_DIR/otb-$_rig_arch" "$BENCH_RIG_DIR/mock-$_rig_arch" "$BENCH_RIG_DIR/SHA256SUMS" ubuntu@"$ip":benchmarking/rig/ >>"$glog" 2>&1 \
    || { glog_echo "RIG COPY FAILED: otb-$_rig_arch, mock-$_rig_arch and SHA256SUMS did not reach the box (see above) - tearing down this box"; return 1; }
  ssh "${SSHOPT[@]}" ubuntu@"$ip" "want=$ARCH have=$_rig_arch;" 'set -e; cd ~/benchmarking; ln -s rig verification-rig; sed "s@rig/@verification-rig/@g" rig/SHA256SUMS | sha256sum -c -; chmod +x rig/otb-* rig/mock-*; for b in otb mock; do [ -e "rig/$b-$want" ] || ln -s "$b-$have" "rig/$b-$want"; done; printf "{\"assets\":[]}" > rig/release.json' >>"$glog" 2>&1 \
    || { glog_echo "RIG COPY FAILED: the rig on the box did not pass its checksums or could not be set up (see above) - tearing down this box"; return 1; }
  # A candidate built locally (`docker save` archive) travels to the box; a registry ref is pulled there.
  if [ -n "${BENCH_CANDIDATE_ARCHIVE:-}" ]; then
    scp "${SSHOPT[@]}" "$BENCH_CANDIDATE_ARCHIVE" ubuntu@"$ip":benchmarking/candidate-image.tar >>"$glog" 2>&1 || { glog_echo "CANDIDATE: archive upload failed"; return 1; }
  fi

  # ── BOX QUALIFICATION, right here: the harness is on the box, nothing has been built or launched
  # yet, and the 6x6 has not started. This is the last moment at which rejecting the box is cheap.
  if [ "$BENCH_QUALIFY" = 1 ]; then
    if ! qualify_box "$gw" "$ip" "$glog" glog_echo "$attempt"; then
      return "$BQ_RC_REPLACE"          # RETURN trap terminates this box; the caller launches a replacement
    fi
  else
    glog_echo "BENCH_QUALIFY=0 - neither the preflight nor the band check will reject this box; the engine still records rig.box_qualify in the snapshot"
  fi

  # ── per-suite staged pull + promote guard, factored out so it can run INCREMENTALLY during the run
  # AND once more at the end. Idempotent: pulls results/<suite>/<gw>.json to a staging
  # file and lets the promote guard decide. Sets three caller-scope maps by suite: _pull_state (unset |
  # ok | stale | missing) and _pull_rc. Returns 0 when a fresh result was promoted (so the incremental
  # loop can stop re-pulling a suite it already captured); 1 when there is nothing (new) to promote.
  #   0 = promoted a fresh result   1 = no fresh result this call (missing/guard-held/transient)
  pull_suite() { # suite
    local suite="$1"
    mkdir -p "$HERE/results/$suite"
    local staged="$HERE/results/$suite/.incoming-$gw.json"
    # RETRY the rsync: a dropped SSH/rsync ("unexpected end of file") must NOT silently leave stale
    # data behind. Try up to 4 times with a pause; rsync 23 = remote file genuinely absent (the suite
    # has not produced a result YET, or produced none), which we treat as "nothing to pull", NOT a
    # transient to retry forever.
    rm -f "$staged"; local ok=0 attempt rc
    for attempt in 1 2 3 4; do
      rsync -az --timeout=60 -e "$RSYNC_SSH" "ubuntu@$ip:~/benchmarking/results/$suite/$gw.json" "$staged" >>"$glog" 2>&1
      rc=$?
      if [[ $rc -eq 0 && -f "$staged" ]]; then ok=1; break; fi
      if [[ $rc -eq 23 ]]; then break; fi   # remote file missing: no result yet, do not retry
      glog_echo "rsync $suite/$gw.json attempt $attempt failed (rc=$rc) - retrying in 10s"
      sleep 10
    done
    _pull_rc[$suite]=$rc
    if [[ $ok -eq 1 ]]; then
      # Pull to a staging file, then let the promote guard decide. BULLETPROOF: a boot/build failure
      # (status 000, "failed to boot", missing entrypoint) must NEVER overwrite a committed served
      # result. The guard keeps the good data and logs loudly; a real result promotes normally.
      if python3 "$HERE/lib/promote_guard.py" "$suite" "$HERE/results/$suite/$gw.json" "$staged" >>"$glog" 2>&1; then
        mv -f "$staged" "$HERE/results/$suite/$gw.json"; _pull_state[$suite]=ok
        glog_echo "pulled $suite/$gw.json"; return 0
      else
        glog_echo "GUARD kept prior $suite/$gw.json (incoming was a boot/build failure)"; rm -f "$staged"
        _pull_state[$suite]=stale; return 1
      fi
    else
      rm -f "$staged"; _pull_state[$suite]=missing; return 1
    fi
  }

  # The OOTB config sidecar is written on the box by harness_write_config to
  # ~/benchmarking/results/config/<gw>.txt (lib/harness.sh:74-77); pull it alongside the suite JSONs,
  # since publish_gateway stages it separately from them. rc=23 (remote absent: a gateway with no
  # gw_config hook writes no sidecar) is treated as "no config", exactly like a missing suite JSON, not
  # an error, not retried forever.
  pull_config() {
    mkdir -p "$HERE/results/config"
    local dest="$HERE/results/config/$gw.txt" staged="$HERE/results/config/.incoming-$gw-$iid.txt"
    rm -f "$staged"; local attempt rc
    for attempt in 1 2 3 4; do
      rsync -az --timeout=60 -e "$RSYNC_SSH" "ubuntu@$ip:~/benchmarking/results/config/$gw.txt" "$staged" >>"$glog" 2>&1
      rc=$?
      if [[ $rc -eq 0 && -f "$staged" ]]; then mv -f "$staged" "$dest"; glog_echo "pulled config/$gw.txt"; return 0; fi
      if [[ $rc -eq 23 ]]; then rm -f "$staged"; return 1; fi   # no sidecar on the box (no gw_config hook)
      glog_echo "rsync config/$gw.txt attempt $attempt failed (rc=$rc) - retrying in 10s"
      sleep 10
    done
    rm -f "$staged"; return 1
  }

  # The snapshot artifacts are written on the box at
  # ~/benchmarking/results/snapshots/result_<gw>_<measured_at>.json, a different path/filename shape than
  # the per-suite results, so they need their own pull. Every run's snapshot is kept, never overwritten.
  # rc=23 is "no results/snapshots/ on the box, nothing to pull" for a run that failed. After .run-done=0 the
  # directory exists, so there it is rsync's other meaning (some files could not be written HERE) and an error.
  #
  # Sets _new_snaps: this run's snapshot files, one path per line. They are the names ON THE BOX, which is a
  # fresh machine holding only this run's. What is already in $snapdir decides nothing: watch-busbar.sh or
  # `harvest` may have copied this very file first, and older runs' files are always there. So the pull lands
  # in an empty directory of the box's own and moves from it.
  pull_snapshots() {
    local attempt rc f stage="$QUALIFY_DIR/incoming-$RUN_ID-$iid"
    mkdir -p "$snapdir" "$stage"
    for attempt in 1 2 3 4; do
      # Filter with rsync's OWN --include/--exclude rather than a wildcard in the remote path: a remote
      # glob only works if the remote shell expands it, which rsync's --protect-args (default-on in some
      # builds) suppresses. The filter is evaluated by rsync itself, so it behaves identically either
      # way, and it can never pull a sibling gateway's snapshot into this box's publish.
      rsync -az --timeout=60 -e "$RSYNC_SSH" \
        --include="result_${gw}_*.json" --exclude='*' \
        "ubuntu@$ip:~/benchmarking/results/snapshots/" "$stage/" >>"$glog" 2>&1
      rc=$?
      if [[ $rc -eq 0 ]]; then
        _new_snaps=""
        for f in "$stage"/result_"$gw"_*.json; do
          [ -e "$f" ] || continue
          mv -f "$f" "$snapdir/" 2>>"$glog" || { rc=mv; break; }
          _new_snaps+="$snapdir/${f##*/}"$'\n'
        done
      fi
      if [[ $rc = 0 || ( $rc = 23 && "$sentinel" != 0 ) ]]; then
        rmdir "$stage" 2>/dev/null
        if [ -n "$_new_snaps" ]; then
          glog_echo "pulled snapshots/result_${gw}_*.json ($(printf '%s' "$_new_snaps" | grep -c .) from this box)"; return 0
        fi
        glog_echo "no snapshot artifact on the box for $gw (nothing to pull)"; return 1
      fi
      glog_echo "rsync snapshots/result_${gw}_*.json attempt $attempt failed (rc=$rc) - retrying in 10s"
      sleep 10
    done
    _snap_pull_failed=1
    return 1
  }

  # keep_box takes the box away from teardown, release_box hands it back (see box_mark). The caller also drops
  # or restores its own RETURN trap, which a nested function cannot do for it. The pipe comes first: a builtin
  # write, so a job killed right after it has still kept its box.
  keep_box() {
    printf '+%s\n' "$iid" >&"$KEEP_FD"
    mv -f "$(box_mark pending "$iid")" "$(box_mark kept "$iid")" 2>/dev/null || echo "$_keep_msg" >&2
  }
  release_box() {   # the mark goes back to pending, so that the box can be kept again
    local k; k="$(box_mark kept "$iid")"
    [ ! -e "$k" ] || mv -f "$k" "$(box_mark pending "$iid")" 2>/dev/null || rm -f "$k"
    printf -- '-%s\n' "$iid" >&"$KEEP_FD"
  }

  # The snapshot is the artifact; there are no per-suite JSONs any more. The engine writes only
  # results/snapshots/<gw>.json and the timestamped result_<gw>_<measured_at>.json. No legacy suite is
  # pulled by default, and freshness is judged on the snapshot alone (below). An explicit SUITES=... still
  # drives the old per-suite pull for an ad-hoc re-run of a retired suite.
  local ALL_SUITES="${SUITES:-}"
  declare -A _pull_state=() _pull_rc=(); local suite
  for suite in $ALL_SUITES; do _pull_state[$suite]=unset; _pull_rc[$suite]=0; done

  # A KEPT BOX IS ENDED BY NOBODY BUT ITSELF, so see its shutdown timer (this file is how systemd lists one)
  # before the run starts, and arm it if the boot script did not.
  local _self_ends=0
  for _try in 1 2 3; do
    ssh "${SSHOPT[@]}" ubuntu@"$ip" "t=/run/systemd/shutdown/scheduled; [ -e \$t ] || sudo -n shutdown -h +$BENCH_MAX_MIN; [ -e \$t ]" >>"$glog" 2>&1 && { _self_ends=1; break; }
    sleep 5
  done
  [ "$_self_ends" = 1 ] || glog_echo "WARNING: could not confirm the shutdown timer of $iid - it depends on this run to terminate it"

  glog_echo "running $gw (latency + RPS + memory) - detached on box; pulling each suite as it completes"
  # Launch run-all.sh detached on the box (setsid + nohup) writing a sentinel with its real exit code on
  # completion, instead of a single blocking ssh: a blocking ssh only returns when run-all.sh finishes,
  # so a box that self-terminates mid-run would forfeit every already-written suite JSON, not just the
  # in-flight one. Detaching lets us stream each suite's result off-box as run-all.sh writes it, so a
  # late box death loses at most the running suite.
  #
  # The remote script is uploaded as a quoted heredoc, not interpolated into the ssh command line:
  # nothing in it expands locally, ever. The orchestrator's values are prepended as a printf %q export
  # preamble, and the finished script is written to the box and then launched detached. This matters
  # because an unquoted body would let the ORCHESTRATOR's own shell expand quotes, backticks, and
  # variables like $PWD inside the remote script before the box ever saw it.
  local _run_sh
  _run_sh="$(
    printf 'export BENCH_RIG_ORIGIN=%q\n' "${BENCH_RIG_ORIGIN:-}"
    printf 'export BENCH_HARDWARE=%q BENCH_ARCH=%q\n' "$HW_LABEL" "$ARCH"
    printf 'export BENCH_ENGINE_COMMIT=%q BENCH_ENGINE_DIRTY=%q\n' "$BENCH_ENGINE_COMMIT" "$BENCH_ENGINE_DIRTY"
    # THE BOX GETS WHAT IS WRITTEN HERE, and nothing else. `export` in this orchestrator sets a
    # variable in THIS shell; the box runs a different shell on a different machine, so a value that
    # is not printed into this script simply does not exist there.
    #
    # That is how the box qualification stayed inert after being "fixed": the baseline was computed,
    # exported locally, logged locally, and never shipped - so the engine read no baseline, seeded,
    # and reported outcome=seed with samples=0 exactly as it always had. The orchestrator's own log
    # line said 497862 while the snapshot said null, which is the kind of disagreement that makes a
    # guard look alive when it is not.
    printf 'export OTB_QUALIFY_BASELINE=%q\n' "${OTB_QUALIFY_BASELINE:-}"
    printf 'export OTB_QUALIFY_MIN_RPS=%q\n' "${OTB_QUALIFY_MIN_RPS:-300000}"
    printf 'export BENCH_QUALIFY=%q BENCH_QUALIFY_BAND_PCT=%q\n' "${BENCH_QUALIFY:-1}" "${BENCH_QUALIFY_BAND_PCT:-8}"
    printf 'export SUITES=%q\n' "$ALL_SUITES"
    # Narrow the grid for HARNESS iteration. The grid is dialects x dialects, so one dialect is one
    # cell and a debugging run costs seconds instead of the full 6x6. Unset for a real run, which is
    # what a field measurement always uses.
    # OTB_CELLS names exact ingress>egress cells (e.g. one cell of a rebuilt gateway); unset walks all.
    printf 'export OTB_DIALECTS=%q OTB_CELLS=%q OTB_MIN_CONC=%q OTB_MAX_CONC=%q\n' \
      "${OTB_DIALECTS:-}" "${cells:-${OTB_CELLS:-}}" "${OTB_MIN_CONC:-}" "${OTB_MAX_CONC:-}"
    # CANDIDATE CHECK: an overridden gateway image (a pre-release build) on the same pinned instrument.
    printf 'export BENCH_CANDIDATE_IMAGE=%q BENCH_CANDIDATE_ARCHIVE=%q\n' "${BENCH_CANDIDATE_IMAGE:-}" "${BENCH_CANDIDATE_ARCHIVE:+candidate-image.tar}"
    # gw is the orchestrator's loop variable and is not otherwise exported to the box, so it must be
    # written literally here (not `\$gw`, which would reach the box as an unset name).
    printf 'gw=%q\n' "$gw"
    cat <<'REMOTE'
# Every relative path below is relative to the repo, so anchor it rather than inheriting a cwd from
# the login shell that starts this script.
cd ~/benchmarking || exit 1
# Same flapping-sudo wrapper the provision block defines, redefined here because this heredoc is a
# SEPARATE script with its own shell - a `sudoq` inherited by name would be an undefined command,
# and the two calls below are `|| true`, so it would have failed SILENTLY and left the ephemeral
# port range at its default. That range is where `run::host_connection_ceiling` gets its number, so
# a silent miss there does not break the run, it quietly changes the ceiling every sweep is read
# against. See the provision block for why one attempt is not enough.
sudoq() {
  local i
  for i in 1 2 3 4 5 6 7 8; do
    sudo -n "$@" && return 0
    sleep 2
  done
  echo "RIG: sudo -n $1 failed 8 times over ~16s (passwordless sudo is flapping on this box)" >&2
  return 1
}
# THE MEASURING INSTRUMENT NEEDS AS MANY SOCKETS AS THE THING IT MEASURES.
#
# The load generator opens ONE connection per unit of concurrency, so a sweep to c=4096 needs 4096
# file descriptors in THIS process. Ubuntu's default soft limit is 1024, and the hard limit is
# 1048576 - so the cap is ours to lift and costs nothing.
#
# Left unlifted this is not a slow measurement, it is a WRONG one: every connection past ~1020 fails
# instantly with EMFILE, the generator counts those as failed requests, and the failure is
# attributed to the gateway. A whole field run showed all ten gateways clean at c=512 and failing at
# exactly c=1024 - ten unrelated projects in Go, Rust, Python and Lua do not share a ceiling, and
# that number is the default this line raises. Every sustained@20ms figure in that run was our own
# fd limit wearing the gateway's name.
#
# The unfairness was the sharpest part: the docker daemon config above already grants CONTAINERS
# 1048576, so the gateways under test had a thousand times the sockets of the harness measuring them.
# This restores what perf/run.sh used to do for the native side before it was retired in the Rust
# rewrite (commit d7fc1f4), which removed the raise and left the comment describing it.
ulimit -n 1048576 2>/dev/null || ulimit -n "$(ulimit -Hn)" 2>/dev/null || true
echo "[rig] loadgen/mock fd limit: $(ulimit -Sn) (hard $(ulimit -Hn))"

# EPHEMERAL PORTS ARE THE REAL CONCURRENCY CEILING, so widen them deliberately rather than inherit
# a default nobody chose.
#
# A TCP connection needs a unique (src ip, src port, dst ip, dst port). Every load window drives ONE
# destination, so simultaneous connections cannot exceed this host's ephemeral source ports. Stock
# Linux gives 32768-60999, about 28,000 - below what a fast gateway can be driven to, and the moment
# it is reached `connect` returns EADDRNOTAVAIL, which the generator used to count as the gateway
# refusing. Raising fd limits alone never helped: descriptors were never the binding constraint.
#
# 16384 as the floor because every port this rig binds is below it (mock 8000; gateways 3000, 8080,
# 8101, 8102, 8787, 9080, 12000; plano's envoy internals up to 12001) - an ephemeral range reaching
# down into those could steal a port before the service binds it, which would look like a gateway
# that failed to start. The engine derives its search ceiling from whatever this ends up being
# (`run::host_connection_ceiling`), so this is the only place the number is decided.
#
# tcp_tw_reuse because a closed connection holds its port through TIME_WAIT: without recycling, a
# window that cycles connections exhausts the range well below its size. This is the safe direction
# of that knob - it permits reuse for OUTBOUND connections only.
sudoq sysctl -w net.ipv4.ip_local_port_range="16384 65535" >/dev/null 2>&1 || true
sudoq sysctl -w net.ipv4.tcp_tw_reuse=1 >/dev/null 2>&1 || true
echo "[rig] ephemeral ports: $(cat /proc/sys/net/ipv4/ip_local_port_range 2>/dev/null || echo unknown) (tw_reuse=$(cat /proc/sys/net/ipv4/tcp_tw_reuse 2>/dev/null || echo unknown))"
# THE MOCK'S ACCEPT QUEUE. A gateway that does not pool upstream connections opens about one mock
# connection per in-flight request, so at the top of the ladder thousands of SYNs reach the mock at
# once. The mock asks listen(2) for a 65535 backlog, but the kernel silently clamps that to
# net.core.somaxconn (4096 on Ubuntu 24.04), and a full queue drops SYNs that the load generator
# then charges to the gateway. tcp_max_syn_backlog is the half-open queue in front of it. Both are
# raised here, logged, and refused below if they did not take, because a silent miss changes the
# high-concurrency numbers rather than breaking the run. The engine records the effective values in
# the snapshot's rig block.
sudoq sysctl -w net.core.somaxconn=65535 >/dev/null 2>&1 || true
sudoq sysctl -w net.ipv4.tcp_max_syn_backlog=65535 >/dev/null 2>&1 || true
# ENGINE v1.2: THE MOCK ALSO ANSWERS DNS ON :53 AND HTTPS ON :443, as the unprivileged user it has
# always run as. Lowering the unprivileged-port floor to 53 is what lets it bind them without root;
# nothing else on this disposable box binds below 1024. A mock that still cannot bind refuses to
# start, and the readiness check below then refuses the run.
sudoq sysctl -w net.ipv4.ip_unprivileged_port_start=53 >/dev/null 2>&1 || true
# Disable nf_conntrack on loopback for every gateway: loopback traffic between loadgen, gateway,
# and mock does not need connection tracking, and netfilter hooks otherwise tax every packet.
# Idempotent: check with -C before appending with -A. The check is not retried (no sudoq): on a fresh box
# "no such rule" is its normal answer, and a rule appended twice does no harm.
if command -v iptables >/dev/null 2>&1; then
  sudo -n iptables -t raw -C PREROUTING -i lo -j NOTRACK >/dev/null 2>&1 \
    || sudoq iptables -t raw -A PREROUTING -i lo -j NOTRACK >/dev/null 2>&1 || true
  sudo -n iptables -t raw -C OUTPUT -o lo -j NOTRACK >/dev/null 2>&1 \
    || sudoq iptables -t raw -A OUTPUT -o lo -j NOTRACK >/dev/null 2>&1 || true
  echo "[rig] loopback NOTRACK: $(sudoq iptables -t raw -S 2>/dev/null | grep -cE 'lo -j (NOTRACK|CT --notrack)' || true) rules"
fi
_somaxconn="$(cat /proc/sys/net/core/somaxconn 2>/dev/null || true)"
echo "[rig] listen backlog: somaxconn=${_somaxconn:-unknown} tcp_max_syn_backlog=$(cat /proc/sys/net/ipv4/tcp_max_syn_backlog 2>/dev/null || echo unknown)"
case "$_somaxconn" in
  '' | *[!0-9]*) _somaxconn=0 ;;
esac
if [ "$_somaxconn" -lt 65535 ]; then
  echo "RIG PREFLIGHT FAILED: net.core.somaxconn is ${_somaxconn} (< 65535), so the mock's listen backlog"
  echo "  would be clamped below the 65535 it requests and SYN drops would be charged to the gateway."
  echo 126 > .run-done
  exit 0
fi
# The checkout is sparse (gateways + lib only), so results/ does not exist here and the snapshot
# writer does not create its own output directory - it reports an error and writes nothing.
mkdir -p results/snapshots
source ~/.cargo/env 2>/dev/null || true
export CORES=0-3 LOADCORES=4-9 MOCKCORES=10-15
export CAP_MIB=24000
sudo -n true 2>/dev/null && sudo chmod 666 /var/run/docker.sock || true
# PULL THE RIG. Nothing is built here.
#
# The engine, the mock and the load generator are prebuilt for this arch and were copied to rig/ from the
# operator's verified BENCH_RIG_DIR, so a bench box is a bare OS plus docker. That is what makes every box
# identical, and it is why the box installs no toolchain: a build on the box is a difference between
# boxes, and every difference between boxes is a difference in the numbers.
#
# The only thing that ever builds here is a gateway with no official artifact for this arch, and
# that is a matter for the gateway itself, done before the memory baseline is taken.
export RIG_URL="file://$PWD/rig" RIG_API="file://$PWD/rig/release.json"
source lib/rig.sh
fetch_rig "$PWD" || { echo rig fetch FAILED; echo 126 > .run-done; exit 0; }
# Record which mock this run used. rig is a moving tag, so the same URL can serve different binaries
# over time; rig.sh has just fetched it and can hash it, and the engine cannot work that out for itself,
# so hand it over the same way the commit is handed over. Empty stays empty: the engine publishes an
# absent block rather than inventing one.
export OTB_RIG_MOCK_ORIGIN="$RIG_MOCK_ORIGIN"
export OTB_RIG_MOCK_SHA256="$(_rig_sha256 "$MOCK")"
export OTB_RIG_MOCK_UPDATED_AT="$(_rig_asset_updated_at "mock-$BENCH_ARCH")"
export OTB_RIG_URL="${BENCH_RIG_ORIGIN:-$RIG_URL}"
# rig.sh puts what it fetches in bin/; the run invokes ./otb. RIG_URL comes from rig.sh, so the
# engine is fetched from the same release the rest of the rig came from, named once.
#
# Use BENCH_ARCH, not ARCH: ARCH belongs to the orchestrator and is not exported to the box, so it
# would be unset here and the URL would end in "otb-" (404).
curl -fsSL -o ./otb "$RIG_URL/otb-$BENCH_ARCH" && chmod +x ./otb
if [ ! -x ./otb ]; then
  echo "engine binary not fetched: otb-$BENCH_ARCH missing from the rig release"
  echo 126 > .run-done
  exit 0
fi
# THE LABEL MUST BE WHAT WAS PULLED, AND THE BINARY IS ASKED RATHER THAN TRUSTED.
#
# This box is HANDED the engine from the operator's BENCH_RIG_DIR; it does not build it. The commit that
# lands in every artifact came from BENCH_ENGINE_COMMIT, which the orchestrator set from its OWN
# checkout - so the stamp recorded what the operator intended to run, and nothing compared it to the
# binary that ran.
#
# 2026-08-03: a snapshot was stamped 0ce7a907 and measured by an engine containing no line of it. The
# fixes were pushed to a branch, the rig of that time was rebuilt only on a push to `main`, and every
# box fetched the previous artifact. Grepping the binary on the box for two strings that exist only in
# the newer commit found neither. A whole validation run measured the wrong engine and said otherwise.
#
# The binary now carries the commit it was built from, so the two can be compared. A mismatch is fatal:
# a run that cannot prove which engine it used cannot produce a comparable measurement, and publishing
# one anyway is how a board ends up mixing instruments while every row claims the same stamp.
_otb_built_from="$(./otb engine-commit 2>/dev/null | tr -d '[:space:]')"
if [ -z "$_otb_built_from" ]; then
  echo "ENGINE STAMP UNVERIFIABLE: the fetched otb reports no build commit."
  echo "  It predates the baked-in stamp, so which engine this box would measure on cannot be"
  echo "  established. Point BENCH_RIG_DIR at a rig built by the verify-engine workflow (or rig/frozen/<commit>)."
  echo 126 > .run-done
  exit 0
fi
if [ -n "$BENCH_ENGINE_COMMIT" ] && [ "$_otb_built_from" != "$BENCH_ENGINE_COMMIT" ]; then
  echo "ENGINE MISMATCH - refusing to measure."
  echo "  the run would stamp : $BENCH_ENGINE_COMMIT"
  echo "  the binary is from  : $_otb_built_from"
  echo "  BENCH_RIG_DIR does not hold the rig for the commit this run pins. Use rig/frozen/<commit>, or build"
  echo "  it by running the verify-engine workflow (manual dispatch) on that commit."
  echo 126 > .run-done
  exit 0
fi
echo "[rig] engine verified: otb built from ${_otb_built_from} matches the commit this run stamps"
# AND THE STAMP IS THE BINARY'S OWN ANSWER FROM HERE ON. The two are equal by the check above, so
# this changes nothing today - it changes what happens the day they diverge again. Deriving the
# published commit from the artifact means the stamp cannot outlive the check that verified it.
BENCH_ENGINE_COMMIT="$_otb_built_from"
export BENCH_ENGINE_COMMIT
# THE MOCK RUNS PINNED, IN ITS OWN PROCESS, on its own cores. The three-way split - gateway 0-3,
# load generator 4-9, mock 10-15 - IS the comparability basis of every published number, so a mock
# sharing cores with either of the others measures a different machine.
pkill -f "bin/mock-$BENCH_ARCH" 2>/dev/null; sleep 1
# The mock answers all six dialects by path, so a gateway that forwards the client's ingress request
# VERBATIM still gets a plausible 200 back and would be scored as having a translation it does not
# have. Recording is what makes that detectable: the mock keeps, per dialect, whether the body it
# actually received matched that dialect's request shape, and the runner reads it off /__mock/state.
# Without this the reverification is dead code and every capability verdict is a status-code guess.
#
# RECORDING IS NOT TURNED ON HERE. The mock boots quiet and the engine turns recording on around its
# one re-verification request per cell, then off again (POST /__mock/record). That is deliberate:
# this mock's own throughput is the reference every gateway's number is judged against. A recorded
# request takes a process-wide lock, so leaving recording on for the millions of requests in the
# throughput and memory windows would slow the reference instrument and understate every gateway
# measured against it, all by the same cause and so without any of them looking wrong. The
# mock is also the least-touched, most-trusted code in the harness; it stays in exactly the state
# every previously published number was taken against, and pays the recording cost once per cell.
# ENGINE v1.2: --tls-port and --dns add the HTTPS listener and the catch-all DNS responder (both
# answer as 127.0.0.1, the address every gateway reaches the mock on). The engine points the box
# resolver at the responder only after the gateway's image pull/build, and restores it at the end.
# A v1.1 mock ignores both flags.
setsid taskset -c $MOCKCORES ./bin/mock-$BENCH_ARCH --port 8000 --tls-port 443 --dns 127.0.0.1:53 </dev/null >mock.log 2>&1 &
# Give it a moment to bind, then refuse to measure anything if it did not: every not-served verdict
# is conditioned on the mock being up, so a run against a dead mock publishes rig failures as
# gateway capability denials. (Any HTTP answer counts as bound; the loop used to fall through to
# the measurement either way.)
_mock_up=0
for i in $(seq 1 30); do
  curl -s -m2 -o /dev/null -X POST 127.0.0.1:8000/v1/chat/completions \
    -H "content-type: application/json" -d "{}" && { _mock_up=1; break; }
  sleep 1
done
if [ "$_mock_up" != 1 ]; then
  echo "RIG FAILURE: the mock never answered on 127.0.0.1:8000 within 30s - refusing to measure (mock.log follows)"
  tail -20 mock.log 2>/dev/null
  echo 125 > .run-done
  exit 0
fi
# FAIL-FAST BOX QUALIFICATION (BEFORE prefetch, docker pull/load, or gateway benchmark):
# Run 3 x 8s direct mock windows at c=32 (matching 2026-11-10-d240badd-arm64.json), compute the
# median, and enforce the -BENCH_QUALIFY_BAND_PCT floor (default -8%) and the fixed +30% ceiling. An out-of-band box aborts here in
# ~3 min with sentinel 75 so the controller tears it down immediately and retries in another region.
if [ "${BENCH_QUALIFY:-1}" = 1 ]; then
  python3 lib/box_qualify_preflight.py run \
    --otb ./otb \
    --mock-addr 127.0.0.1:8000 \
    --path /v1/chat/completions \
    --concurrency 32 \
    --duration 8 \
    --windows 3 \
    --load-cores "$LOADCORES" \
    --baseline "${OTB_QUALIFY_BASELINE:-}" \
    --band-pct "${BENCH_QUALIFY_BAND_PCT:-8}" \
    --out box-qualify-preflight.json
  _bq_rc=$?
  if [ "$_bq_rc" -ne 0 ]; then
    echo "[qualify] pre-benchmark qualification FAILED (rc=$_bq_rc) - skipping gateway benchmark"
    echo 75 > .run-done
    if sudoq shutdown -h +10 2>/dev/null; then
      echo "[box] qualification failed; results held briefly for diagnostic pull, then self-terminate"
    fi
    exit 0
  fi
fi
# BEFORE THE PREFETCH, which reads launch.image from the manifest this rewrites (plano builds its Python
# environment from that image): the other order runs the candidate on the published image's files.
if [ -n "${BENCH_CANDIDATE_IMAGE:-}" ]; then
  # The candidate replaces ONLY the image the manifest launches; config, cores, mock and engine are the
  # pinned field's. Loaded or pulled here so its digest is recorded before anything is measured.
  if [ -n "${BENCH_CANDIDATE_ARCHIVE:-}" ]; then
    docker load -i "$BENCH_CANDIDATE_ARCHIVE" || { echo "CANDIDATE: docker load failed"; echo 128 > .run-done; exit 0; }
  else
    docker pull "$BENCH_CANDIDATE_IMAGE" || { echo "CANDIDATE: docker pull $BENCH_CANDIDATE_IMAGE failed"; echo 128 > .run-done; exit 0; }
  fi
  python3 - "gateways/$gw/definition.json" "$BENCH_CANDIDATE_IMAGE" <<'PY' || { echo "CANDIDATE: manifest has no docker launch image to replace"; echo 128 > .run-done; exit 0; }
import json, sys
path, image = sys.argv[1], sys.argv[2]
d = json.load(open(path))
if (d.get('launch') or {}).get('kind') != 'docker' or not d['launch'].get('image'):
    sys.exit(1)
d['launch']['image'] = image
json.dump(d, open(path, 'w'), indent=2)
PY
  docker image inspect "$BENCH_CANDIDATE_IMAGE" --format '{"ref":"'"$BENCH_CANDIDATE_IMAGE"'","id":"{{.Id}}","repo_digests":{{json .RepoDigests}},"architecture":"{{.Architecture}}"}' > candidate-image.json \
    || { echo "CANDIDATE: cannot inspect $BENCH_CANDIDATE_IMAGE"; echo 128 > .run-done; exit 0; }
  echo "CANDIDATE image: $(cat candidate-image.json)"
fi
# ENGINE v1.2 PREFETCH. The engine cuts every outbound name over to the mock once the gateway is set
# up, so a gateway whose own start-up needs the network (a dependency download, not the measurement)
# fetches it here, while the box still has real DNS. Optional and per gateway: gateways/<gw>/prefetch.sh.
if [ -f "gateways/$gw/prefetch.sh" ]; then
  echo "[rig] prefetch: gateways/$gw/prefetch.sh (real DNS, before the engine starts)"
  bash "gateways/$gw/prefetch.sh" || { echo "RIG FAILURE: gateways/$gw/prefetch.sh failed - refusing to measure"; echo 126 > .run-done; exit 0; }
fi
# Refuse the run outright if the setup is wrong, rather than discovering it as a gateway that will
# not boot after the box-hours are already spent.
./otb validate "gateways/$gw" || { echo 127 > .run-done; exit 0; }
export OTB_RUN_ID="__RUN_ID__"
_otb_finished=0
_box_cleanup() {
  trap '' INT TERM HUP
  if [ "$_otb_finished" != 1 ]; then
    ./otb cleanup "$OTB_RUN_ID" >/dev/null 2>&1 || true
    if [ -e /etc/resolv.conf.otb-saved ] || [ -L /etc/resolv.conf.otb-saved ]; then
      sudoq mv -f /etc/resolv.conf.otb-saved /etc/resolv.conf 2>/dev/null || true
    fi
  fi
}
trap _box_cleanup EXIT INT TERM
# Pin the otb engine itself to LOADCORES so in-process streaming load never runs on the gateway's
# cores (0-3). Gateways are explicitly pinned to OTB_GW_CORES via docker --cpuset-cpus or taskset.
if [ -n "${LOADCORES:-}" ] && command -v taskset >/dev/null 2>&1; then
  OTB_GW_CORES=$CORES LOADCORES=$LOADCORES \
    taskset -c "$LOADCORES" ./otb run "gateways/$gw" 127.0.0.1:8000 results/snapshots
else
  OTB_GW_CORES=$CORES LOADCORES=$LOADCORES \
    ./otb run "gateways/$gw" 127.0.0.1:8000 results/snapshots
fi
_otb_rc=$?
# Only a clean exit has already removed its containers and restored the resolver. After any other the EXIT
# trap does, once .run-done and the harvest timer below are written.
[ "$_otb_rc" -ne 0 ] || _otb_finished=1
if [ "$_otb_rc" -eq 0 ] && [ "${BENCH_QUALIFY:-1}" = 1 ] && [ -f box-qualify-preflight.json ]; then
  python3 lib/box_qualify_preflight.py stamp \
    --verdict box-qualify-preflight.json \
    --snapshots-dir results/snapshots \
    --gateway "$gw" || _otb_rc=1
fi
echo "$_otb_rc" > .run-done

# A FINISHED BOX MUST NOT BE DESTROYED BY A TIMER SIZED FOR THE WORK.
#
# The boot-time backstop is `shutdown -h +BENCH_MAX_MIN`, sized for the work. That is right for a
# wedged box and wrong for a finished one: a gateway that uses most of its budget crosses the line
# with almost no margin left, and the root volume is
# DeleteOnTermination=true, so when the timer fires AWS deletes the disk carrying results nobody pulled.
#
# That is not hypothetical. On 2026-07-29 four gateways completed full 36-cell runs and sat unharvested
# because the orchestrator process had stopped; they were found by hand. Had they not been, the timer
# would have destroyed all four finished runs.
#
# So the moment the work is done, the deadline stops being about the work and starts being about the
# harvest: cancel the boot timer and re-arm a bounded window. Cost stays capped either way, and a dead
# orchestrator now has a known amount of time to come back (see `run-on-ec2.sh harvest`) instead of
# racing whatever happened to be left of the work budget.
# A new `shutdown -h +N` REPLACES the pending one, so the boot timer is never cancelled first: if the
# re-arm fails, the boot-time backstop is still armed and the box still self-terminates.
if sudoq shutdown -h +__HARVEST_GRACE_MIN__ 2>/dev/null; then
  echo "[box] run finished; results held for __HARVEST_GRACE_MIN__ min for harvest, then self-terminate"
else
  echo "[box] WARNING: could not re-arm the harvest timer; the boot-time backstop (BENCH_MAX_MIN) is still the box's shutdown"
fi
REMOTE
  )"
  # The grace window is substituted here rather than expanded on the box: the run script is a QUOTED
  # heredoc precisely so nothing in it is interpreted locally, which also means it cannot read an
  # orchestrator variable.
  _run_sh="${_run_sh//__HARVEST_GRACE_MIN__/$HARVEST_GRACE_MIN}"
  _run_sh="${_run_sh//__RUN_ID__/$RUN_ID}"
  printf '%s\n' "$_run_sh" | ssh "${SSHOPT[@]}" ubuntu@"$ip" "cat > ~/benchmarking/.run.sh" >>"$glog" 2>&1
  local launch_rc=$?
  local run_failed=0
  local launch_conn_lost=0
  if [ "$launch_rc" -eq 0 ]; then
    # Only the run goes to the background: a backgrounded `cd && ... && run` list is a subshell that keeps this
    # session's output open, so the ssh would last as long as the run and nothing below would watch it.
    ssh "${SSHOPT[@]}" ubuntu@"$ip" "cd ~/benchmarking && rm -f .run-done .run.log && \
      { setsid nohup bash -l .run.sh > .run.log 2>&1 < /dev/null & }" >>"$glog" 2>&1
    launch_rc=$?
  else
    # The launch was never attempted, so nothing can have started: this is a failure outright, whatever
    # the rc. (Its rc=255 used to take the "session broke, the run may have started" deferral below,
    # and the poll then waited out the whole BENCH_MAX_MIN ceiling on an idle, billed box.)
    glog_echo "could not upload the remote run script to the box (ssh rc=$launch_rc) - the run was never launched"
    run_failed=1
  fi
  if [ "$run_failed" -eq 0 ] && [ "$launch_rc" -ne 0 ]; then
    if [ "$launch_rc" -eq 255 ]; then
      # rc=255 IS SSH'S OWN "THE SESSION BROKE", NOT "THE RUN DID NOT START".
      #
      # helicone lost a full 36-cell run to this on 2026-07-31. The launch ssh hung for seventy
      # minutes and then dropped with 255; the box had meanwhile finished every cell and written its
      # snapshot, which the pull below retrieved successfully - and the orchestrator still declared
      # "could not start the remote run" and discarded the gateway, with the contradicting evidence
      # printed four lines later.
      #
      # The launch command backgrounds the work with `setsid nohup`, so the session dropping says
      # nothing about whether the run started. What answers that is EVIDENCE: the .run-done sentinel
      # and a fresh snapshot. So this is recorded and deferred rather than treated as fatal here -
      # if the run truly never started there will be no sentinel and no fresh snapshot, and the
      # existing checks below will fail it on those grounds instead.
      glog_echo "detached otb launch ssh dropped (rc=255) - the session broke, which does not say whether the run started; deferring to the sentinel and the snapshot"
      launch_conn_lost=1
    else
      glog_echo "detached otb launch FAILED (ssh rc=$launch_rc) - could not start the remote run"
      run_failed=1
    fi
  fi

  # ── incremental pull loop: while the remote run is alive (no .run-done sentinel yet) and the box is
  # still reachable, pull any suite whose result has landed but not yet been promoted. A box that dies
  # mid-run (self-terminate, spot reclaim) then still leaves us every suite that had written its JSON.
  # Cap the total wait at the box's own self-terminate ceiling + a margin so a wedged box can never hang
  # the orchestrator forever; the box timer (BENCH_MAX_MIN) is the ultimate cost backstop underneath.
  local sentinel="" reachable=1 waited=0 _wait_from=$SECONDS _limit _held=0
  local max_wait_s=$(( (BENCH_MAX_MIN + 30) * 60 ))
  # The engine already prints "[cell N/M] ingress>egress: verdict" to its own stdout as it works the
  # grid (see run.rs's grid walk); that stream lands in .run.log on the box but, until now, nothing
  # ever read it back here. Without it the fanout log goes silent from "running" to "DONE"/"INCOMPLETE"
  # with no way to tell a box that is 30/36 cells in from one that is wedged. Surface only the latest
  # line, and only when it changes, so a 5s poll doesn't spam a duplicate cell every tick.
  local _last_cell="" _last_progress=0
  # ONE ssh per poll answers all three questions - is the sentinel there, is the run script still
  # alive, what is the latest cell - instead of three sessions every 5 s on the box being measured.
  # A separate liveness probe runs only when that one ssh fails.
  #
  # A RUN THAT DIED WITHOUT A SENTINEL ENDS THE WAIT. The box stays reachable after its run script is
  # gone (syntax error, OOM kill, a run that never started after a 255 launch), so polling only for
  # the sentinel and for ssh reachability waited out the whole BENCH_MAX_MIN ceiling on an idle box.
  # "Not running" must hold on three consecutive polls and the sentinel is re-read once more before it
  # counts, so the instant between the script writing .run-done and exiting cannot be misread.
  # `[.]` keeps pgrep from matching the remote shell whose own command line carries the pattern.
  local _norun=0 _poll _st _ssh_lost=0 _pass
  if [ "$run_failed" -eq 0 ]; then
    while :; do
      _poll="$(ssh "${SSHOPT[@]}" ubuntu@"$ip" 'cd ~/benchmarking 2>/dev/null || { echo NORUN; exit 0; }
        if [ -f .run-done ]; then printf "DONE %s\n" "$(cat .run-done)"
        elif pgrep -f "bash -l [.]run[.]sh" >/dev/null 2>&1; then echo RUNNING
        else echo NORUN; fi
        grep -o "\[cell [0-9]*/[0-9]*\][^\$]*" .run.log 2>/dev/null | tail -1' 2>/dev/null)"
      _st="${_poll%%$'\n'*}"
      if [ -n "$_st" ]; then
        _ssh_lost=0
        # The box answers again, so this job may end it again, unless it has finished (kept below until pulled).
        if [ "$_held" = 1 ] && [ "$_st" != "DONE 0" ]; then _held=0; release_box; trap "$_end_box" RETURN; fi
      fi
      case "$_st" in
        # An EMPTY sentinel is a run that died while writing its own exit code (2026-11-10: bifrost
        # filled the disk mid-cell and left a zero-byte .run-done). It used to match neither arm, so the
        # poll treated a dead run as a live one and waited silently; record it as a failed run instead.
        DONE*) sentinel="${_st#DONE}"; sentinel="${sentinel# }"; [ -n "$sentinel" ] || sentinel="empty (the run died while writing its exit code)"; break ;;
        RUNNING) _norun=0 ;;
        NORUN)
          _norun=$((_norun+1))
          if [ "$_norun" -ge 3 ]; then
            sentinel="$(ssh "${SSHOPT[@]}" ubuntu@"$ip" 'cat ~/benchmarking/.run-done 2>/dev/null' 2>/dev/null)"
            [ -n "$sentinel" ] && break
            glog_echo "the remote run script is not running and wrote no .run-done sentinel (3 polls in a row) - it died or never started; not waiting out the ${max_wait_s}s ceiling"
            break
          fi ;;
        "")
          # The box is gone only when EC2 says so (terminated, spot reclaim). Failing ssh alone is as likely
          # this machine's own uplink, and ending the run on it terminates a healthy box, so keep polling
          # until one of the limits below. _ssh_lost counts the polls in a row that got no answer.
          _ssh_lost=$((_ssh_lost+1))
          if ! box_reachable "$ip"; then
            if box_gone "$iid"; then
              glog_echo "EC2 confirms $iid is gone - ending the wait"; reachable=0
              if [ "$_held" = 1 ]; then _held=0; release_box; trap "$_end_box" RETURN; fi
              break
            fi
            [ "$_ssh_lost" -ne 2 ] || glog_echo "no ssh to the box, but EC2 does not say it is gone - still polling (security group $SG admits only the address this run was started from)"
          fi
          # From here on it may finish unseen, so nothing on this side may end it: not a peer that aborts the
          # field, not a Ctrl-C. Provided that it was seen to end itself.
          if [ "$_ssh_lost" -ge 3 ] && [ "$_self_ends" = 1 ] && [ "$_held" = 0 ]; then
            _held=1; trap - RETURN; keep_box
            glog_echo "$_ssh_lost polls without an answer - $iid is left to its own shutdown timer until it answers again"
          fi ;;
      esac
      # opportunistic incremental pull of any suite not yet captured.
      for suite in $ALL_SUITES; do
        [ "${_pull_state[$suite]}" = ok ] && continue
        pull_suite "$suite" || true
      done
      _pass=$((SECONDS - _wait_from - waited)); waited=$((waited + _pass))
      # No pass takes 15 min unless this machine slept, which is not time without progress.
      [ "$_pass" -le 900 ] || _last_progress=$((_last_progress + _pass))
      local _cell=""
      case "$_poll" in *$'\n'*) _cell="${_poll#*$'\n'}" ;; esac
      if [ -n "$_cell" ] && [ "$_cell" != "$_last_cell" ]; then glog_echo "$_cell"; _last_cell="$_cell"; _last_progress=$waited; fi
      # A RUN THAT STOPS MAKING PROGRESS IS ENDED, not waited out to the box ceiling. No new cell line
      # for BENCH_STALL_MIN means a wedged engine or gateway; the field aborts on it.
      _limit=""
      if [ $(( waited - _last_progress )) -ge $(( BENCH_STALL_MIN * 60 )) ]; then
        _limit="STALLED: no new cell for ${BENCH_STALL_MIN} min (last: ${_last_cell:-none}) - ending this run"
      elif [ "$waited" -ge "$max_wait_s" ]; then
        _limit="incremental pull loop hit max wait (${max_wait_s}s) - giving up on the run"; reachable=0
      fi
      # WITHOUT AN ANSWER A LIMIT SAYS NOTHING ABOUT THE BOX: it may have finished, and is kept if it could be
      # (above). Never on the first unanswered polls: after this machine slept, the clock has jumped and its
      # network is a moment behind.
      if [ -n "$_limit" ] && [ "$_ssh_lost" -gt 0 ]; then
        if [ "$_ssh_lost" -lt 3 ]; then _limit=""; reachable=1
        elif [ "$_held" = 1 ]; then reachable=0; fi
      fi
      if [ -n "$_limit" ]; then glog_echo "$_limit"; break; fi
      sleep 5
    done
  fi
  # FROM HERE UNTIL ITS SNAPSHOT IS ON THIS DISK, NOTHING HERE MAY TERMINATE A FINISHED BOX: not a failing log,
  # disk or ssh, not a peer that aborts the field, not a Ctrl-C.
  if [ "$sentinel" = 0 ] && [ "$_held" = 0 ]; then _held=1; trap - RETURN; keep_box; fi

  # Interpret the run outcome. A present sentinel = run-all.sh finished; its value is the exit code
  # (non-zero = a suite crashed). No sentinel = the box died before finishing.
  if [ "$run_failed" -eq 0 ]; then
    if [ -n "$sentinel" ]; then
      if [ "$sentinel" != 0 ]; then
        glog_echo "run-all.sh finished non-zero (exit=$sentinel) - a suite crashed or exited non-zero; results may be incomplete"
        run_failed=1
      fi
    else
      glog_echo "the run did NOT complete (no .run-done sentinel at ${waited}s; reachable=$reachable) - salvaging what was already pulled"
      run_failed=1
    fi
  fi

  # Pull the remote run log and preflight qualification diagnostic (best-effort) before teardown.
  if [ "$reachable" -eq 1 ]; then
    ssh "${SSHOPT[@]}" ubuntu@"$ip" 'cat ~/benchmarking/.run.log 2>/dev/null' >>"$glog" 2>/dev/null || true
    local _bq_local="$QUALIFY_DIR/box-qualify-$RUN_ID-$gw${cells:+--$(unit_slug "$cells")}.json"
    if scp "${SSHOPT[@]}" ubuntu@"$ip":benchmarking/box-qualify-preflight.json "$_bq_local" >>"$glog" 2>&1; then
      python3 - "$_bq_local" "$region" "$iid" "$gw" "$RUN_ID" <<'PY' 2>/dev/null || true
import json, pathlib, sys
p = pathlib.Path(sys.argv[1])
d = json.loads(p.read_text(encoding='utf-8'))
d.update({'region': sys.argv[2], 'instance_id': sys.argv[3], 'gateway': sys.argv[4], 'run_id': sys.argv[5]})
p.write_text(json.dumps(d, indent=2) + '\n', encoding='utf-8')
PY
      # Beside a per-cell piece only: results/snapshots/ holds nothing but snapshots.
      if [ -n "$cells" ]; then cp -f "$_bq_local" "$snapdir/box-qualify-preflight.json" 2>/dev/null || true; fi
    fi
  fi

  # Pre-benchmark or engine qualification refusal: skip final pulls and return BQ_RC_REPLACE (75)
  # immediately so the RETURN trap tears down the noisy box and the controller retries in another region.
  if [ "$run_failed" -ne 0 ] && [ "$reachable" -eq 1 ] && {
      [ "$sentinel" = "$BQ_RC_REPLACE" ] ||
      ssh "${SSHOPT[@]}" ubuntu@"$ip" 'grep -q "BOX_QUALIFICATION_FAILED:" ~/benchmarking/.run.log' 2>/dev/null
    }; then
    glog_echo "box failed qualification (sentinel=${sentinel:-unknown}); skipping gateway measurement and terminating box"
    return "$BQ_RC_REPLACE"
  fi

  # ── final pull pass: catch any suite written just before completion (and re-attempt any still-missing
  # one while the box may briefly linger). Incremental + final passes together mean a mid-run box death
  # forfeits at most the one in-flight suite, never the six already on disk.
  glog_echo "final pull pass for $gw results"
  local pull_failed=0
  for suite in $ALL_SUITES; do
    if [ "${_pull_state[$suite]}" != ok ] && [ "$reachable" -eq 1 ]; then pull_suite "$suite" || true; fi
    case "${_pull_state[$suite]}" in
      ok)      : ;;
      stale)   glog_echo "GUARD held $suite/$gw.json (incoming was a boot/build failure) - committed data for this suite is STALE"; pull_failed=1 ;;
      *)       glog_echo "PULL FAILED for $suite/$gw.json (rc=${_pull_rc[$suite]}) - fresh result NOT retrieved; committed data for this suite is STALE"; pull_failed=1 ;;
    esac
  done
  # Pull the OOTB config sidecar too (best-effort). A gateway with no gw_config hook writes none - that
  # is "no config", not a pull failure, so it never contributes to pull_failed.
  if [ "$reachable" -eq 1 ]; then pull_config || true; fi
  # Pull the run's snapshot artifact(s) before the teardown trap terminates the box; this is the only
  # chance, since the box and everything on it are gone right after.
  #
  # This is the run's success criterion, not a best-effort extra: pull_snapshots returns 0 only when the
  # box itself held a snapshot, so it answers "did THIS run produce a measurement?" and cannot be
  # satisfied by an artifact that was already here. Its return value must gate `snap_fresh` below, not be
  # discarded, or a box that aborted before measuring anything could still reach the DONE branch and publish.
  #
  # _new_snaps is exactly this run's files: the DONE branch hands them to the history append, the
  # INCOMPLETE branch sets them aside. Anything else on disk is not this run's.
  local snap_fresh=0 _snap_pull_failed=0 _new_snaps="" _sf
  if [ "$reachable" -eq 1 ] && pull_snapshots; then snap_fresh=1; fi
  # The pull settled it: the snapshot is here, or the box answered that it has none. Either way it can go.
  if [ "$_held" = 1 ] && [ "$reachable" -eq 1 ] && [ "$_snap_pull_failed" -eq 0 ]; then
    _held=0; release_box; trap "$_end_box" RETURN
  fi
  if [ "$snap_fresh" -eq 0 ]; then
    # Not "measured nothing": the box may hold a complete snapshot that the transfer could not fetch.
    [ "$_snap_pull_failed" -eq 0 ] || glog_echo "SNAPSHOT PULL FAILED for $gw (rsync errored 4 times) - whatever the box measured was NOT retrieved; this run publishes nothing"
    if [ "$_held" = 1 ]; then
      # A finished box gets a full harvest window from now, if it can be told; else the timer it set when its
      # run ended. One that only stopped answering may still be measuring: its timer is left alone.
      if [ "$sentinel" = 0 ]; then ssh "${SSHOPT[@]}" ubuntu@"$ip" "sudo -n shutdown -h +$HARVEST_GRACE_MIN" >>"$glog" 2>&1 && _self_ends=1; fi
      glog_echo "$_keep_msg"
      [ "$_self_ends" = 1 ] || glog_echo "WARNING: no shutdown timer on $iid could be confirmed - terminate it yourself once it is harvested"
    elif [ "$_snap_pull_failed" -eq 0 ]; then
      if [ "$launch_conn_lost" -eq 1 ]; then
        glog_echo "the launch ssh dropped (rc=255) AND no fresh snapshot arrived - so the run genuinely did not start, rather than the session merely breaking"
      fi
      glog_echo "NO FRESH SNAPSHOT for $gw - this run measured nothing, so it publishes nothing and the board keeps whatever it already had"
    fi
  fi
  # Defense-in-depth post-pull qualification band check (floor -BENCH_QUALIFY_BAND_PCT, ceiling +30%).
  # Preflight already gates before the gateway benchmark; this also catches any post-run anomaly.
  local qualify_rejected=0
  if [ "${BENCH_QUALIFY:-1}" = 1 ] && [ -n "${BENCH_QUALIFY_BAND_PCT:-}" ] && [ -n "${OTB_QUALIFY_BASELINE:-}" ] && [ "$snap_fresh" -eq 1 ]; then
    local _band_files=(); while IFS= read -r _sf; do [ -n "$_sf" ] && _band_files+=("$_sf"); done <<< "$_new_snaps"
    if ! python3 "$HERE/lib/box_band.py" "$BENCH_QUALIFY_BAND_PCT" "${_band_files[@]}" >>"$glog" 2>&1; then
      glog_echo "box outside the qualification band (floor -${BENCH_QUALIFY_BAND_PCT}%, ceiling +30%) - rejecting box"
      run_failed=1
      qualify_rejected=1
    fi
  fi
  if [ -n "${BENCH_CANDIDATE_IMAGE:-}" ] && [ "$reachable" -eq 1 ] && [ -n "$cells" ]; then
    scp "${SSHOPT[@]}" ubuntu@"$ip":benchmarking/candidate-image.json "$snapdir/candidate-image.json" >>"$glog" 2>&1 \
      || { glog_echo "CANDIDATE: could not retrieve the image record - this box job FAILS"; run_failed=1; }
  fi
  # DONE means a CLEAN run that MEASURED something and was fully pulled. Anything less is INCOMPLETE, so
  # the freshness guard's later hard-fail is never a surprise and the gateway can be re-run.
  local publish_failed=0
  if [[ "$pull_failed" -eq 0 && "$run_failed" -eq 0 && "$snap_fresh" -eq 1 ]]; then
    glog_echo "DONE"
    if [ -n "$cells" ]; then
      # A per-cell piece: run-field.py merges and publishes; nothing here may.
      printf '%s' "$_new_snaps" >> "$QUALIFY_DIR/measured-cells-$RUN_ID.txt"
      return 0
    fi
    # Record that at least one gateway measured something this run. The field-wide history + charts
    # publish at the very end reads this: charts.py regenerates from whatever is in results/, so a run
    # where every box died would otherwise rebuild the PREVIOUS run's numbers and push them, which is
    # indistinguishable from a successful run to anyone reading the board.
    echo "$gw" >> "$FRESH_SNAPSHOTS"
    printf '%s' "$_new_snaps" >> "$FRESH_SNAPSHOT_FILES"
    # INCREMENTAL PUBLISH: this box finished cleanly and the promote guard passed for every suite, so
    # commit + push ONLY this gateway's result now (gated on PUBLISH, serialized across boxes). The
    # board fills in gateway-by-gateway; a single-gateway invocation pushes just that one row. The
    # result is safely on disk (operator can push by hand), but a publish failure - a stranded/unpushed
    # commit - MUST be counted in the run's issue tally so the summary never reads
    # "0 issues" while a row is missing from the pushed board.
    #   NB: `publish_gateway | tee` makes `$?` reflect `tee` (always 0), so key on PIPESTATUS[0].
    publish_gateway "$gw" "$_new_snaps" 2>&1 | tee -a "$glog"
    if [[ "${PIPESTATUS[0]}" -ne 0 ]]; then
      publish_failed=1; echo "$gw" >> "$UNPUBLISHED"
      glog_echo "publish reported an issue for $gw (result IS committed/on disk; push may need a manual retry) - counting it as a run issue"
    fi
  else
    glog_echo "INCOMPLETE (the run crashed, measured nothing, or failed to pull; this gateway did NOT refresh - re-run it)"
    # DO NOT LEAVE A DIRTY TRACKED FILE BEHIND. An INCOMPLETE gateway never calls publish_gateway, but
    # pull_suite() may still have `mv -f`'d a fresh results/<suite>/$gw.json over a PREVIOUSLY-COMMITTED
    # tracked file for whichever suites DID succeed before a later suite failed - that file is now
    # modified-but-uncommitted in $HERE and nobody is ever going to commit it this run. Left in place, it
    # sits there until the final publish sweep's `git rebase --autostash` runs, which stashes it, and if
    # anything else (a peer box, another checkout) touched that same path upstream in the meantime,
    # the stash POP conflicts - a rebase that already finished reporting failure, misread by
    # push_with_rebase as "could not start" and retried uselessly since the same conflict recurs every
    # attempt, eventually failing the WHOLE run's push, stranding every OTHER gateway's already-committed
    # result too. Revert it back to its last-committed state (exactly "did not refresh"): this path is
    # this gateway's own, so no peer box ever writes it and no lock is needed, same as pull_suite's own
    # unlocked mv -f above.
    for suite in $ALL_SUITES; do
      if [ "${_pull_state[$suite]:-}" = ok ]; then
        git -C "$HERE" checkout -- "results/$suite/$gw.json" 2>/dev/null || true
      fi
    done
    # AND SET ASIDE THE SNAPSHOT AN INCOMPLETE RUN DID PULL. Left in results/snapshots/, it would be
    # staged by this gateway's next publish (which commits every result_<gw>_*.json on disk) and read
    # by a manual history/append.py - publishing a run this line declares did not refresh. It is kept,
    # not deleted, under the git-ignored results/incomplete/ for inspection.
    if [ -n "$_new_snaps" ]; then
      mkdir -p "$HERE/results/incomplete"
      while IFS= read -r _sf; do
        [ -n "$_sf" ] && [ -e "$_sf" ] || continue
        mv -f "$_sf" "$HERE/results/incomplete/" && glog_echo "set aside $(basename "$_sf") in results/incomplete/ (INCOMPLETE run - not history, not published)"
      done <<< "$_new_snaps"
    fi
  fi
  # Propagate the issue to the caller's `wait "$p" || fail=…` so the summary's issue count is accurate
  # and a run that measured nothing - OR a gateway whose publish never reached the remote - is never
  # reported as "0 issues". A failed publish has its own code: the measurement is safe on disk, so it is
  # counted but is no reason to stop the boxes still measuring. The same goes for a box that was kept.
  if [ "$_held" = 1 ]; then return "$RC_KEPT"; fi
  if [ "$qualify_rejected" -ne 0 ]; then return "$BQ_RC_REPLACE"; fi
  if [[ "$pull_failed" -ne 0 || "$run_failed" -ne 0 || "$snap_fresh" -eq 0 ]]; then return 1; fi
  if [ "$publish_failed" -ne 0 ]; then return "$RC_UNPUBLISHED"; fi
  return 0
}

log "fanning out ${#GATEWAYS[@]} boxes ($([ "$CELL_MODE" = 1 ] && echo "one per cell unit" || echo "one per gateway")): ${GATEWAYS[*]}"
declare -A _unit_of=(); _kept_units=()
for gw in "${GATEWAYS[@]}"; do
  bench_gateway "$gw" &
  pids+=($!); _unit_of[$!]="$gw"
  sleep 3   # stagger the AWS API calls a touch
done
fail=0
qualify_failed=0
_abort_rc=""
# FIRST FAILURE ABORTS THE FIELD. A box job only fails when the RUN failed (no snapshot, crash, stall,
# a box that is gone, refused qualification) - a gateway that fails cells still completes its run. Such a
# failure is usually systemic, and a field is expensive, so the remaining boxes are stopped at once and
# torn down rather than left to rediscover it. BENCH_FIELD_ABORT=0 restores wait-for-all.
# A run that was measured and only failed to PUBLISH, or whose box was KEPT, is counted, never a reason to abort.
# `wait -n -p` names the job that ended, so it can be dropped from the list: waiting on a list that
# still holds a reaped job returns that job again, with status 0, forever.
_live=("${pids[@]}")
while [ "${#_live[@]}" -gt 0 ]; do
  _rc=0; _done=""; wait -n -p _done "${_live[@]}" || _rc=$?
  read_kept   # emptied as the jobs end, so that no job can ever block on a full pipe
  [ -n "$_done" ] || break
  _next=(); for _p in "${_live[@]}"; do [ "$_p" != "$_done" ] && _next+=("$_p"); done; _live=("${_next[@]}")
  _left=${#_live[@]}
  if [ "$_rc" -ne 0 ]; then
    fail=$((fail+1))
    [ "$_rc" -eq "$BQ_RC_REPLACE" ] && qualify_failed=$((qualify_failed+1))
    [ "$_rc" -ne "$RC_KEPT" ] || _kept_units+=("${_unit_of[$_done]}")
    if [ "$_rc" -ne "$RC_UNPUBLISHED" ] && [ "$_rc" -ne "$RC_KEPT" ] && [ "${BENCH_FIELD_ABORT:-1}" = 1 ]; then
      trap '' INT TERM HUP
      log "FIELD ABORT: a box job failed (rc=$_rc) - stopping the remaining $_left box job(s) and tearing down; see results/fanout-*.log"
      _stop_jobs
      _abort_rc=1; [ "$_rc" -eq "$BQ_RC_REPLACE" ] && _abort_rc="$BQ_RC_REPLACE"
      # The boxes go first, because they bill; then the history below still records and pushes the gateways
      # that had already finished and published. That may take minutes, so it can be interrupted again.
      trap - EXIT; teardown; trap - INT TERM HUP
      break
    fi
  fi
done
[ -n "$_abort_rc" ] || log "all boxes done ($fail job(s) reported an issue - check results/fanout-*.log)"
for _u in "${_kept_units[@]}"; do log "NOT PULLED: $_u - its box was left up and may hold the finished result; its KEPT RUNNING line says how to rescue it and until when"; done
if [ "$CELL_MODE" = 1 ]; then
  log "per-cell units: pieces are in $BENCH_CELL_OUT; run-field.py merges them - no history, no publish here"
  publish_lock_release 2>/dev/null || true
  [ -z "$_abort_rc" ] || exit "$_abort_rc"
  if [ "$fail" -gt 0 ] && [ "$qualify_failed" -eq "$fail" ]; then exit "$BQ_RC_REPLACE"; fi
  if [ "$fail" -gt 0 ] && [ "${#_kept_units[@]}" -eq "$fail" ]; then exit "$RC_KEPT"; fi
  # Never the count: 75 or 77 failures would read as one of the two codes above, and 256 as success.
  [ "$fail" -eq 0 ] || exit 1
  exit 0
fi

# ── gateways that never got a sound box ───────────────────────────────────────────────────────────
# Say it LOUDLY and by name. A gateway skipped for box qualification is not a silent gap: its committed
# result is deliberately STALE (untouched, never overwritten by a number measured on bad hardware), and
# whoever reads the board has to know that. Already counted in `fail` via bench_gateway's return.
if [ -s "$QUALIFY_SKIPPED" ]; then
  log "BOX QUALIFICATION: $(wc -l < "$QUALIFY_SKIPPED" | tr -d ' ') gateway(s) were NOT published this run -"
  while IFS= read -r _line; do [ -n "$_line" ] && log "  $_line"; done < "$QUALIFY_SKIPPED"
  log "  (re-run those gateways; their committed results are the PREVIOUS run's, not this one's)"
fi

# ── A RUN THAT MEASURED NOTHING CHANGES NOTHING ───────────────────────────────────────────────────
# Everything below this line (the append-only history, charts.py, and the push) derives from whatever
# happens to be sitting in results/; none of it re-reads the boxes. So if every box failed,
# history/append.py would re-append the old numbers and charts.py would rebuild the previous run's
# charts and push them, making a total failure indistinguishable from a successful run from the
# outside. A failed run must leave the board exactly as it found it, so stop here and leave the working
# tree alone. `fail` is already non-zero from the boxes themselves, so the exit code still reports it.
if [ ! -s "$FRESH_SNAPSHOTS" ]; then
  log "NO GATEWAY MEASURED ANYTHING THIS RUN - not appending history, not regenerating charts, not pushing."
  log "  The board keeps exactly what it had. Re-run the gateways above; their fanout logs say why each failed."
  publish_lock_release
  exit "${_abort_rc:-$fail}"
fi
log "$(wc -l < "$FRESH_SNAPSHOTS" | tr -d ' ') gateway(s) produced a fresh snapshot this run - regenerating and publishing from them"

# ── append this run to the append-only history (results/history/<gw>.jsonl) ─────────────────────
# Do NOT swallow a failure with `|| true`: a malformed result JSON or an unwritable
# results/history/ would otherwise complete the run "successfully" with the append-only history
# silently missing the whole run. Log loudly and count it as a run-level issue instead.
# Only this run's clean snapshots (FRESH_SNAPSHOT_FILES): append.py with no arguments ingests every
# snapshot on disk, which is the manual backfill mode, not what a run may publish as its own history.
_fresh_files=()
while IFS= read -r _f; do [ -n "$_f" ] && _fresh_files+=("$_f"); done < "$FRESH_SNAPSHOT_FILES"
if [ "${#_fresh_files[@]}" -eq 0 ]; then
  log "WARNING no fresh snapshot file was recorded for the gateways that finished - history NOT appended"
  fail=$((fail+1))
elif [ "${BENCH_NO_PUBLISH:-0}" = 1 ]; then
  # Every publish of a gateway stages its whole history file, so a row appended now would go out with the next one.
  log "BENCH_NO_PUBLISH=1 - history NOT appended. Once this run is approved, append it:"
  log "  python3 $(printf '%q ' "$HERE/history/append.py" "${_fresh_files[@]}")"
elif ! python3 "$HERE/history/append.py" "${_fresh_files[@]}"; then
  log "WARNING history/append.py FAILED - the append-only history was NOT updated for this run (investigate results/ JSON validity + results/history writability)"
  fail=$((fail+1))
fi

# ── regenerate charts + reports locally from the collected JSONs ──────────────────────────────────
# NO LOCAL CHART REGEN. The static pipeline (charts.py, 25 PNGs, the report pages) is retired: the
# board draws its charts in the browser from the same bundle the tables read, so there is nothing to
# redraw here and nothing that can ship a run behind the numbers beside it - which is exactly what
# happened on 2026-07-31, when this step silently failed and published one run's images against
# another run's data.

# ── final publish sweep: history + regenerated charts/reports ─────────────────────────────────────
# The per-gateway incremental publishes above push each gateway's result as its box finishes, but the
# APPEND-ONLY HISTORY (history/append.py) and the FIELD-WIDE CHARTS/REPORTS (charts.py) are produced
# HERE, after all boxes are done - so they are not yet committed. Push them now (gated on PUBLISH) so
# the board's charts + reports are fresh too. Uses the same serialized commit/push discipline; by now
# the boxes are joined so there is no contention. A single-gateway invocation still lands here and
# pushes only the artifacts that changed (typically that gateway's history line + the charts it moved).
if [[ "$PUBLISH" == "1" && "${BENCH_NO_PUBLISH:-0}" == "1" ]]; then
  log "BENCH_NO_PUBLISH=1 - not committing or pushing anything: the snapshots are in results/snapshots/, and their history rows are not written yet (see above)"
elif [[ "$PUBLISH" == "1" ]]; then
  # Same serialized commit + fetch/rebase/push discipline as publish_gateway: the boxes are joined by
  # now so there is no box-vs-box contention, but another checkout can still move the remote ref,
  # so a bare push of our local HEAD is rejected non-fast-forward. Hold the same flock and push via
  # push_with_rebase (bounded fetch-rebase-push retry) so history + charts never strand locally.
  (
    # Same PID-owned lock + abort-on-timeout discipline as publish_gateway. Abort rather than pushing
    # unlocked; release only a lock we own.
    trap 'publish_lock_release' EXIT
    publish_lock_acquire "final publish:" log || exit 1
    on_launch_ref "final" log || exit 1
    # Do not swallow a staging failure: a failed add here would push an empty/unchanged HEAD and
    # silently drop the run's history + regenerated charts while reporting success. Build the path list
    # explicitly so an empty png glob (no charts this run, a benign case) is not mistaken for a staging
    # failure; a genuine `git add` error still aborts.
    # ONLY THE HISTORY OF GATEWAYS THAT MEASURED CLEANLY THIS RUN. Staging all of results/history also
    # swept in lines append.py wrote for any other snapshot sitting on disk (a harvested or held-back
    # run) and the harvested *.run.log files, publishing what no per-gateway publish had approved.
    _final_paths=()
    while IFS= read -r _g; do
      [ -n "$_g" ] && [ -e "$HERE/results/history/$_g.jsonl" ] && _final_paths+=("$HERE/results/history/$_g.jsonl")
    done < "$FRESH_SNAPSHOTS"
    [ -d "$HERE/results/reports" ] && _final_paths+=("$HERE/results/reports")
    for _f in "$HERE"/results/*.png; do [ -e "$_f" ] && _final_paths+=("$_f"); done
    if [ "${#_final_paths[@]}" -gt 0 ] && ! git -C "$HERE" add -- "${_final_paths[@]}"; then
      log "WARNING final publish: git add FAILED for history + charts - NOT pushing an empty change"; exit 2
    fi
    if git -C "$HERE" diff --cached --quiet; then
      # An empty staged diff does not mean there is nothing to push: if every per-gateway push failed,
      # each gateway's commit is local-only, and a same-measured_at re-run adds no new history line or
      # changed charts, so the final stage is empty too. Mirror the per-gateway path (which pushes even
      # on an empty staged diff): still call push_with_rebase so any locally-stranded HEAD gets pushed
      # and the board recovers.
      log "final publish: no history/chart changes to stage - checking for locally-stranded commits to push"
      if push_with_rebase "final publish (recover-stranded):" log; then
        log "final publish: pushed (recovered any stranded local commits) to $PUBLISH_REMOTE/$PUBLISH_BRANCH"
      else
        exit 1
      fi
    elif git -C "$HERE" commit -q -m "bench: publish run history

Append-only history lines for the gateways this run measured cleanly, written after all boxes finished."; then
      if push_with_rebase "final publish:" log; then
        log "final publish: pushed history + charts to $PUBLISH_REMOTE/$PUBLISH_BRANCH"
      else
        exit 1
      fi
    else
      log "WARNING final publish: git commit FAILED for history + charts"; exit 2
    fi
    exit 0   # every failure exited above; a last log line that nobody reads is not one
  )
  case $? in
    0) : ;;
    *) fail=$((fail+1)) ;;
  esac
else
  log "PUBLISH=0 - not pushing history/charts (left in the working tree)"
fi
# Clean up the publish lock artifacts this run created.
publish_lock_release
while IFS= read -r _g; do
  log "NOT PUBLISHED by its own publish step: $_g - measured and on disk; check that its commit reached $PUBLISH_REMOTE/$PUBLISH_BRANCH (the final push above carries it only if it was committed)"
done < "$UNPUBLISHED"

exit "${_abort_rc:-$fail}"
