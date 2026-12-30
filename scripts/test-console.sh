#!/usr/bin/env bash
# Run the real headless Chrome E2E suites for Harksome's six-screen owner console:
#   1. tests/console_e2e.mjs (default simulation-only console, callbacks disabled)
#   2. tests/console_owner_bindings_e2e.mjs (delivery issue bindings + signed loopback
#      /webhooks/unipile/hosted-auth callbacks with per-workspace allowlist & alias)
# Uses fictional disposable workspaces only, keeps real outreach OFF, and never prints tokens.
set -euo pipefail
umask 077

cd "$(dirname "$0")/.."

: "${DATABASE_URL:?Set DATABASE_URL to a disposable local PostgreSQL database}"

# Keep launcher strictly local and simulation-only: never bind Railway/public host or inherit
# external Unipile/Resend/callback settings from the caller's environment.
unset RAILWAY_PUBLIC_DOMAIN COMET_HOST PORT
unset COMET_PROSPECT_OUTREACH COMET_AUTONOMOUS_OUTREACH COMET_NEWSLETTER_BROADCASTS COMET_LINKEDIN_AUTHORIZED COMET_LINKEDIN_INMAIL COMET_UNIPILE_LINKEDIN_ENABLED COMET_UNIPILE_RELATION_ENABLED COMET_OVERSIGHT_TEST
unset COMET_NEWSLETTER_WORKSPACE COMET_NEWSLETTER_TEST_RECIPIENT COMET_PUBLIC_URL
for _env_var in "${!COMET_RESEND_@}" "${!RESEND_@}"; do
  unset "$_env_var"
done
unset _env_var
unset COMET_UNIPILE_LIVE_DELIVERY COMET_UNIPILE_SIMULATED_LOOPBACK
unset COMET_UNIPILE_WORKSPACE_ALLOWLIST
unset COMET_UNIPILE_WEBHOOK_ENABLED COMET_UNIPILE_WEBHOOK_SECRET COMET_UNIPILE_WEBHOOK_AUTH COMET_UNIPILE_WEBHOOK_MAX_SKEW_SECS
unset COMET_UNIPILE_ACCOUNT_STATUS_ENABLED COMET_UNIPILE_ACCOUNT_STATUS_SECRET COMET_UNIPILE_ACCOUNT_STATUS_AUTH COMET_UNIPILE_ACCOUNT_STATUS_MAX_SKEW_SECS
unset COMET_UNIPILE_HOSTED_AUTH_ENABLED COMET_UNIPILE_HOSTED_AUTH_NOTIFY_URL COMET_UNIPILE_HOSTED_AUTH_SECRET COMET_UNIPILE_HOSTED_AUTH_AUTH COMET_UNIPILE_HOSTED_AUTH_ALIAS_SIGNATURE COMET_UNIPILE_HOSTED_AUTH_MAX_SKEW_SECS
unset COMET_UNIPILE_HOSTED_AUTH_SUCCESS_REDIRECT_URL COMET_UNIPILE_HOSTED_AUTH_FAILURE_REDIRECT_URL
unset UNIPILE_UI_TEST_API_KEY UNIPILE_UI_TEST_DSN UNIPILE_UI_TEST_WEBHOOK_SECRET UNIPILE_UI_TEST_NOTIFY_URL
export COMET_SEED=0

# Refuse non-local DATABASE_URL targets.
python3 -B - "$DATABASE_URL" <<'PY'
import sys
from urllib.parse import parse_qs, urlsplit

url = sys.argv[1]
parsed = urlsplit(url)
if parsed.scheme not in {"postgres", "postgresql"}:
    sys.exit(f"Unsupported DATABASE_URL scheme: {parsed.scheme!r}")
allowed = {None, "", "127.0.0.1", "localhost", "::1"}
if parsed.hostname not in allowed:
    sys.exit(f"Refusing non-local DATABASE_URL host {parsed.hostname!r}; use a disposable local database.")
for qh in parse_qs(parsed.query).get("host", []):
    if qh not in {"127.0.0.1", "localhost", "::1"} and not qh.startswith("/"):
        sys.exit(f"Refusing non-local DATABASE_URL query host {qh!r}; use a disposable local database.")
PY

# Require Node.js >= 24 (browser E2E suites use Node 24 built-in WebSocket and fetch).
if ! command -v node >/dev/null 2>&1; then
  echo "Node.js >= 24 is required for browser console E2E tests, but node was not found in PATH." >&2
  exit 1
fi
node_version="$(node -v)"
node_major="$(node -p 'process.versions.node.split(".")[0]')"
if [[ ! "$node_major" =~ ^[0-9]+$ ]] || (( node_major < 24 )); then
  echo "Node.js >= 24 is required for browser console E2E tests, found ${node_version}." >&2
  exit 1
fi

# Require a real Chrome binary via CHROME_BIN or google-chrome in PATH; fail closed if missing.
chrome_bin=""
if [[ -n "${CHROME_BIN:-}" ]]; then
  if [[ "$CHROME_BIN" == */* ]]; then
    if [[ -x "$CHROME_BIN" ]]; then
      chrome_bin="$CHROME_BIN"
    fi
  else
    chrome_bin="$(type -P "$CHROME_BIN" 2>/dev/null || true)"
  fi
  if [[ -z "$chrome_bin" || ! -x "$chrome_bin" ]]; then
    echo "CHROME_BIN is set to '${CHROME_BIN}', but it is not an executable browser binary." >&2
    exit 1
  fi
else
  chrome_bin="$(type -P google-chrome 2>/dev/null || true)"
  if [[ -z "$chrome_bin" || ! -x "$chrome_bin" ]]; then
    echo "Chrome browser not found. Install google-chrome or set CHROME_BIN." >&2
    exit 1
  fi
fi
chrome_bin="$(python3 -B -c 'import os, sys; print(os.path.abspath(sys.argv[1]))' "$chrome_bin")"

# Use explicit COMET_BIN when supplied (e.g., freshly compiled CI binary), else build locally.
if [[ -n "${COMET_BIN:-}" ]]; then
  bin="$COMET_BIN"
else
  bin="${CARGO_TARGET_DIR:-target}/debug/comet"
  cargo build --locked
fi
if [[ ! -x "$bin" ]]; then
  echo "Harksome binary (comet) not found or not executable: $bin" >&2
  exit 1
fi

pick_port() {
  python3 -B -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()'
}

if [[ -n "${COMET_PORT:-}" ]]; then
  if [[ ! "$COMET_PORT" =~ ^[0-9]+$ ]] || (( COMET_PORT < 1 || COMET_PORT > 65535 )); then
    echo "Invalid COMET_PORT: ${COMET_PORT}" >&2
    exit 1
  fi
  port="$COMET_PORT"
else
  port="$(pick_port)"
fi
comet_url="http://127.0.0.1:${port}"

tmp_dir="$(mktemp -d "${TMPDIR:-/tmp}/comet-console-e2e.XXXXXX")"
server_log="${tmp_dir}/comet-serve.log"
e2e_log="${tmp_dir}/console-e2e.log"
owner_server_log="${tmp_dir}/comet-serve-owner.log"
owner_e2e_log="${tmp_dir}/console-owner-bindings-e2e.log"
server_pid=""

stop_server() {
  if [[ -n "$server_pid" ]]; then
    kill "$server_pid" 2>/dev/null || true
    for _ in $(seq 1 30); do
      if ! kill -0 "$server_pid" 2>/dev/null; then
        break
      fi
      sleep 0.1
    done
    if kill -0 "$server_pid" 2>/dev/null; then
      kill -9 "$server_pid" 2>/dev/null || true
    fi
    wait "$server_pid" 2>/dev/null || true
    server_pid=""
  fi
}

cleanup() {
  stop_server
  rm -rf "$tmp_dir"
}
trap cleanup EXIT

wait_healthy() {
  local url="$1"
  local log_file="$2"
  local ready=0
  for _ in $(seq 1 150); do
    if ! kill -0 "$server_pid" 2>/dev/null; then
      echo "comet serve exited before becoming healthy." >&2
      cat "$log_file" >&2
      exit 1
    fi
    if curl -fsS --noproxy '*' --max-time 2 "${url}/health" >/dev/null 2>&1; then
      ready=1
      break
    fi
    sleep 0.1
  done
  if [[ "$ready" -ne 1 ]]; then
    echo "comet serve did not become healthy at ${url}/health." >&2
    cat "$log_file" >&2
    exit 1
  fi
}

# Provision fictional disposable workspaces without printing credentials.
field() {
  python3 -B -c 'import json, sys; print(json.load(sys.stdin)[sys.argv[1]])' "$1"
}

primary_json="$("$bin" init 'Console E2E Primary')"
empty_json="$("$bin" init 'Console E2E Empty')"
primary_ws_id="$(field workspace_id <<<"$primary_json")"
human_token="$(field human_token <<<"$primary_json")"
agent_token="$(field agent_token <<<"$primary_json")"
empty_human_token="$(field human_token <<<"$empty_json")"
second_json="$("$bin" agent "$primary_ws_id" 'Console E2E Secondary')"
second_agent_token="$(field agent_token <<<"$second_json")"
unset primary_json empty_json second_json

# Ensure both CHROME_BIN and google-chrome in PATH resolve to the validated browser binary.
run_path="$PATH"
if [[ "$(type -P google-chrome 2>/dev/null || true)" != "$chrome_bin" ]]; then
  shim_dir="${tmp_dir}/bin"
  mkdir -p "$shim_dir"
  printf '#!/usr/bin/env bash\nexec %q "$@"\n' "$chrome_bin" > "${shim_dir}/google-chrome"
  chmod +x "${shim_dir}/google-chrome"
  run_path="${shim_dir}:${PATH}"
fi

# 1. Default simulation-only console E2E (callbacks disabled, zero loopback Unipile config).
COMET_AUTONOMOUS_OUTREACH=enabled COMET_PORT="$port" "$bin" serve >"$server_log" 2>&1 &
server_pid=$!
wait_healthy "$comet_url" "$server_log"

echo "Running console browser E2E with Node ${node_version} and Chrome (${chrome_bin})"

status=0
PATH="$run_path" \
CHROME_BIN="$chrome_bin" \
COMET_URL="$comet_url" \
COMET_HUMAN="$human_token" \
COMET_AGENT="$agent_token" \
COMET_SECOND_AGENT="$second_agent_token" \
COMET_OTHER_HUMAN="$empty_human_token" \
  node tests/console_e2e.mjs 2>&1 | tee "$e2e_log" || status=$?

oversight_json="$("$bin" init 'Outreach verification')"
COMET_OVERSIGHT_TEST=1 CHROME_BIN="$chrome_bin" COMET_URL="$comet_url" \
COMET_HUMAN="$(field human_token <<<"$oversight_json")" COMET_AGENT="$(field agent_token <<<"$oversight_json")" \
COMET_SECOND_AGENT="$second_agent_token" COMET_OTHER_HUMAN="$empty_human_token" node tests/console_e2e.mjs
unset oversight_json human_token agent_token second_agent_token empty_human_token
stop_server

if [[ "$status" -ne 0 ]]; then
  echo "Console browser E2E failed (exit ${status}). Recent server log:" >&2
  tail -n 60 "$server_log" >&2 || true
  exit "$status"
fi

# Fail closed if the expected E2E success marker was not emitted.
if ! grep -Fq 'ALL E2E CHECKS PASSED' "$e2e_log"; then
  echo "Console browser E2E exited 0 without expected success marker ('ALL E2E CHECKS PASSED')." >&2
  tail -n 60 "$server_log" >&2 || true
  exit 1
fi

# 2. Owner bindings & signed loopback Hosted Auth callback E2E in an isolated fictional workspace.
owner_json="$("$bin" init 'Console Owner Bindings E2E')"
owner_ws_id="$(field workspace_id <<<"$owner_json")"
owner_human_token="$(field human_token <<<"$owner_json")"
owner_agent_token="$(field agent_token <<<"$owner_json")"
unset owner_json

read -r owner_port mock_port < <(python3 -B - <<'PY'
import socket
s1 = socket.socket()
s2 = socket.socket()
s1.bind(("127.0.0.1", 0))
s2.bind(("127.0.0.1", 0))
print(s1.getsockname()[1], s2.getsockname()[1])
s1.close()
s2.close()
PY
)
owner_comet_url="http://127.0.0.1:${owner_port}"
mock_alias="env:UNIPILE_UI_TEST"
mock_api_key="fictional-loopback-api-key-$(python3 -B -c 'import secrets; print(secrets.token_hex(12))')"
mock_alias_webhook_secret="fictional-loopback-alias-secret-$(python3 -B -c 'import secrets; print(secrets.token_hex(16))')"
mock_hosted_auth_header="fictional-loopback-hosted-auth-$(python3 -B -c 'import secrets; print(secrets.token_hex(16))')"
owner_allowlist="$(python3 -B -c 'import json, sys; print(json.dumps({sys.argv[1]: [sys.argv[2]]}))' "$owner_ws_id" "$mock_alias")"

COMET_PORT="$owner_port" \
COMET_UNIPILE_SIMULATED_LOOPBACK=1 \
COMET_UNIPILE_WORKSPACE_ALLOWLIST="$owner_allowlist" \
UNIPILE_UI_TEST_API_KEY="$mock_api_key" \
UNIPILE_UI_TEST_DSN="http://127.0.0.1:${mock_port}" \
UNIPILE_UI_TEST_WEBHOOK_SECRET="$mock_alias_webhook_secret" \
COMET_UNIPILE_HOSTED_AUTH_ENABLED=1 \
COMET_UNIPILE_HOSTED_AUTH_NOTIFY_URL="${owner_comet_url}/webhooks/unipile/hosted-auth" \
COMET_UNIPILE_HOSTED_AUTH_ALIAS_SIGNATURE=1 \
COMET_UNIPILE_HOSTED_AUTH_AUTH="$mock_hosted_auth_header" \
  "$bin" serve >"$owner_server_log" 2>&1 &
server_pid=$!
wait_healthy "$owner_comet_url" "$owner_server_log"

echo "Running owner bindings & Hosted Auth callback browser E2E with Node ${node_version} and Chrome (${chrome_bin})"

owner_status=0
PATH="$run_path" \
CHROME_BIN="$chrome_bin" \
COMET_URL="$owner_comet_url" \
COMET_HUMAN="$owner_human_token" \
COMET_AGENT="$owner_agent_token" \
UNIPILE_MOCK_PORT="$mock_port" \
UNIPILE_UI_TEST_ALIAS="$mock_alias" \
UNIPILE_UI_TEST_API_KEY="$mock_api_key" \
UNIPILE_UI_TEST_WEBHOOK_SECRET="$mock_alias_webhook_secret" \
COMET_UNIPILE_HOSTED_AUTH_AUTH="$mock_hosted_auth_header" \
  node tests/console_owner_bindings_e2e.mjs 2>&1 | tee "$owner_e2e_log" || owner_status=$?

unset owner_human_token owner_agent_token mock_api_key mock_alias_webhook_secret mock_hosted_auth_header owner_allowlist
stop_server

if [[ "$owner_status" -ne 0 ]]; then
  echo "Owner bindings browser E2E failed (exit ${owner_status}). Recent server log:" >&2
  tail -n 60 "$owner_server_log" >&2 || true
  exit "$owner_status"
fi

# Fail closed if the expected owner-binding E2E success marker was not emitted.
if ! grep -Fq 'ALL OWNER BINDING BROWSER E2E CHECKS PASSED' "$owner_e2e_log"; then
  echo "Owner bindings browser E2E exited 0 without expected success marker ('ALL OWNER BINDING BROWSER E2E CHECKS PASSED')." >&2
  tail -n 60 "$owner_server_log" >&2 || true
  exit 1
fi

node tests/console_v2_live_test_e2e.mjs

CHROME_BIN="$chrome_bin" node tests/oversight_e2e.mjs

# Exercise the Rust signup endpoints and real browser against loopback mail.
COMET_SIGNUP=enabled COMET_BROWSER_TEST=1 CHROME_BIN="$chrome_bin" cargo test --locked login::tests::browser_enrollment -- --nocapture
