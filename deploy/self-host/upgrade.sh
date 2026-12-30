#!/usr/bin/env bash
# Rebuild from the current checkout and restart. Take a backup first.
set -euo pipefail
cd "$(dirname "$0")"

if [[ ! -f .env ]]; then
  echo "Run ./setup.sh first." >&2
  exit 1
fi

echo "Rebuilding Harksome from the repository root Dockerfile."
docker compose build
docker compose up -d
echo "Upgrade restart requested. Migrations apply when the server starts."
echo "Confirm http://127.0.0.1:${HARKSOME_PORT:-4317}/health"
