#!/usr/bin/env bash
# Repeatable black-box E2E runner for Comet using disposable PostgreSQL 18 and the Rust binary.
# Compatible with Linux and macOS (Bash 3.2+, BSD/GNU mktemp, Homebrew/Postgres.app PostgreSQL 18).
# Keeps real outreach OFF, binds loopback only, and uses exclusively fictional data.
set -euo pipefail
umask 077

SCRIPT_REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TARGET_REPO_ROOT="$SCRIPT_REPO_ROOT"
unset COMET_PROSPECT_OUTREACH COMET_AUTONOMOUS_OUTREACH COMET_NEWSLETTER_BROADCASTS
unset COMET_NEWSLETTER_WORKSPACE COMET_NEWSLETTER_TEST_RECIPIENT COMET_PUBLIC_URL
for _env_var in "${!COMET_RESEND_@}" "${!RESEND_@}"; do
  unset "$_env_var"
done
unset _env_var
unset RAILWAY_PUBLIC_DOMAIN COMET_HOST PORT COMET_UNIPILE_LIVE_DELIVERY COMET_UNIPILE_WORKSPACE_ALLOWLIST
unset COMET_UNIPILE_WEBHOOK_ENABLED COMET_UNIPILE_WEBHOOK_SECRET COMET_UNIPILE_WEBHOOK_AUTH

MODE="auto"
PROFILE="debug"
WITH_REPO_CHECKS=0
JSON_OUT=""
RUST_IMAGE="${COMET_E2E_RUST_IMAGE:-rust:1.95.0-bookworm}"
PG_IMAGE="${COMET_E2E_PG_IMAGE:-postgres:18}"
PYTHON_BIN="${COMET_PYTHON:-python3}"
HARNESS_ARGS=()
EXPECT_CONSOLE=0
EXPECT_PROVIDER=0

# Top-level state for EXIT traps so `set -u` never sees out-of-scope locals after a function returns.
CLEANUP_PG_NAME=""
CLEANUP_TMP_DIR=""
CLEANUP_PG_DIR=""
CLEANUP_PG_CONTAINER=""
PG_BIN_DIR=""

cleanup_all() {
  if [[ -n "$CLEANUP_PG_NAME" ]]; then
    docker rm -f "$CLEANUP_PG_NAME" >/dev/null 2>&1 || true
  fi
  if [[ -n "$CLEANUP_TMP_DIR" && -d "$CLEANUP_TMP_DIR" ]]; then
    rm -rf "$CLEANUP_TMP_DIR" >/dev/null 2>&1 || true
  fi
  if [[ -n "$CLEANUP_PG_DIR" ]]; then
    local pg_ctl_cmd="pg_ctl"
    if [[ -n "$PG_BIN_DIR" && -x "$PG_BIN_DIR/pg_ctl" ]]; then
      pg_ctl_cmd="$PG_BIN_DIR/pg_ctl"
    fi
    if command -v "$pg_ctl_cmd" >/dev/null 2>&1 && [[ -d "$CLEANUP_PG_DIR/data" ]]; then
      "$pg_ctl_cmd" -D "$CLEANUP_PG_DIR/data" -m immediate stop >/dev/null 2>&1 || true
    fi
    rm -rf "$CLEANUP_PG_DIR" >/dev/null 2>&1 || true
  fi
  if [[ -n "$CLEANUP_PG_CONTAINER" ]]; then
    docker rm -f "$CLEANUP_PG_CONTAINER" >/dev/null 2>&1 || true
  fi
}
trap cleanup_all EXIT

tmp_root() {
  local base="${TMPDIR:-/tmp}"
  printf '%s' "${base%/}"
}

usage() {
  cat <<'EOF'
Usage: scripts/comet-e2e.sh [options]

Options:
  --release               Build and exercise the release binary (`cargo build --release --locked`)
  --debug                 Build and exercise the debug binary (default)
  --native                Force native host Rust + disposable local PostgreSQL
  --docker                Force Docker mode (rust:1.95.0-bookworm + disposable postgres:18)
  --repo-root PATH        Target checkout to build and test (default: this repository root)
  --with-repo-checks      Also run fmt, clippy, cargo test, node --check, and scripts/test.sh
  --json-out PATH         Write machine-readable JSON verification report to PATH
  --skip-slow-delivery    Mark tests/delivery.py PENDING instead of running it (fails with --expect-worker)
  --expect-worker         Fail if delivery worker worker scenarios (including tests/delivery.py) are PENDING
  --expect-worker-health  Fail if /health does not explicitly return JSON worker_healthy=true
  --expect-replies        Fail if integration webhook/reply-ingestion scenarios (tests/inbound.py) are PENDING
  --expect-provider       Fail if integration Unipile sandbox checks (src/unipile_test.rs) are PENDING
  --expect-console        Fail if integration console API & headless Chrome E2E (tests/console_e2e.mjs) are PENDING
  --expect-all-local      Fail if any local convergence gate (worker, replies, provider, console) is PENDING
  -h, --help              Show this help text

Environment:
  COMET_BIN               Optional pre-built comet binary path (skips cargo build in native mode)
  DATABASE_URL            Optional disposable loopback PostgreSQL URL (native mode only)
  COMET_PYTHON            Optional Python 3.10+ executable (default: python3)
  COMET_CHROME_BIN        Optional Chrome/Chromium executable for integration tests/console_e2e.mjs
  COMET_SHOTS_DIR         Optional screenshot directory forwarded to tests/console_e2e.mjs
  COMET_E2E_RUST_IMAGE    Docker Rust image (default: rust:1.95.0-bookworm)
  COMET_E2E_PG_IMAGE      Docker PostgreSQL image (default: postgres:18)
EOF
}

check_python3() {
  if ! command -v "$PYTHON_BIN" >/dev/null 2>&1; then
    echo "Python 3.10+ is required (set COMET_PYTHON if installed under another name)." >&2
    exit 1
  fi
  if ! "$PYTHON_BIN" -c 'import sys; raise SystemExit(0 if sys.version_info >= (3, 10) else 1)'; then
    local ver
    ver="$("$PYTHON_BIN" --version 2>&1 || true)"
    echo "Python 3.10+ is required; found ${ver} (${PYTHON_BIN}). Set COMET_PYTHON to a Python 3.10+ binary." >&2
    exit 1
  fi
}

check_rust_toolchain() {
  if ! command -v cargo >/dev/null 2>&1 || ! command -v rustc >/dev/null 2>&1; then
    echo "Rust 1.95+ (cargo and rustc) is required for native builds, or pass --docker / COMET_BIN." >&2
    exit 1
  fi
  local ver
  ver="$(rustc --version 2>&1 || true)"
  if ! "$PYTHON_BIN" -c '
import re, sys
m = re.search(r"rustc\s+(\d+)\.(\d+)", sys.argv[1])
if not m:
    raise SystemExit(1)
major, minor = int(m.group(1)), int(m.group(2))
raise SystemExit(0 if (major, minor) >= (1, 95) else 1)
' "$ver"; then
    echo "Rust 1.95+ is required by Cargo.toml; found: ${ver}. Install Rust 1.95+ or use --docker." >&2
    exit 1
  fi
}

check_docker_daemon() {
  if ! command -v docker >/dev/null 2>&1; then
    echo "docker is required for Docker mode or containerized PostgreSQL." >&2
    exit 1
  fi
  if ! docker info >/dev/null 2>&1; then
    echo "Docker daemon is not running or not accessible. Start Docker or use --native with local PostgreSQL 18." >&2
    exit 1
  fi
}

find_local_pg_bin() {
  local dir
  for dir in \
    "" \
    "/opt/homebrew/opt/postgresql@18/bin" \
    "/usr/local/opt/postgresql@18/bin" \
    "/Applications/Postgres.app/Contents/Versions/18/bin"; do
    local initdb_cmd="initdb"
    local pg_ctl_cmd="pg_ctl"
    local createdb_cmd="createdb"
    if [[ -n "$dir" ]]; then
      initdb_cmd="$dir/initdb"
      pg_ctl_cmd="$dir/pg_ctl"
      createdb_cmd="$dir/createdb"
    fi
    if command -v "$initdb_cmd" >/dev/null 2>&1 \
      && command -v "$pg_ctl_cmd" >/dev/null 2>&1 \
      && command -v "$createdb_cmd" >/dev/null 2>&1; then
      PG_BIN_DIR="$dir"
      return 0
    fi
  done
  return 1
}

check_chrome_and_node_for_console() {
  local missing=()
  if ! command -v node >/dev/null 2>&1; then
    missing+=("node 22+ (24 recommended)")
  elif ! "$PYTHON_BIN" -c '
import re, subprocess, sys
out = subprocess.check_output(["node", "--version"], text=True).strip()
m = re.match(r"^v?(\d+)", out)
raise SystemExit(0 if m and int(m.group(1)) >= 22 else 1)
'; then
    missing+=("node 22+ (found $(node --version 2>&1 || true))")
  fi

  local found_chrome=""
  if [[ -n "${COMET_CHROME_BIN:-}" && -x "${COMET_CHROME_BIN:-}" ]]; then
    found_chrome="$COMET_CHROME_BIN"
  else
    local cand
    for cand in google-chrome google-chrome-stable chromium chromium-browser; do
      if command -v "$cand" >/dev/null 2>&1; then
        found_chrome="$(command -v "$cand")"
        break
      fi
    done
    if [[ -z "$found_chrome" ]]; then
      for cand in \
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" \
        "/Applications/Chromium.app/Contents/MacOS/Chromium"; do
        if [[ -x "$cand" ]]; then
          found_chrome="$cand"
          break
        fi
      done
    fi
  fi
  if [[ -z "$found_chrome" ]]; then
    missing+=("Chrome/Chromium (set COMET_CHROME_BIN if installed elsewhere)")
  fi

  if [[ ${#missing[@]} -gt 0 ]]; then
    echo "Console browser gate (--expect-console / --expect-all-local) missing dependencies: ${missing[*]}" >&2
    exit 1
  fi
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --release) PROFILE="release"; shift ;;
    --debug) PROFILE="debug"; shift ;;
    --native) MODE="native"; shift ;;
    --docker) MODE="docker"; shift ;;
    --repo-root)
      [[ $# -ge 2 ]] || { echo "Missing value for --repo-root" >&2; exit 2; }
      TARGET_REPO_ROOT="$(cd "$2" && pwd)"
      shift 2
      ;;
    --with-repo-checks) WITH_REPO_CHECKS=1; shift ;;
    --json-out)
      [[ $# -ge 2 ]] || { echo "Missing value for --json-out" >&2; exit 2; }
      JSON_OUT="$2"
      shift 2
      ;;
    --skip-slow-delivery)
      HARNESS_ARGS+=("$1")
      shift
      ;;
    --expect-worker|--expect-worker-health|--expect-replies)
      HARNESS_ARGS+=("$1")
      shift
      ;;
    --expect-provider)
      EXPECT_PROVIDER=1
      HARNESS_ARGS+=("$1")
      shift
      ;;
    --expect-console)
      EXPECT_CONSOLE=1
      HARNESS_ARGS+=("$1")
      shift
      ;;
    --expect-all-local)
      EXPECT_CONSOLE=1
      EXPECT_PROVIDER=1
      HARNESS_ARGS+=("$1")
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

if [[ "$MODE" == "auto" ]]; then
  if [[ -n "${COMET_BIN:-}" && -x "${COMET_BIN:-}" && "$WITH_REPO_CHECKS" -eq 0 && "$EXPECT_PROVIDER" -eq 0 ]]; then
    MODE="native"
  elif command -v cargo >/dev/null 2>&1; then
    MODE="native"
  elif command -v docker >/dev/null 2>&1; then
    MODE="docker"
  else
    echo "Neither native cargo nor docker was found in PATH." >&2
    exit 1
  fi
fi

run_docker() {
  check_docker_daemon
  if [[ "$EXPECT_CONSOLE" -eq 1 && -f "$TARGET_REPO_ROOT/tests/console_e2e.mjs" ]]; then
    echo "Docker image ${RUST_IMAGE} does not include Node 22+ and headless Chrome required by --expect-console / --expect-all-local." >&2
    echo "Run natively on a host with Rust 1.95+, PostgreSQL 18 (or Docker PG), Node 22+, and Chrome/Chromium," >&2
    echo "or build the Linux binary in Docker and invoke: COMET_BIN=<path> scripts/comet-e2e.sh --native --expect-console" >&2
    exit 1
  fi

  local run_id="comet-e2e-$$-$(date +%s)"
  CLEANUP_PG_NAME="${run_id}-pg"

  if [[ "$WITH_REPO_CHECKS" -eq 1 ]] && command -v node >/dev/null 2>&1; then
    node --check "$TARGET_REPO_ROOT/web/app.js"
  fi

  docker run -d --rm --name "$CLEANUP_PG_NAME" \
    -e POSTGRES_DB=comet_e2e \
    -e POSTGRES_PASSWORD=disposable_e2e \
    "$PG_IMAGE" >/dev/null

  local pg_ready=0
  local tries=0
  while [[ $tries -lt 60 ]]; do
    if docker exec -e PGPASSWORD=disposable_e2e "$CLEANUP_PG_NAME" \
      psql -h 127.0.0.1 -p 5432 -U postgres -d comet_e2e -tAc 'SELECT 1' >/dev/null 2>&1; then
      pg_ready=1
      break
    fi
    sleep 0.5
    tries=$((tries + 1))
  done
  if [[ "$pg_ready" -ne 1 ]]; then
    echo "Disposable PostgreSQL container failed TCP readiness check" >&2
    docker logs "$CLEANUP_PG_NAME" >&2 || true
    exit 1
  fi

  local docker_extra_args=()
  local container_harness_args=()
  if [[ ${#HARNESS_ARGS[@]} -gt 0 ]]; then
    container_harness_args=("${HARNESS_ARGS[@]}")
  fi
  if [[ -n "$JSON_OUT" ]]; then
    CLEANUP_TMP_DIR="$(mktemp -d "$(tmp_root)/comet-e2e-out.XXXXXX")"
    : > "$CLEANUP_TMP_DIR/report.json"
    docker_extra_args+=(-v "${CLEANUP_TMP_DIR}/report.json:/tmp/comet-e2e-report.json")
    container_harness_args+=(--json-out /tmp/comet-e2e-report.json)
  fi
  if [[ "$TARGET_REPO_ROOT" != "$SCRIPT_REPO_ROOT" ]]; then
    docker_extra_args+=(-v "${SCRIPT_REPO_ROOT}/tests/comet_e2e.py:/tmp/comet_e2e.py:ro")
    docker_extra_args+=(-v "${SCRIPT_REPO_ROOT}/tests/comet_e2e_test.py:/tmp/comet_e2e_test.py:ro")
  fi

  if [[ "$WITH_REPO_CHECKS" -eq 1 ]]; then
    docker exec "$CLEANUP_PG_NAME" createdb -U postgres comet_test
  fi

  # Share the disposable PostgreSQL container's loopback network namespace so no extra
  # Docker bridge subnet is allocated and PostgreSQL is reachable only at 127.0.0.1:5432.
  local status=0
  docker run --rm --network "container:${CLEANUP_PG_NAME}" \
    -v "${TARGET_REPO_ROOT}:/work:ro" \
    ${docker_extra_args[@]+"${docker_extra_args[@]}"} \
    -w /work \
    -e DATABASE_URL="postgres://postgres:disposable_e2e@127.0.0.1:5432/comet_e2e" \
    -e REPO_TEST_DATABASE_URL="postgres://postgres:disposable_e2e@127.0.0.1:5432/comet_test" \
    -e CARGO_TARGET_DIR=/tmp/comet-target \
    -e CARGO_PROFILE_DEV_DEBUG=0 \
    -e E2E_PROFILE="$PROFILE" \
    -e E2E_REPO_CHECKS="$WITH_REPO_CHECKS" \
    "$RUST_IMAGE" \
    bash -euo pipefail -c '
      # tests/delivery.py checks the simulated provider receipt before a forced restart.
      if ! command -v psql >/dev/null; then
        apt-get update -qq
        DEBIAN_FRONTEND=noninteractive apt-get install -yqq --no-install-recommends postgresql-client
      fi
      if [[ "$E2E_REPO_CHECKS" == "1" ]]; then
        rustup component add rustfmt clippy >/dev/null 2>&1
        cargo fmt --check
        cargo clippy --locked --all-targets -- -D warnings
        DATABASE_URL="$REPO_TEST_DATABASE_URL" cargo test --locked
        DATABASE_URL="$REPO_TEST_DATABASE_URL" bash scripts/test.sh
      fi
      if [[ "$E2E_PROFILE" == "release" ]]; then
        cargo build --release --locked --jobs 4
        bin="/tmp/comet-target/release/comet"
      else
        cargo build --locked --jobs 4
        bin="/tmp/comet-target/debug/comet"
      fi
      harness="/work/tests/comet_e2e.py"
      guard="/work/tests/comet_e2e_test.py"
      if [[ -f /tmp/comet_e2e.py ]]; then
        harness="/tmp/comet_e2e.py"
        guard="/tmp/comet_e2e_test.py"
      fi
      python3 -B "$guard" -v
      python3 -B "$harness" --repo-root /work --binary "$bin" --database-url "$DATABASE_URL" "$@"
    ' -- ${container_harness_args[@]+"${container_harness_args[@]}"} || status=$?

  if [[ -n "$JSON_OUT" && -n "$CLEANUP_TMP_DIR" && -s "$CLEANUP_TMP_DIR/report.json" ]]; then
    mkdir -p "$(dirname "$JSON_OUT")"
    cp "$CLEANUP_TMP_DIR/report.json" "$JSON_OUT"
  fi
  return "$status"
}

run_native() {
  check_python3
  if [[ -z "${COMET_BIN:-}" || "$WITH_REPO_CHECKS" -eq 1 || "$EXPECT_PROVIDER" -eq 1 ]]; then
    check_rust_toolchain
  fi
  if [[ "$EXPECT_CONSOLE" -eq 1 && -f "$TARGET_REPO_ROOT/tests/console_e2e.mjs" ]]; then
    check_chrome_and_node_for_console
  fi

  local db_url="${DATABASE_URL:-}"
  local repo_db_url="${DATABASE_URL:-}"

  if [[ -z "$db_url" ]]; then
    if [[ "$(id -u)" -ne 0 ]] && find_local_pg_bin; then
      local initdb_cmd="initdb"
      local pg_ctl_cmd="pg_ctl"
      local createdb_cmd="createdb"
      if [[ -n "$PG_BIN_DIR" ]]; then
        initdb_cmd="$PG_BIN_DIR/initdb"
        pg_ctl_cmd="$PG_BIN_DIR/pg_ctl"
        createdb_cmd="$PG_BIN_DIR/createdb"
      fi
      CLEANUP_PG_DIR="$(mktemp -d "$(tmp_root)/comet-e2e-pg.XXXXXX")"
      mkdir -p "$CLEANUP_PG_DIR/sock"
      "$initdb_cmd" -D "$CLEANUP_PG_DIR/data" -U comet_e2e --auth=trust --no-sync >/dev/null 2>&1
      "$pg_ctl_cmd" -D "$CLEANUP_PG_DIR/data" -l "$CLEANUP_PG_DIR/postgres.log" \
        -o "-k $CLEANUP_PG_DIR/sock -h ''" start >/dev/null
      "$createdb_cmd" -h "$CLEANUP_PG_DIR/sock" -U comet_e2e comet_e2e
      db_url="postgresql://comet_e2e@/comet_e2e?host=${CLEANUP_PG_DIR}/sock"
      if [[ "$WITH_REPO_CHECKS" -eq 1 ]]; then
        "$createdb_cmd" -h "$CLEANUP_PG_DIR/sock" -U comet_e2e comet_test
        repo_db_url="postgresql://comet_e2e@/comet_test?host=${CLEANUP_PG_DIR}/sock"
      fi
    elif command -v docker >/dev/null 2>&1; then
      check_docker_daemon
      CLEANUP_PG_CONTAINER="comet-e2e-pg-$$-$(date +%s)"
      docker run -d --rm --name "$CLEANUP_PG_CONTAINER" \
        -p 127.0.0.1::5432 \
        -e POSTGRES_DB=comet_e2e \
        -e POSTGRES_PASSWORD=disposable_e2e \
        "$PG_IMAGE" >/dev/null
      local pg_ready=0
      local tries=0
      while [[ $tries -lt 60 ]]; do
        if docker exec -e PGPASSWORD=disposable_e2e "$CLEANUP_PG_CONTAINER" \
          psql -h 127.0.0.1 -p 5432 -U postgres -d comet_e2e -tAc 'SELECT 1' >/dev/null 2>&1; then
          pg_ready=1
          break
        fi
        sleep 0.5
        tries=$((tries + 1))
      done
      if [[ "$pg_ready" -ne 1 ]]; then
        echo "Disposable PostgreSQL container failed TCP readiness check" >&2
        docker logs "$CLEANUP_PG_CONTAINER" >&2 || true
        exit 1
      fi
      local mapped_port
      mapped_port="$(docker port "$CLEANUP_PG_CONTAINER" 5432/tcp | awk -F: '/127\.0\.0\.1/ {print $NF; exit}')"
      db_url="postgres://postgres:disposable_e2e@127.0.0.1:${mapped_port}/comet_e2e"
      if [[ "$WITH_REPO_CHECKS" -eq 1 ]]; then
        docker exec "$CLEANUP_PG_CONTAINER" createdb -U postgres comet_test
        repo_db_url="postgres://postgres:disposable_e2e@127.0.0.1:${mapped_port}/comet_test"
      fi
    else
      echo "Set DATABASE_URL to a disposable local PostgreSQL 18 database, or install PostgreSQL 18 (e.g. Homebrew postgresql@18) or Docker." >&2
      exit 1
    fi
  fi

  cd "$TARGET_REPO_ROOT"
  if [[ "$WITH_REPO_CHECKS" -eq 1 ]]; then
    cargo fmt --check
    cargo clippy --locked --all-targets -- -D warnings
    DATABASE_URL="$repo_db_url" cargo test --locked
    if command -v node >/dev/null 2>&1; then
      node --check web/app.js
    fi
    DATABASE_URL="$repo_db_url" bash scripts/test.sh
  fi

  local bin="${COMET_BIN:-}"
  if [[ -z "$bin" ]]; then
    local target_dir="${CARGO_TARGET_DIR:-$TARGET_REPO_ROOT/target}"
    if [[ "$PROFILE" == "release" ]]; then
      cargo build --release --locked
      bin="${target_dir}/release/comet"
    else
      cargo build --locked
      bin="${target_dir}/debug/comet"
    fi
  fi

  local native_harness_args=()
  if [[ ${#HARNESS_ARGS[@]} -gt 0 ]]; then
    native_harness_args=("${HARNESS_ARGS[@]}")
  fi
  if [[ -n "$JSON_OUT" ]]; then
    native_harness_args+=(--json-out "$JSON_OUT")
  fi
  local harness="$SCRIPT_REPO_ROOT/tests/comet_e2e.py"
  local guard="$SCRIPT_REPO_ROOT/tests/comet_e2e_test.py"
  "$PYTHON_BIN" -B "$guard" -v
  "$PYTHON_BIN" -B "$harness" --repo-root "$TARGET_REPO_ROOT" --binary "$bin" --database-url "$db_url" \
    ${native_harness_args[@]+"${native_harness_args[@]}"}
}

case "$MODE" in
  docker) run_docker ;;
  native) run_native ;;
  *) echo "Invalid mode: $MODE" >&2; exit 2 ;;
esac
