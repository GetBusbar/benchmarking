# lib/rig.sh - fetch the prebuilt bench mock, so a bench box needs NO build toolchain: bare OS + docker is
# enough. Copies mock-<arch> from RIG_URL, which run-on-ec2.sh points at the operator's verified rig
# directory (file://). Sets $MOCK. Idempotent - cached under bin/.
#
# HONESTY: which binary won is logged loudly. A field/CI run must fail if the prebuilt rig can't be
# fetched, rather than silently substituting a stale/locally-modified build that would produce numbers
# the caller believes came from the pinned reproducible rig. The source fallback is therefore opt-in:
# set RIG_ALLOW_SOURCE=1 (local dev only) to permit building from the local tree.
#
# RIG PROVENANCE: the measurement instrument must describe itself, because the same URL can serve different
# binaries over time. fetch_rig sets RIG_MOCK_ORIGIN (release download / cached / local override / source
# build); the box script hands it to the engine with _rig_sha256 of the mock and, best-effort,
# _rig_asset_updated_at (as OTB_RIG_MOCK_*), and the engine records them in the snapshot.
RIG_URL="${RIG_URL:-https://github.com/GetBusbar/benchmarking/releases/download/rig}"
# The API endpoint for the same moving tag, used only to read asset updated_at stamps (best-effort).
RIG_API="${RIG_API:-https://api.github.com/repos/GetBusbar/benchmarking/releases/tags/rig}"
_rig_log(){ echo "[rig] $*" >&2; }

# RIG_MOCK_ORIGIN: how the mock binary was obtained this run. Set by fetch_rig.
RIG_MOCK_ORIGIN=""

# _rig_sha256 <file> -> the hex digest, or EMPTY when it cannot be computed. Never a placeholder: an
# unknown digest must read as null downstream, never as a digest that happens to match nothing.
_rig_sha256(){
  [ -n "${1:-}" ] && [ -r "$1" ] || return 0
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" 2>/dev/null | awk '{print $1}'
  elif command -v shasum   >/dev/null 2>&1; then shasum -a 256 "$1" 2>/dev/null | awk '{print $1}'
  fi
}

# _rig_asset_updated_at <asset-name> -> the release asset's updated_at (ISO), or EMPTY. Best-effort and
# strictly non-fatal: no network, no jq, a rate-limited API or a private repo all yield EMPTY -> null.
# The sha256 above is the AUTHORITATIVE identity; this stamp is human-readable corroboration.
_rig_asset_updated_at(){
  command -v curl >/dev/null 2>&1 || return 0
  local body; body="$(curl -fsSL --max-time 10 "$RIG_API" 2>/dev/null)" || return 0
  [ -n "$body" ] || return 0
  if command -v jq >/dev/null 2>&1; then
    printf '%s' "$body" | jq -r --arg n "$1" '.assets[]? | select(.name==$n) | .updated_at // empty' 2>/dev/null | head -1
  else
    # jq-less fallback: the assets array is one object per asset; find the one naming this file.
    printf '%s' "$body" | tr '}' '\n' | grep -F "\"name\":\"$1\"" \
      | sed -n 's/.*"updated_at":"\([^"]*\)".*/\1/p' | head -1
  fi
}

fetch_rig() { # <repo-root>
  local root="$1" arch="${BENCH_ARCH:-arm64}" err
  mkdir -p "$root/bin"
  # LOCAL-DEV OVERRIDE (opt-in, never on a field/CI box). The prebuilt rig is a Linux ELF; on a
  # non-Linux dev host (macOS) it cannot exec natively. RIG_MOCK_CMD lets a local verifier supply an
  # already-usable mock (e.g. as a --network-host Linux container wrapper) so the SAME harness code
  # path runs unchanged. Must be an executable path. When set we skip the GitHub fetch entirely and
  # honestly log the source.
  if [ -n "${RIG_MOCK_CMD:-}" ]; then
    MOCK="$RIG_MOCK_CMD"
    [ -x "$MOCK" ] || { _rig_log "FATAL mock: RIG_MOCK_CMD '$MOCK' is not executable"; return 1; }
    RIG_MOCK_ORIGIN="local-override"
    _rig_log "mock: LOCAL OVERRIDE RIG_MOCK_CMD=$MOCK - NOT the pinned GitHub rig (local dev)"
    return 0
  fi
  # Cache under an arch-stamped name. Keying only on "bin/mock is executable" silently
  # reused a wrong-arch binary on a reused local workdir when BENCH_ARCH was switched (an arm64 binary
  # passes -x on an arm64 host), attributing numbers to the wrong rig. The arch in the filename makes a
  # switch re-fetch instead of reuse. EC2 boxes are unaffected (rsync --exclude bin gives a clean bin/).
  MOCK="$root/bin/mock-$arch"
  if [ -x "$MOCK" ]; then RIG_MOCK_ORIGIN="cached"; _rig_log "mock: reusing cached $MOCK"; fi
  if [ ! -x "$MOCK" ]; then
    # Download to a private temp name and rename into place, so a concurrent fetch on the same root
    # (or an interrupted one) can never leave a half-written binary at the path that gets executed
    # and hashed.
    local tmp="$MOCK.part.$$"
    err="$(curl -fsSL "$RIG_URL/mock-$arch" -o "$tmp" 2>&1)"
    if [ $? -eq 0 ] && [ -s "$tmp" ] && chmod +x "$tmp" && mv -f "$tmp" "$MOCK"; then
      RIG_MOCK_ORIGIN="release"; _rig_log "mock: prebuilt mock-$arch ($RIG_URL/mock-$arch)"
    elif rm -f "$tmp"; [ "${RIG_ALLOW_SOURCE:-0}" = 1 ] && ( cd "$root/mock" && cargo build --release >/dev/null 2>&1 ); then
      # The mock is a WORKSPACE MEMBER, so cargo writes it to the workspace target dir, not
      # mock/target. A failed copy is fatal: reporting a
      # source build of a binary that is not there would be provenance for nothing.
      if ! cp "$root/target/release/mock" "$MOCK"; then
        _rig_log "FATAL mock: source build finished but $root/target/release/mock could not be copied to $MOCK"
        return 1
      fi
      RIG_MOCK_ORIGIN="source-build"
      _rig_log "mock: FELL BACK to local cargo build (RIG_ALLOW_SOURCE=1) - NOT the pinned rig"
    else
      _rig_log "FATAL mock: cannot fetch $RIG_URL/mock-$arch (${err:-download failed})"
      [ "${RIG_ALLOW_SOURCE:-0}" = 1 ] || _rig_log "  (source fallback is opt-in: set RIG_ALLOW_SOURCE=1 for local dev)"
      return 1
    fi
  fi
  if [ -n "${BENCH_ENGINE_COMMIT:-}" ]; then
    local actual
    actual="$("$MOCK" engine-commit 2>/dev/null)" || { _rig_log "FATAL mock: cannot read instrument stamp"; return 1; }
    [ "$actual" = "$BENCH_ENGINE_COMMIT" ] || {
      _rig_log "FATAL mock: stamp '$actual' differs from required '$BENCH_ENGINE_COMMIT'"
      return 1
    }
  fi
}
