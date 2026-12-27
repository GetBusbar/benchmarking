#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# results/history/<gw>.jsonl is append-only, and run-on-ec2.sh publishes by rebasing with `-X theirs`, which
# resolves an overlap to the local lines alone. .gitattributes must override that for history files, or a
# line another checkout pushed during a long run is dropped and the loss is pushed.
#
# Drives the shipped push_with_rebase against two clones of a local bare repository. No network.
#
# Run: bash lib/history_merge_test.sh
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
fail=0
check(){ if [ "$2" = "$3" ]; then echo "ok   - $1"; else echo "FAIL - $1: got [$2] want [$3]"; fail=1; fi; }

work="$(mktemp -d)"; trap 'rm -rf "$work"' EXIT
awk '/^push_with_rebase\(\) \{/{p=1} p{print} p&&/^\}/{exit}' "$ROOT/run-on-ec2.sh" > "$work/push.sh"
grep -q 'rebase -X theirs' "$work/push.sh" || { echo "FAIL - could not extract push_with_rebase from run-on-ec2.sh"; exit 1; }
# shellcheck source=/dev/null
source "$work/push.sh"
sleep(){ :; }
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null \
  GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t

git init -q --bare -b main "$work/remote.git"
git clone -q "$work/remote.git" "$work/run" 2>/dev/null
mkdir -p "$work/run/results/history" "$work/run/results/matrix"
[ -e "$ROOT/.gitattributes" ] && cp "$ROOT/.gitattributes" "$work/run/"
echo '{"measured_at":"2026-11-01"}' > "$work/run/results/history/gw.jsonl"
echo '{"from":"base"}' > "$work/run/results/matrix/gw.json"
commit(){ git -C "$1" add -A && git -C "$1" commit -qm "$2"; }
commit "$work/run" base; git -C "$work/run" push -q origin HEAD:main
git clone -q "$work/remote.git" "$work/other"

# Another checkout pushes its line while this run is still measuring; then this run publishes its own.
echo '{"measured_at":"2026-12-01"}' >> "$work/other/results/history/gw.jsonl"
echo '{"from":"other"}' > "$work/other/results/matrix/gw.json"
commit "$work/other" other; git -C "$work/other" push -q origin HEAD:main
echo '{"measured_at":"2026-12-27"}' >> "$work/run/results/history/gw.jsonl"
echo '{"from":"run"}' > "$work/run/results/matrix/gw.json"
commit "$work/run" run

HERE="$work/run" PUBLISH_REMOTE=origin PUBLISH_BRANCH=main push_with_rebase "[gw]" echo; rc=$?
check "the publish succeeds" "$rc" 0
check "the pushed history holds every line both sides appended, once" \
  "$(git -C "$work/remote.git" show main:results/history/gw.jsonl | sort | tr -d '\n')" \
  '{"measured_at":"2026-11-01"}{"measured_at":"2026-12-01"}{"measured_at":"2026-12-27"}'
check "a result file still resolves to this run's" "$(git -C "$work/remote.git" show main:results/matrix/gw.json)" '{"from":"run"}'

if [ "$fail" -eq 0 ]; then echo "history_merge_test.sh: PASS"; else echo "history_merge_test.sh: FAIL"; fi
exit "$fail"
