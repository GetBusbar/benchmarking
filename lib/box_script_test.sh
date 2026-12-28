#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# The parts of run-on-ec2.sh that run ON a bench box, extracted from the shipped script and run in a temp
# directory with curl, docker, otb, ssh and scp stubbed: the toolchain install, the rig under whatever name
# its bundle uses, the order of candidate image and prefetch, how the run is started and detached, the
# loopback NOTRACK rules, and what happens when otb ends.
#
# Run: bash lib/box_script_test.sh
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SRC="$ROOT/run-on-ec2.sh"
fail=0
check(){ if [ "$2" = "$3" ]; then echo "ok   - $1"; else echo "FAIL - $1: got [$2] want [$3]"; fail=1; fi; }

work="$(mktemp -d)"; trap 'rm -rf "$work"' EXIT
bin="$work/bin"; mkdir -p "$bin"
stub(){ { echo '#!/bin/bash'; cat; } > "$bin/$1"; chmod +x "$bin/$1"; }
command -v sha256sum >/dev/null || stub sha256sum <<<'exec shasum -a 256 "$@"'
stub sleep <<<'exit 0'
# between <first-line-pattern> <line-after-the-last-pattern>
between(){ awk -v a="$1" -v b="$2" '!p&&index($0,a){p=1} p&&index($0,b){exit} p' "$SRC"; }
extract(){ between "$2" "$3" > "$work/$1.sh"; [ -s "$work/$1.sh" ] || { echo "FAIL - could not extract the $1 code from run-on-ec2.sh"; exit 1; }; }

# ── the Rust toolchain ────────────────────────────────────────────────────────────────────────────
extract rustup '# Installed at provision time so no toolchain work' '# PASSWORDLESS SUDO CAN LAPSE'
rustup(){ # what each curl call does, in order (the last one repeats); $needs: does this gateway build with cargo
  rm -rf "$work/home"; mkdir -p "$work/home"; printf '%s\n' "$@" > "$work/curl.plan"; : > "$work/curl.n"
  HOME="$work/home" PLAN="$work/curl" NEEDS_CARGO="${needs:-1}" PATH="$bin:/usr/bin:/bin" bash -c "set -e
$(cat "$work/rustup.sh")
echo provisioned" > "$work/out" 2>&1; rc=$?
}
stub curl <<'E'
echo x >> "$PLAN.n"; n=$(grep -c x "$PLAN.n"); s="$(sed -n "${n}p" "$PLAN.plan")"; [ -n "$s" ] || s="$(tail -1 "$PLAN.plan")"
case "$s" in
  down) exit 22 ;;
  installs) echo 'mkdir -p "$HOME/.cargo/bin"; printf "#!/bin/sh\n" > "$HOME/.cargo/bin/cargo"; chmod +x "$HOME/.cargo/bin/cargo"' ;;
  breaks) echo 'exit 1' ;;
esac
E
if PATH="$bin:/usr/bin:/bin" command -v cargo >/dev/null; then echo "skip - this machine has a system cargo, so the install step never runs"; else
  rustup installs
  check "a working rustup provisions the box" "$rc|$(tail -1 "$work/out")" "0|provisioned"
  rustup down installs
  check "one failed download is retried until cargo is there" "$rc|$([ -x "$work/home/.cargo/bin/cargo" ] && echo cargo)" "0|cargo"
  for how in down breaks; do
    rustup "$how"
    check "a toolchain that never installs ($how) fails the provision as itself" "$rc|$(grep -c '^PROVISION FAILED: the Rust toolchain' "$work/out")" "1|1"
    needs=0 rustup "$how"
    check "a gateway that builds nothing with cargo skips rustup completely ($how)" "$rc|$(wc -l < "$work/curl.n" | tr -d ' ')|$(tail -1 "$work/out")" "0|0|provisioned"
  done
fi
rm "$bin/curl"
needs_cargo(){ # gw commit
  ( HERE="$ROOT" BENCH_COMMIT="$2" gw="$1"; eval "$(grep '_needs_cargo=' "$SRC" | sed 's/^ *local //')" 2>/dev/null; echo "${_needs_cargo:-}" )
}
needs_build(){ # gw commit
  ( HERE="$ROOT" BENCH_COMMIT="$2" gw="$1"; eval "$(grep '_needs_build=' "$SRC" | sed 's/^ *local //')" 2>/dev/null; echo "${_needs_build:-}" )
}
needing="$(for g in "$ROOT"/gateways/*/; do g="$(basename "$g")"; [ "$(needs_cargo "$g" HEAD)" != 1 ] || echo "$g"; done | tr '\n' ' ')"
at_head(){ git -C "$ROOT" show "HEAD:gateways/$1" 2>/dev/null; }
builds="$(for g in "$ROOT"/gateways/*/; do g="$(basename "$g")"
  at_head "$g/definition.json" | python3 -c 'import json, sys; sys.exit(not json.load(sys.stdin)["launch"].get("build"))' 2>/dev/null \
    && at_head "$g/build.sh" | grep -q 'cargo build' && echo "$g"; done | tr '\n' ' ')"
check "the gateways that need cargo are the ones whose manifest declares a build that runs it" "$needing" "$builds"
check "there is at least one" "$([ -n "$builds" ] && echo yes)" yes
check "a commit git cannot read counts as needing it" "$(needs_cargo kong nosuchcommit)" 1
needing_build="$(for g in "$ROOT"/gateways/*/; do g="$(basename "$g")"; [ "$(needs_build "$g" HEAD)" != 1 ] || echo "$g"; done | tr '\n' ' ')"
declared_build="$(for g in "$ROOT"/gateways/*/; do g="$(basename "$g")"
  at_head "$g/definition.json" | python3 -c 'import json, sys; sys.exit(not json.load(sys.stdin)["launch"].get("build"))' 2>/dev/null && echo "$g"; done | tr '\n' ' ')"
check "the gateways that need build-essential are exactly the ones whose manifest declares a build" "$needing_build" "$declared_build"
check "a commit git cannot read counts as needing build tools" "$(needs_build kong nosuchcommit)" 1

# ── the rig, under every name lib/verify_rig.py accepts ───────────────────────────────────────────
awk '/^  local _rig_arch=/{p=1} /# A candidate built locally/{exit} p' "$SRC" > "$work/rig.sh"
grep -q 'sha256sum -c -' "$work/rig.sh" || { echo "FAIL - could not extract the rig upload from run-on-ec2.sh"; exit 1; }
rig(){ # arch bundle-suffix [tamper]
  local ARCH="$1" sfx="$2" b; BENCH_RIG_DIR="$work/bundle"; box="$work/box"; rm -rf "$BENCH_RIG_DIR" "$box"; mkdir -p "$BENCH_RIG_DIR" "$box/benchmarking"
  for b in otb mock; do printf '#!/bin/sh\necho c0ffee # %s\n' "$b" > "$BENCH_RIG_DIR/$b-$sfx"; done
  (cd "$BENCH_RIG_DIR" && PATH="$bin:$PATH" sha256sum "otb-$sfx" "mock-$sfx" | sed 's|  |  rig/|') > "$BENCH_RIG_DIR/SHA256SUMS"
  [ -z "${3:-}" ] || echo tampered >> "$BENCH_RIG_DIR/mock-$sfx"
  ssh(){ shift; HOME="$box" PATH="$bin:$PATH" bash -c "$*"; }
  scp(){ local dst="${*: -1}"; cp "${@:1:$#-1}" "$box/${dst#*:}"; }
  glog_echo(){ echo "$*" >> "$work/glog"; }; : > "$work/glog"
  upload(){ local SSHOPT=() ip=box glog="$work/glog"; eval "$(cat "$work/rig.sh")"; }
  upload; rc=$?; unset -f ssh scp
  [ "$rc" -eq 0 ] || return
  # What the box script then does with it.
  ( cd "$box/benchmarking" && export BENCH_ARCH="$ARCH" BENCH_ENGINE_COMMIT=c0ffee RIG_URL="file://$PWD/rig" RIG_API="file://$PWD/rig/release.json" \
      && source "$ROOT/lib/rig.sh" && fetch_rig "$PWD" && eval "$(grep '^curl -fsSL -o ./otb ' "$SRC")" && ./otb engine-commit ) > "$work/out" 2>&1; rc=$?
}
for pair in "arm64 arm64" "x86 x86" "x86 amd64" "x86 x86_64"; do
  rig $pair
  check "ARCH=${pair% *} with a rig named *-${pair#* }: the box finds both binaries" "$rc|$(tail -1 "$work/out")" "0|c0ffee"
done
rig x86 amd64 tamper
check "a tampered binary under the other name still fails its checksum" "$([ "$rc" -ne 0 ] && echo refused)" refused
check "and the fanout log says why the box job ended" "$(grep -c '^RIG COPY FAILED.*checksum' "$work/glog")" 1

# ── candidate image, then prefetch ────────────────────────────────────────────────────────────────
extract candidate 'if [ "${BENCH_QUALIFY:-1}" = 1 ]; then' './otb validate "gateways/$gw"'
stub docker <<<'echo "{}"'
d="$work/cand"; mkdir -p "$d/gateways/gw"
echo '{"launch": {"kind": "docker", "image": "published:1"}}' > "$d/gateways/gw/definition.json"
echo 'grep -o "[a-z]*:[0-9]" "$(dirname "$0")/definition.json" > prefetched-from' > "$d/gateways/gw/prefetch.sh"
candidate(){ ( cd "$d" && gw=gw BENCH_QUALIFY=0 BENCH_CANDIDATE_IMAGE="$1" PATH="$bin:$PATH" bash "$work/candidate.sh" >/dev/null 2>&1 ); }
candidate ""
check "without a candidate, prefetch reads the published image" "$(cat "$d/prefetched-from")" published:1
candidate next:2
check "a candidate check prefetches from the CANDIDATE image" "$(cat "$d/prefetched-from")" next:2

# ── the run is started and detached ───────────────────────────────────────────────────────────────
extract launch 'ssh "${SSHOPT[@]}" ubuntu@"$ip" "cd ~/benchmarking && rm -f .run-done' 'launch_rc=$?'
stub setsid <<<'exec "$@"'
launch(){ # like sshd without a terminal: the session lasts until everything holding its output has closed it
  ssh(){ local out st; shift; out="$(HOME="$box" PATH="$bin:$PATH" bash -c "$*" 2>&1)"; st=$?; echo "$out"; return "$st"; }
  local SSHOPT=() ip=box glog="$work/glog"; eval "$(cat "$work/launch.sh")"; rc=$?; unset -f ssh
}
box="$work/launched"; mkdir -p "$box/benchmarking"
echo '/bin/sleep 4; echo 0 > .run-done' > "$box/benchmarking/.run.sh"
launch
check "the launch returns while the run is still going" "$rc|$([ -e "$box/benchmarking/.run-done" ] && echo over || echo going)" "0|going"
for _ in $(seq 1 200); do [ -s "$box/benchmarking/.run-done" ] && break; /bin/sleep 0.05; done
check "and the run finishes without it" "$(cat "$box/benchmarking/.run-done" 2>/dev/null)" 0
box="$work/nowhere"; mkdir -p "$box"
launch
check "a launch that found no checkout on the box is a failure" "$([ "$rc" -ne 0 ] && echo failed)" failed

# ── loopback NOTRACK ──────────────────────────────────────────────────────────────────────────────
extract notrack 'if command -v iptables >/dev/null 2>&1; then' '_somaxconn='
awk '/^sudoq\(\) \{/{p=1} p{print} p&&/^\}/{exit}' "$SRC" > "$work/sudoq.sh"
stub sudo <<<'shift; exec "$@"'
stub sleep <<<'echo "$1" >> "$RULES.slept"'
stub iptables <<'E'
shift 2; op="$1"; shift
case "$op" in
  -C) grep -qxF -- "$*" "$RULES" ;;
  -A) [ ! -e "$RULES.none" ] && echo "$*" >> "$RULES" ;;
  -S) sed 's/^/-A /' "$RULES" ;;
esac
E
notrack(){ RULES="$work/rules" PATH="$bin:$PATH" bash -c "set -uo pipefail; source '$work/sudoq.sh'; source '$work/notrack.sh'" > "$work/out" 2>/dev/null; }
: > "$work/rules"
notrack
check "a fresh box gets both rules without waiting" "$(cat "$work/out")|$(grep -c . "$work/rules")|$(cat "$work/rules.slept" 2>/dev/null)" "[rig] loopback NOTRACK: 2 rules|2|"
notrack
check "a second run adds none" "$(grep -c . "$work/rules")" 2
: > "$work/rules"; touch "$work/rules.none"
notrack
check "no rule at all is reported as one 0" "$(cat "$work/out")" "[rig] loopback NOTRACK: 0 rules"
stub sleep <<<'exit 0'; rm "$bin/sudo" "$bin/iptables"

# ── otb ends ──────────────────────────────────────────────────────────────────────────────────────
extract finish 'export OTB_RUN_ID=' '__REMOTE_END__'
awk '/^REMOTE$/{exit} {print}' "$work/finish.sh" | sed "s|/etc/resolv|$work/etc/resolv|g" > "$work/finish.body"
finish(){ # otb-run-exit-status
  rm -rf "$work/end" "$work/etc"; mkdir -p "$work/end/results/snapshots" "$work/etc"
  echo mock > "$work/etc/resolv.conf"; [ "$1" = 0 ] && echo real > "$work/etc/resolv.conf" || echo real > "$work/etc/resolv.conf.otb-saved"
  cat > "$work/end/otb" <<E
#!/bin/bash
case "\$1" in run) exit $1 ;; cleanup) echo "cleanup after run-done=\$(cat .run-done 2>/dev/null)" >> calls; exit 1 ;; esac
E
  chmod +x "$work/end/otb"
  ( cd "$work/end" && bash -c 'sudoq(){ case "$1" in shutdown) echo "armed" >> calls ;; *) "$@" ;; esac; }; taskset(){ shift 2; "$@"; }; gw=gw BENCH_QUALIFY=0 CORES=0-3 LOADCORES=4-9
    source "$1"' _ "$work/finish.body" ) > "$work/out" 2>&1
}
for st in 1 137; do
  finish "$st"
  check "otb exits $st: its own status is what .run-done says" "$(cat "$work/end/.run-done")" "$st"
  check "otb exits $st: containers are cleaned up, after .run-done and the harvest timer" "$(tr '\n' ' ' < "$work/end/calls")" "armed cleanup after run-done=$st "
  check "otb exits $st: the box's resolver is restored" "$(cat "$work/etc/resolv.conf")" real
done
finish 0
check "otb exits 0: it cleaned up itself, nothing is run again" "$(cat "$work/end/.run-done")|$(tr '\n' ' ' < "$work/end/calls")" "0|armed "

if [ "$fail" -eq 0 ]; then echo "box_script_test.sh: PASS"; else echo "box_script_test.sh: FAIL"; fi
exit "$fail"
