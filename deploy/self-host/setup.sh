#!/usr/bin/env bash
# Create a private .env with a generated database password. Never prints the secret.
set -euo pipefail
cd "$(dirname "$0")"
umask 077

if [[ -f .env ]]; then
  echo ".env already exists. Refusing to overwrite credentials." >&2
  exit 1
fi

if ! command -v python3 >/dev/null 2>&1; then
  echo "python3 is required to generate a local database password." >&2
  exit 1
fi

password="$(python3 -c 'import secrets; print(secrets.token_urlsafe(32))')"
cat > .env <<EOF
POSTGRES_USER=harksome
POSTGRES_DB=harksome
POSTGRES_PASSWORD=${password}
HARKSOME_PORT=4317
EOF
chmod 600 .env
echo "Wrote deploy/self-host/.env with a generated database password."
echo "Keep that file private. It is gitignored."
