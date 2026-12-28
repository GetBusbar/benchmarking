#!/usr/bin/env bash
# Wait for the NEXT measured cell(s) on a running field box, emit their verdict lines, then exit.
#
# Blocks (polling the box's partial snapshot over ssh) until at least one new cell has a headline
# frontier RPS, or the run finishes, or a STOP file appears - then prints and returns. Designed to be
# relaunched in a loop by an operator/agent: each return delivers the newly-completed cells so they
# can be relayed one at a time, until RUN-DONE.
#
#   IP=1.2.3.4 KEY=~/.cache/gateway-bench/gateway-bench-key.pem GW=busbar \
#   BASELINE=results/snapshots/result_busbar-151_....json \
#   STATE=/tmp/busbar.state.json WORK=/tmp/busbarwatch  ./watch-cells.sh
#
# BASELINE is absolute, or relative to this repo.
#
# Exit: 0 new cells emitted (RELAY: lines) | 1 bad input, unauthenticated box or failed cell-verdict.py
#       (what it did relay, and RUN-DONE, are still printed) | 2 run finished (RUN-DONE) | 3 STOP file
#       | 4 unreachable-too-long
set -uo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
export PATH="$HERE/lib:$PATH"   # bench-aws: the same account and region selection as run-on-ec2.sh
: "${IP:?need IP}"; : "${KEY:?need KEY}"; : "${GW:?need GW}"; : "${BASELINE:?need BASELINE}"
: "${STATE:?need STATE}"; : "${WORK:?need WORK}"
POLL="${POLL:-45}"; MAXUNREACH="${MAXUNREACH:-40}"
case "$BASELINE" in /*) ;; *) BASELINE="$HERE/$BASELINE" ;; esac
[[ -s "$BASELINE" ]] || { echo "no baseline snapshot at $BASELINE" >&2; exit 1; }
mkdir -p "$WORK" || exit 1
NEW="$WORK/${GW}.partial.json"
# An IP is not an identity: resolve the exact running gateway, then authenticate its host key.
rows="$(bench-aws ec2 describe-instances --filters "Name=ip-address,Values=$IP" \
    "Name=tag:Name,Values=gateway-bench-$GW" "Name=instance-state-name,Values=running" \
    --query 'Reservations[].Instances[].[InstanceId,PublicIpAddress]' --output text)" \
  || { echo "cannot resolve the gateway instance at $IP - refusing connection" >&2; exit 1; }
read -r IID resolved_ip extra <<<"$rows"
if [[ ! "$IID" =~ ^i-[0-9a-f]+$ || "$resolved_ip" != "$IP" || -n "$extra" || "$rows" == *$'\n'* ]]; then
  echo "gateway instance identity at $IP is missing or ambiguous - refusing connection" >&2; exit 1
fi
KNOWN_HOSTS="$WORK/$IID.known_hosts"
python3 "$HERE/lib/ssh_trust.py" "$IID" "$IP" "$KNOWN_HOSTS" >&2 || exit 1
SSH=(ssh -o BatchMode=yes -o StrictHostKeyChecking=yes -o "UserKnownHostsFile=$KNOWN_HOSTS" -o ConnectTimeout=12 -o ServerAliveInterval=15 -o ServerAliveCountMax=8 -i "$KEY")
printf -v RSYNC_SSH '%q ' "${SSH[@]}"
unreach=0
while :; do
  [ -f "$WORK/STOP" ] && { echo "STOP file present"; exit 3; }
  # newest partial snapshot path on the box (engine writes/updates it as cells land)
  remote="$("${SSH[@]}" ubuntu@"$IP" "ls -t ~/benchmarking/results/snapshots/result_${GW}_*.json 2>/dev/null | head -1" 2>/dev/null)"; listed=$?
  done_rc="$("${SSH[@]}" ubuntu@"$IP" 'cat ~/benchmarking/.run-done 2>/dev/null' 2>/dev/null)"
  if [ -z "$remote" ] && [ -z "$done_rc" ]; then
    # box up but nothing written yet, or a transient ssh miss
    if ! "${SSH[@]}" ubuntu@"$IP" true 2>/dev/null; then
      unreach=$((unreach+1)); [ "$unreach" -ge "$MAXUNREACH" ] && { echo "UNREACHABLE for $unreach polls"; exit 4; }
    else
      unreach=0
    fi
    sleep "$POLL"; continue
  fi
  # Without this poll's snapshot there is nothing to judge, and a finished run would be reported from an older one.
  if [ "$listed" -ne 0 ] || { [ -n "$remote" ] && ! rsync -az --timeout=60 -e "$RSYNC_SSH" "ubuntu@$IP:$remote" "$NEW"; }; then
    unreach=$((unreach+1))
    echo "the snapshot on $IP could not be read ($unreach/$MAXUNREACH)" >&2
    if [ "$unreach" -ge "$MAXUNREACH" ]; then
      [ -z "$done_rc" ] || echo "RUN-DONE=$done_rc"
      echo "UNREACHABLE for $unreach polls: its newest cells were not read"; exit 4
    fi
    sleep "$POLL"; continue
  fi
  unreach=0
  # Its stderr stays visible: a crash must not look like "no new cells".
  out="$(python3 "$HERE/cell-verdict.py" --baseline "$BASELINE" --new "$NEW" --state "$STATE")"; verdict_rc=$?
  relay="$(printf '%s\n' "$out" | grep '^RELAY:' || true)"
  if [ "$verdict_rc" -ne 0 ]; then
    echo "cell-verdict.py failed (exit $verdict_rc, see above) - the verdicts are incomplete" >&2
    [ -z "$relay" ] || printf '%s\n' "$relay"
    [ -z "$done_rc" ] || echo "RUN-DONE=$done_rc"
    exit 1
  fi
  if [ -n "$relay" ]; then
    printf '%s\n' "$out"
    exit 0
  fi
  if [ -n "$done_rc" ]; then
    echo "RUN-DONE=$done_rc"
    printf '%s\n' "$out"    # COUNT: line for final tally
    exit 2
  fi
  sleep "$POLL"
done
