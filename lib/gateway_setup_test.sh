#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# The gateway setup steps that decide whether a gateway may be measured, run with curl, docker and sudo
# stubbed: a channel or model that never answered must be refused, and a transport error must be retried.
#
# Run: bash lib/gateway_setup_test.sh
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
export TMP
fail=0
check() { if [ "$2" = "$3" ]; then echo "ok   - $1"; else echo "FAIL - $1: got [$2] want [$3]"; fail=1; fi; }
nonzero() { if [ "$1" -ne 0 ]; then echo yes; else echo no; fi; }

mkdir "$TMP/bin"
# curl: a request naming a model fails $TMP/flaky times with exit 28 (and writes nothing, like the real
# one), then answers; a model listed in $TMP/dead always fails, and so does a URL containing $TMP/deadurl,
# with the 000 that -w prints when no answer came.
cat > "$TMP/bin/curl" <<'STUB'
#!/usr/bin/env bash
out=""; model=""; prev=""
for a in "$@"; do
  [ "$prev" = -o ] && out="$a"
  case "$a" in *'"model":"'*) model="${a#*\"model\":\"}"; model="${model%%\"*}" ;; esac
  prev="$a"
done
if [ -e "$TMP/deadurl" ]; then case "$*" in *"$(cat "$TMP/deadurl")"*) printf 000; exit 28 ;; esac; fi
[ -n "$model" ] || exit 0
grep -qxF "$model" "$TMP/dead" 2>/dev/null && exit 28
n=$(( $(cat "$TMP/tries.$model" 2>/dev/null || echo 0) + 1 )); echo "$n" > "$TMP/tries.$model"
[ "$n" -gt "$(cat "$TMP/flaky" 2>/dev/null || echo 0)" ] || exit 28
echo '{"choices":[{"message":{"content":"ok"}}]}' > "$out"
STUB
cat > "$TMP/bin/docker" <<'STUB'
#!/usr/bin/env bash
[ ! -e "$TMP/setup-link" ] || { cat "$TMP/setup-link"; exit 0; }
echo "setup-link: relation users does not exist" >&2
exit 1
STUB
printf '#!/usr/bin/env bash\necho "{}"\n' > "$TMP/bin/jq"
printf '#!/usr/bin/env bash\n' > "$TMP/bin/sleep"
chmod +x "$TMP/bin/"*
reset() { rm -f "$TMP"/tries.* "$TMP/dead" "$TMP/deadurl" "$TMP/setup-link" "$TMP/flaky" /tmp/oa-auth-check; }

# ── one-api: the channel verification line of its `commands` file ─────────────────────────────────
line="$(grep '^for m in ' "$ROOT/gateways/archived/one-api/commands")"
oneapi() { PATH="$TMP/bin:$PATH" /bin/sh -c "$line" > "$TMP/out" 2>&1; RC=$?; }
reset; oneapi
check "one-api: every channel answering is accepted" "$RC" 0
reset; echo claude-3-5-sonnet-20240620 > "$TMP/dead"; oneapi
check "one-api: a dead channel is not passed on the previous channel's answer" "$(nonzero "$RC")" yes
check "one-api: the refusal names the channel" "$(grep -c 'claude-3-5-sonnet-20240620; refusing' "$TMP/out")" 1
reset; echo 2 > "$TMP/flaky"; oneapi
check "one-api: a transport error is retried" "$RC" 0

# ── kaeso: setup.sh ──────────────────────────────────────────────────────────────────────────────
kaeso() {
  PATH="$TMP/bin:$PATH" OTB_GW_CONTAINER=gw OTB_COMPANION_POSTGRES_CONTAINER=pg OTB_COMPANION_VALKEY_CONTAINER=vk \
    bash "$ROOT/gateways/kaeso/setup.sh" > "$TMP/out" 2>&1; RC=$?
}
reset; echo 2 > "$TMP/flaky"; kaeso
check "kaeso: a transport error is retried" "$RC" 0
check "kaeso: a setup-link that yields no token says why" "$(grep -c 'relation users does not exist' "$TMP/out")" 1
reset; echo claude-haiku-4-5 > "$TMP/dead"; kaeso
check "kaeso: a dead model is refused by name" "$(nonzero "$RC")$(grep -c 'verification failed for model claude-haiku-4-5' "$TMP/out")" yes1

reset; echo 'http://127.0.0.1/#token=abc' > "$TMP/setup-link"; echo /platform/v1/ > "$TMP/deadurl"; kaeso
check "kaeso: a setup call that timed out is reported" "$(nonzero "$RC")$(grep -c 'POST /platform/v1/auth/setup returned HTTP 000' "$TMP/out")" yes1

# ── choreolabs: build.sh bind-mounts the host's /proc, /dev and /sys into the unpacked tree ──────────────
awk '/^unmount_all\(\) \{/{p=1} p{print} p&&/^}/{p=0}' "$ROOT/gateways/choreolabs/build.sh" > "$TMP/unmount"
awk '/^unpack\(\) \{/{p=1} p{print} p&&/^}/{p=0}' "$ROOT/gateways/choreolabs/build.sh" > "$TMP/unpack"
root="$TMP/rootfs"; mkdir -p "$root/proc" "$root/dev" "$root/sys"
mounts() { sed "s|$root|ROOT|g" "$TMP/sudo" | grep -E ' (mount|umount) '; }
(
  sudo() { echo "sudo $*" >> "$TMP/sudo"; }
  awk() { printf '%s\n' "$root/proc" "$root/dev" "$root/dev/pts" "$root/sys"; }
  mountpoint() { :; }
  # shellcheck source=/dev/null
  . "$TMP/unmount"
  unmount_all "$root"
)
first_umount="$(mounts | grep -n ' umount ' | head -1 | cut -d: -f1)"
check "choreolabs: the tree is detached from the host's mounts before any unmount" \
  "$(mounts | sed -n "1,${first_umount:-1}p" | grep -c -- '--make-rslave ROOT/')" 3
check "choreolabs: nested mounts are unmounted before their parent" \
  "$(mounts | grep ' umount ' | sed 's/.* //' | tr '\n' ' ')" "ROOT/sys ROOT/proc ROOT/dev/pts ROOT/dev "
: > "$TMP/sudo"
(
  sudo() { echo "sudo $*" >> "$TMP/sudo"; }
  docker() { :; }
  unmount_all() { :; }
  ME=1:1
  # shellcheck source=/dev/null
  . "$TMP/unpack"
  unpack image "$root"
) > /dev/null 2>&1
for d in proc dev sys; do
  check "choreolabs: $d stops propagating to the host as soon as it is bound" \
    "$(mounts | grep -A1 -E -- "--r?bind /$d " | tail -1 | grep -c -- "--make-rslave ROOT/$d")" 1
done

reset
if [ "$fail" -eq 0 ]; then echo "gateway_setup_test.sh: PASS"; else echo "gateway_setup_test.sh: FAIL"; fi
exit "$fail"
