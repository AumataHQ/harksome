#!/usr/bin/env bash
# Restore a pg_dump custom-format backup. Requires CONFIRM=yes.
set -euo pipefail
cd "$(dirname "$0")"
umask 077

if [[ "${CONFIRM:-}" != "yes" ]]; then
  echo "Refusing to restore. Re-run with CONFIRM=yes and a dump path." >&2
  exit 1
fi

dump="${1:-}"
if [[ -z "${dump}" || ! -f "${dump}" ]]; then
  echo "Usage: CONFIRM=yes ./restore.sh /path/to/backup.dump" >&2
  exit 1
fi

if [[ ! -f .env ]]; then
  echo "Run ./setup.sh first." >&2
  exit 1
fi

# Only use a trusted dump from this installation, with the same DB and user.
# Stage it before stopping the app. Never clean over a newer schema.
docker compose up -d --wait postgres
stage="hs_restore_$(date -u +%Y%m%d%H%M%S)_$$"
previous="hs_previous_${stage#hs_restore_}"
pg() { docker compose exec -T postgres sh -eu -c 'export PGUSER="$POSTGRES_USER"; exec "$@"' sh "$@"; }
target="$(docker compose exec -T postgres printenv POSTGRES_DB)"
if [[ ! "$target" =~ ^[a-zA-Z_][a-zA-Z0-9_]{0,62}$ || "$target" == postgres || "$target" == template* ]]; then
  echo "Expected a dedicated application database." >&2
  exit 1
fi
pg pg_restore --list < "$dump" >/dev/null
# Recreate the database-specific, unprivileged role from migration 0021.
# PostgreSQL archives store grants and policies, but omit cluster roles.
pg psql -X -q -v ON_ERROR_STOP=1 -d "$target" <<'SQL'
DO $$
DECLARE
  r text := 'comet_rls_' || substr(encode(sha256(convert_to(current_database() || '/public/' || current_user, 'UTF8')), 'hex'),1,24);
BEGIN
  IF NOT EXISTS(SELECT 1 FROM pg_roles WHERE rolname=r) THEN
    EXECUTE format('CREATE ROLE %I NOLOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOINHERIT NOREPLICATION NOBYPASSRLS',r);
  END IF;
  IF EXISTS(SELECT 1 FROM pg_roles WHERE rolname=r AND (rolsuper OR rolbypassrls OR rolcanlogin OR rolcreaterole OR rolcreatedb OR rolreplication)) THEN
    RAISE EXCEPTION 'Unexpected tenant role privileges';
  END IF;
END $$;
SQL
pg createdb -T template0 "$stage"
echo "Validating staged database $stage"
pg pg_restore --exit-on-error --single-transaction --no-owner -d "$stage" < "$dump"
pg psql -X -q -v ON_ERROR_STOP=1 -d "$stage" -v target="$target" <<'SQL'
SELECT 1 / (comet_tenant_role() = ('comet_rls_' || substr(encode(sha256(convert_to(:'target' || '/public/' || current_user, 'UTF8')), 'hex'),1,24)))::int;
SELECT 1 / (EXISTS (SELECT FROM pg_policies WHERE schemaname='public' AND comet_tenant_role() = ANY(roles)))::int;
BEGIN;
SELECT comet_enter_tenant_scope(gen_random_uuid()) IS NOT NULL;
ROLLBACK;
SQL
docker compose stop gateway loopback harksome >/dev/null
trap 'docker compose up -d harksome loopback gateway >/dev/null' EXIT
pg psql -X -q -v ON_ERROR_STOP=1 -d postgres -v target="$target" -v stage="$stage" -v previous="$previous" <<'SQL'
BEGIN;
ALTER DATABASE :"target" RENAME TO :"previous";
ALTER DATABASE :"stage" RENAME TO :"target";
COMMIT;
SQL
echo "Restored. Prior database retained as $previous. Check /health and workspace access after startup."
