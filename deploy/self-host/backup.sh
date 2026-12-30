#!/usr/bin/env bash
# Dump the self-host database to a private local file. Does not print credentials.
set -euo pipefail
cd "$(dirname "$0")"
umask 077

if [[ ! -f .env ]]; then
  echo "Run ./setup.sh first." >&2
  exit 1
fi

root="$(cd ../.. && pwd)"
outdir="${root}/.local"
mkdir -p "${outdir}"
chmod 700 "${outdir}"
stamp="$(date -u +%Y%m%dT%H%M%SZ)"
outfile="${1:-${outdir}/harksome-selfhost-${stamp}.dump}"

temporary="$(mktemp "${outfile}.tmp.XXXXXX")"
trap 'unlink "$temporary" 2>/dev/null || true' EXIT
docker compose exec -T postgres \
  sh -c 'pg_dump -U "$POSTGRES_USER" -d "$POSTGRES_DB" -Fc' > "$temporary"
docker compose exec -T postgres pg_restore --list < "$temporary" >/dev/null
mv "$temporary" "$outfile"
trap - EXIT
echo "Wrote database backup to ${outfile}"
