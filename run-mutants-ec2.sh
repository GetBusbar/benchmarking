#!/usr/bin/env bash
# Run cargo-mutants for the engine on ONE big EC2 box and bring the report home.
#
# WHY NOT LOCALLY: 2,318 mutants x a ~60s test suite is 38 hours serial, and the parallelism that
# makes it tractable pinned a laptop hard enough to reboot it (load average 58). Mutation testing is
# embarrassingly parallel and completely stateless, which is exactly the shape a big short-lived box
# is for. It also keeps the machine you are working on usable.
#
# The box is terminated on every exit path, including failure and Ctrl-C, except one: a box that stops
# answering ssh is left to finish, and the way back to it (watch-mutants.sh) is printed. A SIGKILL'd or
# vanished orchestrator cannot run that trap, so the box also carries its own backstop: it is launched with
# instance-initiated-shutdown-behavior=terminate and a `shutdown -h +MUTANT_MAX_MIN` in its user-data,
# and it is tagged purpose=gateway-bench so `run-on-ec2.sh kill` reaches it too.
set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
export PATH="$HERE/lib:$PATH"   # bench-aws: the same account and region selection as run-on-ec2.sh
STATE="${BENCH_STATE_DIR:-$HOME/.cache/gateway-bench}"
# This run's own key pair and security group, created below and deleted on exit.
RUN_NAME="engine-mutants-$(date +%s)-$$-$RANDOM"
KEYFILE="$STATE/$RUN_NAME.pem"
ITYPE="${MUTANT_ITYPE:-m7g.8xlarge}"          # 32 vCPU Graviton; same arch family as the bench boxes
JOBS="${MUTANT_JOBS:-12}"                      # test processes in flight; see the note by --jobs below
MAX_MIN="${MUTANT_MAX_MIN:-720}"               # box self-terminates after this many minutes, whatever happens here
SSM="/aws/service/canonical/ubuntu/server/24.04/stable/current/arm64/hvm/ebs-gp3/ami-id"

log() { printf '[%s] %s\n' "$(date -u +%H:%M:%S)" "$*" || true; }

SHA="$(git -C "$HERE" rev-parse HEAD)"
# `branch -r --contains` exits 0 even when NO remote branch contains the commit (it just prints
# nothing), so the test is on its output, the same form run-on-ec2.sh uses.
if ! git -C "$HERE" branch -r --contains "$SHA" 2>/dev/null | grep -q .; then
  echo "PREFLIGHT: $SHA is not pushed; the box fetches by SHA and would fail." >&2; exit 1
fi
mkdir -p "$STATE" || exit 1
AMI="$(bench-aws ssm get-parameter --name "$SSM" --query Parameter.Value --output text)" || exit 1

IID=""; SG=""; SG_TRIED=0; CREATED_KEY=0; LAUNCHED_AT=""; LEAVE_BOX=0
# An interrupted run-instances may have started a box without returning its id. Its key name is this run's
# alone. A new box can take a few seconds to be listed.
find_launched_box() {
  local found="" looked=0 try
  for try in 1 2 3; do
    looked=0
    if found="$(bench-aws ec2 describe-instances --filters "Name=key-name,Values=$RUN_NAME" \
          "Name=instance-state-name,Values=pending,running" \
          --query 'Reservations[].Instances[].InstanceId' --output text)"; then
      looked=1
      IID="$(printf '%s\n' "$found" | grep -oE '^i-[0-9a-f]+' | head -1)"
      [[ -z "$IID" ]] || return 0
    fi
    [[ $try == 3 ]] || sleep 5
  done
  [[ $looked == 1 ]] && return 0
  log "COULD NOT LOOK UP the launch: a box may be running and billing with the key name $RUN_NAME - terminate it by hand (or ./run-on-ec2.sh kill)"
  log "keeping the key pair and security group of that name: such a box still uses them"
  return 1
}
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
cleanup() {
  trap '' INT TERM HUP PIPE   # a second signal, or a line nobody reads, must not cut the terminate short
  [[ $LEAVE_BOX == 0 ]] || return
  if [[ -z "$IID" && -n "$LAUNCHED_AT" ]]; then find_launched_box || return; fi
  if [[ -n "$IID" ]]; then
    log "terminating $IID"
    if ! bench-aws ec2 terminate-instances --instance-ids "$IID" >/dev/null && ! box_gone; then
      log "TERMINATE FAILED for $IID - it is still billing; terminate it by hand (or ./run-on-ec2.sh kill)"
      log "keeping $KEYFILE and security group $SG: the box still uses them"
      return
    fi
    # The group cannot be deleted while the box's network interface is still attached.
    [[ -z "$SG" ]] || bench-aws ec2 wait instance-terminated --instance-ids "$IID" >/dev/null 2>&1
    IID=""
  fi
  if [[ -n "$SG" ]]; then
    bench-aws ec2 delete-security-group --group-id "$SG" >/dev/null || log "could not delete security group $SG ($RUN_NAME)"
    SG=""
  elif [[ $SG_TRIED == 1 ]]; then
    log "security group $RUN_NAME may exist: creating it returned no id - delete it by that name"
  fi
  if [[ $CREATED_KEY == 1 ]]; then
    bench-aws ec2 delete-key-pair --key-name "$RUN_NAME" >/dev/null || log "could not delete key pair $RUN_NAME"
    rm -f "$KEYFILE"
    CREATED_KEY=0
  fi
}
# EXIT does the terminate; a signal only has to EXIT. A handler that terminated the box and returned
# would resume the script - straight back into the poll loop against a dead host, forever.
trap cleanup EXIT
trap '' PIPE   # whoever reads this output may go away; the run goes on
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP
die() { log "FATAL: $*"; exit 1; }
# No ssh does not mean no run: this machine may have changed network. Hours of results are on that box.
leave_box() { # leave_box <why>
  if box_gone; then log "$1 - $IID is already gone, deleting its key and security group"; return; fi
  LEAVE_BOX=1
  log "$1 - NOT terminating $IID, its run may be healthy"
  log "$IID shuts itself down $MAX_MIN minutes after launch, about $((MAX_MIN - ($(date +%s) - LAUNCHED_AT) / 60)) minutes from now. To reattach before that:"
  log "  ${BENCH_STATE_DIR:+BENCH_STATE_DIR=$(printf '%q' "$BENCH_STATE_DIR") }$(printf '%q' "$HERE/watch-mutants.sh") $IID $IP"
  log "It admits ssh from $MYIP only. If this machine's public address is no longer that, allow the new one first:"
  log "  $(printf '%q' "$HERE/lib/bench-aws") ec2 authorize-security-group-ingress --group-id $SG --protocol tcp --port 22 --cidr NEW_ADDRESS/32"
}

MYIP="$(curl -fsS --max-time 10 https://checkip.amazonaws.com | tr -d '[:space:]')"
[[ "$MYIP" =~ ^([0-9]{1,3}\.){3}[0-9]{1,3}$ ]] || die "could not determine this machine's public IPv4 for the SSH rule"
CREATED_KEY=1
( umask 077; bench-aws ec2 create-key-pair --key-name "$RUN_NAME" --query KeyMaterial --output text > "$KEYFILE" ) \
  && grep -q 'PRIVATE KEY' "$KEYFILE" || die "create-key-pair failed"
SG_TRIED=1
SG="$(bench-aws ec2 create-security-group --group-name "$RUN_NAME" --description "engine mutants run-local SSH" \
      ${BENCH_VPC_ID:+--vpc-id "$BENCH_VPC_ID"} --query GroupId --output text)" || die "create-security-group failed"
[[ "$SG" == sg-* ]] || { SG=""; die "create-security-group returned no group id"; }
bench-aws ec2 authorize-security-group-ingress --group-id "$SG" --protocol tcp --port 22 --cidr "$MYIP/32" >/dev/null \
  || die "could not open ssh on $SG for $MYIP"

log "launching $ITYPE for mutants @ $SHA"
LAUNCHED_AT="$(date +%s)"
IID="$(bench-aws ec2 run-instances --image-id "$AMI" --instance-type "$ITYPE" --key-name "$RUN_NAME" \
  --security-group-ids "$SG" ${BENCH_SUBNET_ID:+--subnet-id "$BENCH_SUBNET_ID"} \
  --instance-initiated-shutdown-behavior terminate \
  --user-data "$(printf '#!/bin/bash\nshutdown -h +%s\n' "$MAX_MIN")" \
  --block-device-mappings '[{"DeviceName":"/dev/sda1","Ebs":{"VolumeSize":60,"VolumeType":"gp3","DeleteOnTermination":true}}]' \
  --tag-specifications '[{"ResourceType":"instance","Tags":[{"Key":"Name","Value":"engine-mutants"},{"Key":"purpose","Value":"gateway-bench"}]}]' \
  --query 'Instances[0].InstanceId' --output text)" || exit 1
log "instance $IID"
# Named for the instance so watch-mutants.sh can reattach to this box, and so a report is never mixed
# with an earlier run's.
mv "$KEYFILE" "$STATE/$IID.pem" && KEYFILE="$STATE/$IID.pem"
OUT="$HERE/results/mutants/$IID"
bench-aws ec2 wait instance-running --instance-ids "$IID" || die "$IID never reached running"
IP="$(bench-aws ec2 describe-instances --instance-ids "$IID" \
      --query 'Reservations[].Instances[].PublicIpAddress' --output text)"
[[ -n "$IP" && "$IP" != "None" ]] || die "$IID has no public IP"
KNOWN_HOSTS="$STATE/$IID.known_hosts"
python3 "$HERE/lib/ssh_trust.py" "$IID" "$IP" "$KNOWN_HOSTS" || die "host key authentication failed"
SSHOPT=(-o BatchMode=yes -o StrictHostKeyChecking=yes -o "UserKnownHostsFile=$KNOWN_HOSTS" -o ConnectTimeout=15 -o ServerAliveInterval=15 -o ServerAliveCountMax=8 -i "$KEYFILE")
printf -v RSYNC_SSH '%q ' ssh "${SSHOPT[@]}"
log "ip $IP - waiting for ssh"
ssh_ok=0
for _ in $(seq 1 40); do
  ssh "${SSHOPT[@]}" "ubuntu@$IP" true 2>/dev/null && { ssh_ok=1; break; }; sleep 10
done
[[ $ssh_ok == 1 ]] || die "ssh to $IP never came up"

log "provisioning (rust + cargo-mutants); this compiles cargo-mutants once, a few minutes"
ssh "${SSHOPT[@]}" "ubuntu@$IP" bash -s <<'REMOTE'
set -e
sudo -n NEEDRESTART_MODE=l apt-get update -qq
sudo -n NEEDRESTART_MODE=l DEBIAN_FRONTEND=noninteractive apt-get install -y -qq build-essential pkg-config libssl-dev git >/dev/null
curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal >/dev/null
. "$HOME/.cargo/env"
cargo install cargo-mutants --locked >/dev/null 2>&1 || cargo install cargo-mutants --locked
echo "rustc $(rustc --version) / $(cargo mutants --version)"
REMOTE
[[ $? == 0 ]] || die "provisioning failed on $IP"

log "cloning @ $SHA"
ssh "${SSHOPT[@]}" "ubuntu@$IP" "git clone -q https://github.com/GetBusbar/benchmarking.git bench && git -C bench checkout -q $SHA && echo cloned" \
  || die "clone/checkout of $SHA failed on $IP"

# --jobs, not --test-threads: cargo-mutants runs whole `cargo test` invocations in parallel, and the
# suite contains timing-sensitive socket tests (the stream search simulator). Oversubscribing makes
# those flake, and a flaky test reports a mutant as CAUGHT when it was not - a false pass, which is
# worse than a slow run. 12 on 32 vCPU leaves each test process real headroom.
log "running mutants (-j $JOBS) - this is the long part"
ssh "${SSHOPT[@]}" "ubuntu@$IP" bash -s <<REMOTE
. "\$HOME/.cargo/env"
# RAISE THE DESCRIPTOR LIMIT FIRST. Ubuntu ships nofile=1024, and this suite binds a listener per
# socket test with \$JOBS whole test-suite processes in flight under cargo-mutants - unlifted, this
# hits EMFILE ("Too many open files") even at the baseline run, before any mutant is tried. Same fix
# as run-on-ec2.sh applies for the same reason.
ulimit -n 1048576 2>/dev/null || ulimit -n "\$(ulimit -Hn)" 2>/dev/null || true
echo "[mutants] nofile soft=\$(ulimit -Sn) hard=\$(ulimit -Hn)"
cd ~/bench/engine || exit 1
# --output: the default is the workspace root (~/bench), which is not where the report is pulled from.
rm -f ~/.mutants-rc
nohup bash -c 'cargo mutants --jobs $JOBS --timeout 300 --output "\$HOME/bench/engine"; echo \$? > ~/.mutants-rc' > ~/mutants.log 2>&1 &
echo started
REMOTE
[[ $? == 0 ]] || die "could not start cargo mutants on $IP"

log "waiting for completion (polling every 5m)"
# `pgrep -c` prints 0 AND exits 1 when nothing matches, so the old `|| echo 0` produced "0\n0", which
# never equals "0": a finished run was polled forever. `|| true` keeps pgrep's own count. An ssh
# failure reads as "?"; after 6 of those in a row (30 min) the box is left to finish on its own.
unreachable=0
while :; do
  sleep 300
  st="$(ssh "${SSHOPT[@]}" "ubuntu@$IP" 'n=$(pgrep -c cargo-mutants || true); echo "$n"; [ "$n" != 0 ] || sleep 2; printf "rc=%s\n" "$(cat ~/.mutants-rc 2>/dev/null)"' 2>/dev/null)"
  done_now="$(printf '%s\n' "$st" | head -1 | tr -d '\r\n ')"
  mutants_rc="$(printf '%s\n' "$st" | sed -n 's/^rc=//p' | tr -d '\r\n ')"
  [[ -n "$done_now" ]] || done_now="?"
  tail_now="$(ssh "${SSHOPT[@]}" "ubuntu@$IP" 'tail -1 ~/mutants.log 2>/dev/null' 2>/dev/null || true)"
  log "mutants running=$done_now | $tail_now"
  [[ "$done_now" == "0" ]] && break
  if [[ "$done_now" == "?" ]]; then
    unreachable=$((unreachable + 1))
    if [[ $unreachable -ge 6 ]]; then leave_box "no ssh for $unreachable polls in a row"; exit 1; fi
  else
    unreachable=0
  fi
done

log "pulling report"
mkdir -p "$OUT"
pulled=0
for _ in 1 2 3; do
  if rsync -az -e "$RSYNC_SSH" "ubuntu@$IP:~/bench/engine/mutants.out/" "$OUT/"; then pulled=1; break; fi
  sleep 10
done
rsync -az -e "$RSYNC_SSH" "ubuntu@$IP:~/mutants.log" "$OUT/mutants.log" || log "WARNING mutants.log not pulled"
if [[ $pulled != 1 ]]; then
  if ssh "${SSHOPT[@]}" "ubuntu@$IP" true 2>/dev/null; then
    log "REPORT NOT RETRIEVED: mutants.out could not be pulled from $IP, which answers ssh; the box is terminated on exit"
  else
    leave_box "REPORT NOT RETRIEVED: $IP no longer answers ssh"
  fi
  exit 1
fi
# cargo-mutants exits 0 (all caught), 2 (some missed) or 3 (some timed out) when it tested every mutant.
case "$mutants_rc" in
  0|2|3) log "report in $OUT"; ls -la "$OUT" | head || true; exit 0 ;;
  *) log "MUTANTS RUN FAILED (exit=${mutants_rc:-never recorded}) - what is in $OUT is not a complete report"
     tail -20 "$OUT/mutants.log" 2>/dev/null
     exit 1 ;;
esac
