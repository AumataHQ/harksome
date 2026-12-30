#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
: "${DATABASE_URL:?Set DATABASE_URL to an empty disposable PostgreSQL test database}"
export COMET_PORT="${COMET_PORT:-4391}" COMET_URL="http://127.0.0.1:${COMET_PORT:-4391}"
unset COMET_PROSPECT_OUTREACH COMET_AUTONOMOUS_OUTREACH COMET_NEWSLETTER_BROADCASTS
unset COMET_NEWSLETTER_WORKSPACE COMET_NEWSLETTER_TEST_RECIPIENT COMET_PUBLIC_URL
for _env_var in "${!COMET_RESEND_@}" "${!RESEND_@}"; do
  unset "$_env_var"
done
unset _env_var
unset RAILWAY_PUBLIC_DOMAIN COMET_HOST
export COMET_SEED=0
bin="${CARGO_TARGET_DIR:-target}/debug/comet"
cargo build --locked
first="$("$bin" init 'Integration A')"
second="$("$bin" init 'Integration B')"
field() { python3 -c 'import json,sys; print(json.load(sys.stdin)[sys.argv[1]])' "$1"; }
COMET_HUMAN=$(field human_token <<<"$first")
COMET_AGENT=$(field agent_token <<<"$first")
COMET_OTHER_HUMAN=$(field human_token <<<"$second")
COMET_OTHER_AGENT=$(field agent_token <<<"$second")
COMET_SECOND_AGENT=$("$bin" agent "$(field workspace_id <<<"$first")" 'Second client' | field agent_token)
export COMET_SECOND_AGENT
export COMET_HUMAN COMET_AGENT COMET_OTHER_HUMAN COMET_OTHER_AGENT
"$bin" serve &
pid=$!
trap 'kill "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true' EXIT
for i in {1..100}; do
  kill -0 "$pid"
  if curl -fs "$COMET_URL/health" >/dev/null; then break; fi
  sleep 0.1
done
python3 -B tests/test_watch.py -v
python3 -B tests/integration.py -v
python3 -B tests/records.py -v
python3 -B tests/lifecycle.py -v
python3 -B tests/mcp_parity.py -v
python3 -B tests/inbound.py -v
python3 -B tests/unipile.py -v
python3 -B tests/console.py -v
# The delivery test starts and kills its own servers.
kill "$pid"
wait "$pid"
COMET_BIN="$bin" python3 -B tests/delivery.py -v
COMET_BIN="$bin" python3 -B tests/unipile_import.py

# Independent simulation check of the owner and MCP surfaces. Prospect routes stay off.
COMET_AUTONOMOUS_OUTREACH=enabled "$bin" serve &
pid=$!
for _ in {1..100}; do
  kill -0 "$pid"
  if curl -fs "$COMET_URL/health" >/dev/null; then break; fi
  sleep 0.1
done
python3 -B tests/autonomy.py -v
