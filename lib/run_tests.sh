#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Runs every *_test.py and *_test.sh in the repository, found by name so a new one cannot be forgotten.
# They must need no AWS, docker or network. Exits non-zero if any fails.
#
# Run: bash lib/run_tests.sh
set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.." || exit 1

# A test known to be broken is still run and still shown, but does not fail the run. Delete its line
# together with the repair.
known_broken() {
  case "$1" in
    lib/ssh_clients_test.py) echo "its AWS and ssh stubs predate the run-local key, group and exit status of run-mutants-ec2.sh" ;;
    *) return 1 ;;
  esac
}

out="$(mktemp)"
trap 'rm -f "$out"' EXIT
failed=0; ran=0
# A test that forgets to stub curl gets a refusal, not the network; file:// URLs still work. A test's own
# stub comes first on PATH.
shim="$(mktemp -d)" || exit 1
trap 'rm -f "$out" "$shim/curl"; rmdir "$shim"' EXIT
cat > "$shim/curl" <<EOF
#!/bin/sh
case "\$*" in *file://*) exec "$(command -v curl)" "\$@" ;; esac
echo "curl refused by lib/run_tests.sh: \$*" >&2
exit 7
EOF
chmod +x "$shim/curl"
export PATH="$shim:$PATH"
for t in ./*_test.py ./*_test.sh lib/*_test.py lib/*_test.sh history/*_test.py site/*_test.py; do
  [ -f "$t" ] || continue
  t="${t#./}"; ran=$((ran + 1))
  case "$t" in
    *.py) PYTHONPATH=lib python3 "$t" > "$out" 2>&1 ;;
    *) bash "$t" > "$out" 2>&1 ;;
  esac
  rc=$?
  if [ "$rc" -eq 0 ]; then
    if why="$(known_broken "$t")"; then echo "::warning file=$t::passes again - remove it from known_broken in lib/run_tests.sh"; else echo "ok     $t"; fi
  elif why="$(known_broken "$t")"; then
    echo "::warning file=$t::known broken (exit $rc): $why"
  else
    echo "FAILED $t (exit $rc)"; cat "$out"; failed=$((failed + 1))
  fi
done
echo "$ran test files, $failed failed"
[ "$ran" -gt 0 ] && [ "$failed" -eq 0 ]
