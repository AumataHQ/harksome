#!/usr/bin/env bash
# Bootstrap one workspace with the existing comet CLI in a separate container.
# Writes credentials to a private file and does not print tokens.
set -euo pipefail
cd "$(dirname "$0")"
umask 077

if [[ ! -f .env ]]; then
  echo "Run ./setup.sh first." >&2
  exit 1
fi

root="$(cd ../.. && pwd)"
outdir="${root}/.local"
outfile="${outdir}/self-host-init.json"
mkdir -p "${outdir}"
chmod 700 "${outdir}"

if [[ -f "${outfile}" ]]; then
  echo "${outfile} already exists. Refusing to overwrite credentials." >&2
  exit 1
fi

port="$(awk -F= '/^HARKSOME_PORT=/{print $2}' .env)"
port="${HARKSOME_PORT:-${port:-4317}}"
workspace="${1:-Local workspace}"
run_env=()
if [[ "${COMET_SEED:-}" == "1" ]]; then
  run_env=(-e COMET_SEED=1)
fi

docker compose --profile bootstrap run --rm -T \
  ${run_env[@]+"${run_env[@]}"} \
  init /usr/local/bin/comet init "${workspace}" > "${outfile}.tmp"
python3 -c 'import json,sys; data=json.load(open(sys.argv[1]));
assert data.get("human_token") and data.get("agent_token") and data.get("workspace_id")' \
  "${outfile}.tmp"
mv "${outfile}.tmp" "${outfile}"
chmod 600 "${outfile}"
echo "Saved one-time workspace credentials to ${outfile}"
echo "Open http://127.0.0.1:${port}/ and paste human_token from that file."
echo "Give an external client only agent_token. Do not commit or mail the file."
