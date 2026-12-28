#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Post-boot bootstrap for Kaeso 0.11.9.
#
# Kaeso stores organizations, projects, provider credentials, catalogue models, and API keys in
# PostgreSQL and configures them through its Platform API after initial boot. This script uses
# Kaeso's documented `kaeso-instance setup-link` command and Platform API to create one org, one
# project, four provider credentials (openai, anthropic, google, amazon-bedrock), five catalogue
# models covering the five native egress wires, and one project key, then sets that key's hash in
# PostgreSQL to SHA-256($OTB_GW_AUTH) so the harness authenticates deterministically across cold
# restarts without minting a per-boot secret.

set -euo pipefail

GW_PORT="${OTB_GW_PORT:-8080}"
GW_AUTH="${OTB_GW_AUTH:-sk-kso-000000000000000000000000000000000000000000000001}"
GW_CONTAINER="${OTB_GW_CONTAINER:?OTB_GW_CONTAINER must be set by otb}"
PG_CONTAINER="${OTB_COMPANION_POSTGRES_CONTAINER:?OTB_COMPANION_POSTGRES_CONTAINER must be set by otb}"
VK_CONTAINER="${OTB_COMPANION_VALKEY_CONTAINER:?OTB_COMPANION_VALKEY_CONTAINER must be set by otb}"
BASE="http://127.0.0.1:${GW_PORT}"
ORIGIN="http://localhost:${GW_PORT}"
JAR="$(mktemp /tmp/kaeso-setup-jar.XXXXXX)"
RESP="$(mktemp /tmp/kaeso-setup-resp.XXXXXX)"
trap 'rm -f "$JAR" "$RESP"' EXIT

# Wait until /healthz responds 200 (the TCP port can bind slightly before migrations finish).
ready=0
for _ in $(seq 1 60); do
  if curl -sf -m 2 "${BASE}/healthz" >/dev/null 2>&1; then
    ready=1
    break
  fi
  sleep 0.5
done
if [ "$ready" != 1 ]; then
  echo "kaeso setup: /healthz never answered 200 on ${BASE}" >&2
  exit 1
fi

# Run setup only if no user exists yet (idempotent across warm restarts, fresh on cold restarts).
setup_output="$(docker exec "$GW_CONTAINER" /usr/local/bin/kaeso-instance setup-link 2>&1 || true)"
setup_token="$(printf '%s' "$setup_output" | sed -nE 's/.*#token=([^[:space:]]+).*/\1/p' | head -n 1)"
# No token is normal when a user already exists; otherwise this output is the only clue.
[ -n "$setup_token" ] || echo "kaeso setup: no setup token, assuming this instance is already configured; setup-link said: ${setup_output}" >&2

if [ -n "$setup_token" ]; then
  api_call() {
    local method="$1" path="$2" body="${3:-}"
    local code
    : > "$RESP"   # curl leaves the last answer in place when no body arrives
    # || true: a transport error is reported below, as HTTP 000, instead of ending the script in silence.
    if [ -n "$body" ]; then
      code="$(curl -s -m 15 -o "$RESP" -w '%{http_code}' -c "$JAR" -b "$JAR" \
        -X "$method" "${BASE}/platform/v1/${path}" \
        -H "Origin: ${ORIGIN}" \
        -H "Content-Type: application/json" \
        -d "$body")" || true
    else
      code="$(curl -s -m 15 -o "$RESP" -w '%{http_code}' -c "$JAR" -b "$JAR" \
        -X "$method" "${BASE}/platform/v1/${path}" \
        -H "Origin: ${ORIGIN}")" || true
    fi
    case "$code" in
      2*) return 0 ;;
      *)
        echo "kaeso setup: ${method} /platform/v1/${path} returned HTTP ${code}: $(cat "$RESP")" >&2
        return 1
        ;;
    esac
  }

  api_call POST "auth/setup" "$(jq -nc --arg token "$setup_token" \
    '{token: $token, email: "owner@example.com", name: "Owner", org_name: "Benchmark", password: "correct horse battery staple"}')"

  api_call GET "auth/session"
  org_id="$(jq -r '.memberships[0].org_id // empty' "$RESP")"
  [ -n "$org_id" ] || { echo "kaeso setup: missing org_id in session: $(cat "$RESP")" >&2; exit 1; }

  api_call POST "orgs/${org_id}/projects" '{"name":"Benchmark"}'
  project_id="$(jq -r '.id // empty' "$RESP")"
  [ -n "$project_id" ] || { echo "kaeso setup: missing project id: $(cat "$RESP")" >&2; exit 1; }

  # Provider credentials pointing at the local mock (base URLs come from env).
  api_call POST "orgs/${org_id}/credentials" \
    '{"provider":"openai","name":"mock-openai","secret":"sk-bench-openai-credential-0001"}'
  api_call POST "orgs/${org_id}/credentials" \
    '{"provider":"anthropic","name":"mock-anthropic","secret":"sk-ant-bench-anthropic-credential-0001"}'
  api_call POST "orgs/${org_id}/credentials" \
    '{"provider":"google","name":"mock-google","secret":"AIzaBenchGoogleCredential00000000000001"}'
  api_call POST "orgs/${org_id}/credentials" \
    '{"provider":"amazon-bedrock","name":"mock-bedrock","secret":"ABSKBenchBedrockCredential0000000000001","location":"us-east-1"}'

  # Five disjoint catalogue models covering the five native egress wires Kaeso supports.
  api_call POST "orgs/${org_id}/projects/${project_id}/models" \
    '{"provider":"openai","model_id":"gpt-4o-mini","overrides":{"egress_dialect":"openai_chat"}}'
  api_call POST "orgs/${org_id}/projects/${project_id}/models" \
    '{"provider":"openai","model_id":"gpt-5.4-mini"}'
  api_call POST "orgs/${org_id}/projects/${project_id}/models" \
    '{"provider":"anthropic","model_id":"claude-haiku-4-5"}'
  api_call POST "orgs/${org_id}/projects/${project_id}/models" \
    '{"provider":"google","model_id":"gemini-2.5-flash-lite"}'
  api_call POST "orgs/${org_id}/projects/${project_id}/models" \
    '{"provider":"amazon-bedrock","model_id":"amazon.nova-pro-v1:0"}'

  # Create a project key via the Platform API, then align its stored SHA-256 hash in PostgreSQL
  # with the deterministic key declared in definition.json so every process (and cold restart)
  # authenticates identically.
  api_call POST "orgs/${org_id}/projects/${project_id}/keys" '{"name":"bench"}'
  key_hash_hex="$(python3 -c 'import hashlib, sys; print(hashlib.sha256(sys.argv[1].encode()).hexdigest())' "$GW_AUTH")"
  key_body="${GW_AUTH#sk-kso-}"
  key_prefix="${key_body:0:6}"
  key_last4="${key_body: -4}"

  docker exec -i "$PG_CONTAINER" psql -v ON_ERROR_STOP=1 -U kaeso -d kaeso \
    -v h="$key_hash_hex" -v pfx="$key_prefix" -v l4="$key_last4" <<'SQL' >/dev/null
UPDATE api_keys
   SET secret_hash = decode(:'h', 'hex'),
       secret_prefix = :'pfx',
       secret_last4 = :'l4'
 WHERE name = 'bench';
SQL
  docker exec "$VK_CONTAINER" valkey-cli FLUSHDB >/dev/null
fi

# Verify every declared egress model answers with non-empty assistant content before measuring.
for m in gpt-4o-mini gpt-5.4-mini claude-haiku-4-5 gemini-2.5-flash-lite amazon.nova-pro-v1:0; do
  ok=0
  for _ in $(seq 1 20); do
    : > "$RESP"   # curl leaves the last answer in place when no body arrives
    curl -s -m 10 -X POST "${BASE}/v1/chat/completions" \
      -H "Content-Type: application/json" \
      -H "Authorization: Bearer ${GW_AUTH}" \
      -d "{\"model\":\"${m}\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}],\"max_tokens\":1}" \
      -o "$RESP" || true
    if python3 -c 'import json, sys; d=json.load(open(sys.argv[1])); assert not d.get("error"); assert any(isinstance(c.get("message",{}).get("content"),str) and c["message"]["content"].strip() for c in d.get("choices",[]))' "$RESP" 2>/dev/null; then
      ok=1
      break
    fi
    sleep 0.5
  done
  if [ "$ok" != 1 ]; then
    echo "kaeso setup: verification failed for model ${m}: $(cat "$RESP")" >&2
    exit 1
  fi
done
