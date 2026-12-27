#!/usr/bin/env bash
# Watch the already-running mutants box, pull its report, and TERMINATE it.
#
# Separate from run-mutants-ec2.sh because a box whose orchestrator was killed with SIGKILL survives
# (SIGKILL skips the EXIT trap that would otherwise terminate it), and so does one the runner could no
# longer reach - this reattaches to that live box and, once ssh to it has worked, terminates it on every
# exit path, with the key pair and security group its runner made for it. A box that stops answering ssh
# is left running: nothing says its run is over.
set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
export PATH="$HERE/lib:$PATH"   # bench-aws: the same account and region selection as run-on-ec2.sh
IID="${1:?usage: watch-mutants.sh <instance-id> <ip>}"
IP="${2:?usage: watch-mutants.sh <instance-id> <ip>}"
STATE="${BENCH_STATE_DIR:-$HOME/.cache/gateway-bench}"
KEYFILE="$STATE/$IID.pem"   # run-mutants-ec2.sh leaves its key under the instance id
[[ -s "$KEYFILE" ]] || KEYFILE="$STATE/${BENCH_KEY_NAME:-gateway-bench-key}.pem"
KNOWN_HOSTS="$STATE/$IID.known_hosts"
SSHOPT=(-o BatchMode=yes -o StrictHostKeyChecking=yes -o "UserKnownHostsFile=$KNOWN_HOSTS" -o ConnectTimeout=15 -o ServerAliveInterval=15 -o ServerAliveCountMax=8 -i "$KEYFILE")
printf -v RSYNC_SSH '%q ' ssh "${SSHOPT[@]}"
OUT="$HERE/results/mutants/$IID"

log() { printf '[%s] %s\n' "$(date -u +%H:%M:%S)" "$*" || true; }
row="$(bench-aws ec2 describe-instances --instance-ids "$IID" \
    --query 'Reservations[].Instances[].[Tags[?Key==`Name`]|[0].Value,KeyName,SecurityGroups[0].GroupName,SecurityGroups[0].GroupId,LaunchTime]' \
    --output text)" || { log "cannot look up $IID - nothing connected to or terminated"; exit 1; }
IFS=$'\t' read -r name key_name group_name group_id launched <<<"$row"
[[ "$name" == engine-mutants ]] \
  || { log "$IID is not a mutants box (Name=${name:-none}) - nothing connected to or terminated"; exit 1; }

REACHED=0   # set once ssh has worked; until then, and after the box is lost, nothing is terminated
# box_gone: 0 only when EC2 says $IID is ending or over, by its own shutdown timer or by hand.
box_gone() {
  local out
  if ! out="$(bench-aws ec2 describe-instances --instance-ids "$IID" \
      --query 'Reservations[0].Instances[0].State.Name' --output text 2>&1)"; then
    [[ "$out" == *InvalidInstanceID.NotFound* ]]; return
  fi
  case "${out##*$'\n'}" in shutting-down|terminated) return 0 ;; esac
  return 1
}
finish() {
  trap '' INT TERM HUP PIPE   # a second signal, or a line nobody reads, must not cut the terminate short
  if [[ $REACHED == 0 ]]; then log "NOT terminating $IID"; return; fi
  log "terminating $IID"
  if ! bench-aws ec2 terminate-instances --instance-ids "$IID" >/dev/null && ! box_gone; then
    log "TERMINATE FAILED for $IID - it is still billing; terminate it by hand"
    return
  fi
  # Only what run-mutants-ec2.sh made for this one box: its key pair, and the group of the same name.
  [[ "$key_name" =~ ^engine-mutants-[0-9]+-[0-9]+-[0-9]+$ ]] || return
  # The group cannot be deleted while the box's network interface is still attached.
  bench-aws ec2 wait instance-terminated --instance-ids "$IID" >/dev/null 2>&1
  if [[ "$group_name" == "$key_name" ]]; then
    bench-aws ec2 delete-security-group --group-id "$group_id" >/dev/null || log "could not delete security group $group_id ($group_name)"
  elif [[ "$group_name" == None ]]; then   # what EC2 lists for a box that has ended
    log "security group $key_name may still exist - delete it by that name"
  fi
  bench-aws ec2 delete-key-pair --key-name "$key_name" >/dev/null || log "could not delete key pair $key_name"
  rm -f "$STATE/$IID.pem" || log "could not delete $STATE/$IID.pem"
}
# No ssh does not mean no run: this machine may have changed network. Hours of results are on that box.
leave_box() { # leave_box <why>
  if box_gone; then REACHED=1; log "$1 - $IID is already gone, deleting its key and security group"; return; fi
  REACHED=0
  log "$1 - its run may be healthy"
  log "$IID shuts itself down MUTANT_MAX_MIN minutes (720 unless the runner was given another) after its launch at $launched. To reattach before that:"
  log "  ${BENCH_STATE_DIR:+BENCH_STATE_DIR=$(printf '%q' "$BENCH_STATE_DIR") }$(printf '%q' "$HERE/watch-mutants.sh") $IID $IP"
  log "It admits ssh only from the address its runner had. If this machine's public address is another, allow it first:"
  log "  $(printf '%q' "$HERE/lib/bench-aws") ec2 authorize-security-group-ingress --group-id $group_id --protocol tcp --port 22 --cidr NEW_ADDRESS/32"
}
# EXIT does the terminate; a signal only has to exit. A handler that terminated and returned would
# drop straight back into the poll loop against a dead box, and the script could never be stopped.
trap finish EXIT
trap '' PIPE   # whoever reads this output may go away; the watch goes on
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

mkdir -p "$OUT"
mkdir -p "$STATE" || exit 1
python3 "$HERE/lib/ssh_trust.py" "$IID" "$IP" "$KNOWN_HOSTS" || { leave_box "could not authenticate $IID"; exit 1; }

# `pgrep -c` prints 0 AND exits 1 on no match, so `|| echo 0` made "0\n0" and a finished run was polled
# forever. `|| true` keeps pgrep's own answer. ssh failure reads as "?"; 6 in a row (30 min) ends the watch.
unreachable=0
while :; do
  sleep 300
  st="$(ssh "${SSHOPT[@]}" "ubuntu@$IP" 'n=$(pgrep -c cargo-mutants || true); echo "$n"; [ "$n" != 0 ] || sleep 2; printf "rc=%s\n" "$(cat ~/.mutants-rc 2>/dev/null)"' 2>/dev/null)"
  alive="$(printf '%s\n' "$st" | head -1 | tr -d '\r\n ')"
  mutants_rc="$(printf '%s\n' "$st" | sed -n 's/^rc=//p' | tr -d '\r\n ')"
  if [[ -n "$alive" ]]; then REACHED=1; else alive="?"; fi
  line="$(ssh "${SSHOPT[@]}" "ubuntu@$IP" 'tail -1 ~/mutants.log 2>/dev/null' 2>/dev/null || true)"
  log "running=$alive | $line"
  # Pull the partial report as we go, so a box that dies late still leaves evidence behind.
  rsync -az -e "$RSYNC_SSH" "ubuntu@$IP:bench/engine/mutants.out/" "$OUT/" 2>/dev/null || true
  [[ "$alive" == "0" ]] && break
  if [[ "$alive" == "?" ]]; then
    unreachable=$((unreachable + 1))
    if [[ $unreachable -ge 6 ]]; then leave_box "no ssh to $IID for $unreachable polls in a row"; exit 1; fi
  else
    unreachable=0
  fi
done

log "final pull"
pulled=0
for _ in 1 2 3; do
  if rsync -az -e "$RSYNC_SSH" "ubuntu@$IP:bench/engine/mutants.out/" "$OUT/"; then pulled=1; break; fi
  sleep 10
done
rsync -az -e "$RSYNC_SSH" "ubuntu@$IP:mutants.log" "$OUT/mutants.log" || log "WARNING mutants.log not pulled"
if [[ $pulled != 1 ]]; then
  log "REPORT NOT RETRIEVED: the final pull of mutants.out failed; $OUT holds only the last partial pull"
  ssh "${SSHOPT[@]}" "ubuntu@$IP" true 2>/dev/null || leave_box "$IID no longer answers ssh"
  exit 1
fi
# cargo-mutants exits 0 (all caught), 2 (some missed) or 3 (some timed out) when it tested every mutant.
case "$mutants_rc" in
  0|2|3) log "report in $OUT"; exit 0 ;;
  *) log "MUTANTS RUN FAILED (exit=${mutants_rc:-never recorded}) - what is in $OUT is not a complete report"; exit 1 ;;
esac
