# Self Host Providers (Intelligence)

This guide covers the optional Docker Compose overlay in `deploy/self-host/compose.providers.yaml` for the free, local-only AGPL-3.0 Self Host edition of Harksome.

The default Self Host stack (`deploy/self-host/compose.yaml`) is unchanged and keeps both the application and PostgreSQL on an `internal: true` Docker network with no outbound route. Layering `compose.providers.yaml` gives only the `harksome` container outbound HTTPS egress to reach your own AI and/or enrichment providers while keeping PostgreSQL isolated with no egress.

## Guarantees and limits

- **Operator-supplied server-side credentials only (`byok: true`)**: AI and enrichment run exclusively on credentials you place in the private, gitignored `deploy/self-host/.env`.
- **No cloud account and no hosted fallback**: Harksome never proxies requests through a hosted service and never falls back to a Harksome cloud account if your provider is unset or unreachable.
- **No charges by Harksome; provider costs still apply**: Harksome quotes and executes requests at `credits: 0` and `max_credits: 0` and never charges you. Your configured AI provider and enrichment infrastructure still bill you directly under your own accounts.
- **Controls off by default, no UI key inputs**: All workspace controls (`ai_enabled`, `enrichment_enabled`, `ai_agents`, `enrichment_agents`, `monthly_limit`) start disabled (`false` / `0`). No API keys or bearer tokens are entered in, stored from, or sent through the browser UI or MCP.
- **AI is advisory only; no outreach**: AI jobs produce advisory text only. This overlay does not enable mail, Resend, Unipile live send, prospect outreach, newsletters, Stripe, or Railway domain bindings.
- **30-day retention of answers**: AI job answers are retained locally for 30 days.

## Network isolation

| Service | Default `compose.yaml` | With `compose.providers.yaml` | Published ports |
| --- | --- | --- | --- |
| `postgres` | `internal` (`internal: true`) | `internal` (`internal: true`, no egress) | None |
| `harksome` | `internal` | `internal`, `providers` (outbound egress) | None |
| `loopback` | `service:harksome` | `service:harksome` | None |
| `gateway` | `internal`, `local` | `internal`, `local` | `127.0.0.1:${HARKSOME_PORT:-4317}:8080` |
| `init` (`bootstrap`) | `internal` | `internal` (no egress) | None |

`RAILWAY_PUBLIC_DOMAIN` and `PORT` remain unset. Only `gateway` publishes the console on host loopback (`127.0.0.1`).

## Configure credentials in `.env`

First complete the base Self Host setup in [docs/self-host.md](self-host.md) so `deploy/self-host/.env` exists with mode `600`. `deploy/self-host/.gitignore` already ignores `.env`. Do not commit `.env`, real domains, real credentials, or private config.

AI and enrichment are independent: configure AI only, enrichment only, or both.

| Variable | Provider | Requirement | Description |
| --- | --- | --- | --- |
| `HARKSOME_AI_API_KEY` | AI | Required (with `HARKSOME_AI_MODEL`) | Bearer API key for OpenAI-compatible chat completions |
| `HARKSOME_AI_MODEL` | AI | Required (with `HARKSOME_AI_API_KEY`) | Model identifier passed to chat completions |
| `HARKSOME_AI_BASE_URL` | AI | Optional | OpenAI-compatible API base URL; defaults to `https://api.openai.com/v1` when omitted or blank |
| `HARKSOME_ENRICH_URL` | Enrichment | Required (with `HARKSOME_ENRICH_KEY`) | HTTPS endpoint URL for your operator-owned enrichment adapter |
| `HARKSOME_ENRICH_KEY` | Enrichment | Required (with `HARKSOME_ENRICH_URL`) | Bearer token sent in `Authorization: Bearer <HARKSOME_ENRICH_KEY>` |

Both `HARKSOME_AI_API_KEY` and `HARKSOME_AI_MODEL` must be set for AI to become available (`ai_available: true`). Both `HARKSOME_ENRICH_URL` and `HARKSOME_ENRICH_KEY` must be set for enrichment to become available (`enrichment_available: true`).

Fictional example additions to `deploy/self-host/.env` (replace with your own private values; never commit real keys or domains):

```dotenv
# Optional AI provider (OpenAI-compatible chat completions)
HARKSOME_AI_API_KEY=replace-with-your-ai-key
HARKSOME_AI_MODEL=fictional-chat-model
# Leave commented out to default to https://api.openai.com/v1
# HARKSOME_AI_BASE_URL=https://ai.example.invalid/v1

# Optional operator-owned enrichment adapter (Bearer HTTPS POST)
HARKSOME_ENRICH_URL=https://enrich.example.invalid/v1/contact
HARKSOME_ENRICH_KEY=replace-with-your-enrich-key
```

## Bind the keys to one workspace

Only the workspace selected by the server operator may use these keys. From the repo root, print just the workspace identifier from the bootstrap file.

```sh
python3 -c 'import json; print(json.load(open(".local/self-host-init.json"))["workspace_id"])'
```

Add `HARKSOME_PROVIDER_SCOPE=<workspace_id>` to the private `deploy/self-host/.env`, replacing the placeholder with that identifier. For a workspace managed by an organization use `<workspace_id>:<organization_id>` instead. A transfer changes this scope. Empty or invalid scope disables all requests, including those from newly provisioned workspaces.

Set `HARKSOME_PROVIDER_LIMIT=100` to allow at most 100 attempted requests each UTC month. The default is 100. Use 1 through 10000. Invalid values disable requests. Owners must set a separate limit at or below the operator ceiling. The cap counts requests, not tokens or dollars. Configure spending limits at your provider too.

## Start with the overlay

From the repository root:

```sh
cd deploy/self-host
docker compose -f compose.yaml -f compose.providers.yaml up -d
```

If you have not bootstrapped a workspace yet, `./init.sh` still runs on the `internal` network with no outbound egress.

## Enable controls in the console

Starting the overlay only makes configured server-side providers available (`ai_available`, `enrichment_available`). All workspace controls start off so nothing calls a provider until a workspace owner explicitly opts in.

- **Intelligence** (opened from the **topbar** or **Settings**): inspect provider availability, `byok: true`, monthly quota and usage, job history, fit keywords, prospect rankings, and the signal feed. Workspace owners enable `ai_enabled`, `enrichment_enabled`, `ai_agents`, `enrichment_agents`, and set `monthly_limit` (`0..10000` shared provider requests per UTC month). No API key inputs are shown or sent through the UI.
- **Research & AI** (opened from **People** on a contact record): view the contact's enriched profile, signals, fit score and `why` reasons, watch state, and LinkedIn activity, and run contact-scoped enrichment, research, watch, or AI actions (`analyze`, `draft`).

## Operator-owned enrichment adapter

Self Host does not embed third-party enrichment vendor keys or route traffic through Harksome. Instead, you operate an HTTPS adapter at `HARKSOME_ENRICH_URL` that accepts Harksome's request payload, queries whatever data sources you are authorized to use, and returns normalized profile and signal data.

### Request

Harksome sends an HTTPS `POST` to `HARKSOME_ENRICH_URL` with:

- `Authorization: Bearer <HARKSOME_ENRICH_KEY>`
- `Content-Type: application/json`

Body shape: `{action, contact: {name, company, linkedin_url?}, include_linkedin}`.

Fictional request example:

```json
{
  "action": "enrich",
  "contact": {
    "name": "Avery North",
    "company": "Northwind Lantern Co.",
    "linkedin_url": "https://linkedin.example.invalid/in/avery-north"
  },
  "include_linkedin": true
}
```

- `action`: `"enrich"`, `"research"`, or `"watch"`.
- `contact.name`, `contact.company`: contact identifiers from the local workspace.
- `contact.linkedin_url`: included only when LinkedIn data is explicitly requested and a valid profile is available.
- `include_linkedin`: boolean indicating whether LinkedIn profile/activity lookup was requested.

### Response

Return HTTP `200` with `Content-Type: application/json` and shape `{profile: {...}, signals: [{kind, summary, url}]}`.

Fictional response example:

```json
{
  "profile": {
    "headline": "VP of Operations at Northwind Lantern Co.",
    "role": "VP of Operations",
    "company": "Northwind Lantern Co.",
    "location": "Northport, Example State",
    "about": "Oversees depot operations and industrial lighting supply chains.",
    "website": "https://northwind-lantern.example.invalid",
    "industry": "Industrial Equipment",
    "headcount": "120",
    "skills": [
      "Operations Management",
      "Supply Chain Reliability"
    ],
    "experience": [
      "VP of Operations, Northwind Lantern Co. (2023-present)",
      "Director of Logistics, Harbor Foundry Works (2019-2023)"
    ],
    "education": [
      "B.S. Industrial Engineering, Example State University"
    ],
    "posts": [
      {
        "text": "Shared our quarterly depot uptime checklist for field teams.",
        "url": "https://linkedin.example.invalid/posts/avery-north-001",
        "date": "2026-03-14"
      }
    ],
    "comments": [
      {
        "text": "Preventive maintenance audits cut unplanned downtime across three sites.",
        "url": "https://linkedin.example.invalid/posts/example-thread-002",
        "date": "2026-03-18"
      }
    ],
    "reactions": [
      {
        "text": "Regional warehouse reliability benchmark notes",
        "url": "https://linkedin.example.invalid/posts/example-thread-003",
        "date": "2026-03-20"
      }
    ]
  },
  "signals": [
    {
      "kind": "hiring",
      "summary": "Northwind Lantern Co. opened two regional depot manager positions.",
      "url": "https://northwind-lantern.example.invalid/careers/depot-manager"
    }
  ]
}
```

All `profile` fields are optional:

- String fields: `headline`, `role`, `company`, `location`, `about`, `website`, `industry`, `headcount`
- String list fields: `skills`, `experience`, `education`
- Activity list fields (`posts`, `comments`, `reactions`): arrays of `{text, url, date}`
- `signals`: array of `{kind, summary, url}`

## Command contract

Every write command requires a `request_id` (a fresh UUID per new intent, reused verbatim on retry so retries are idempotent).

### Settings and quota

- `credit_summary` (read) `{}` -> `{ai_available, enrichment_available, ai_enabled, enrichment_enabled, ai_agents, enrichment_agents, can_manage, monthly_limit, used, held, remaining, byok: true, history: [job]}`
  - `monthly_limit` is the shared cap of provider requests per UTC month across AI and enrichment.
  - `byok` is always `true` in Self Host.
- `credit_settings` (owner write) `{ai_enabled, enrichment_enabled, ai_agents, enrichment_agents, monthly_limit, request_id}`
  - `monthly_limit` accepts `0..10000`.
  - All controls start off (`false` / `0`).

### Intelligence, signals, fit, and history

- `intelligence_get` (read) `{contact_id}` -> `{profile: object, signals: [signal], jobs: [job], score: number|null, why: [string], watching: bool}`
- `prospect_list` (read) `{limit?}` -> `{items: [{contact_id, name, score, why: [string]}]}`
- `signal_feed` / `signal_list` (read) `{limit?, contact_id?, after?}` -> `{items: [signal]}`
- `fit_get` (read) `{}` -> `{keywords: string[], can_manage}`
- `fit_save` (owner write) `{keywords: string[], request_id}`
- `linkedin_activity` (read) `{contact_id, kind, limit?}` -> `{items: [{text, url, date}]}`
- `ai_list` (read) `{contact_id?, limit?}` -> `{items: [job]}`

### Quotes, runs, and cancellation

The owner console supports schedules. MCP clients can request individual runs only. Each preview lists the data fields shared with the provider, the total number of requests across the schedule and whether the total exceeds the remaining allowance. Harksome checks capacity before each request. A scheduled run without enough capacity waits until a later day.

- `ai_quote` (read) `{action: "analyze"|"draft"|"strategy"|"campaign"|"newsletter", objective, contact_id?, repeat_days?: 0|1|7, runs?: 1..30}` -> `{available, reason, quote_id, credits: 0, requests: 1, total_requests, data_fields, exceeds_remaining, remaining, runs, repeat_days}`
  - `contact_id` is required for `analyze` and `draft`.
- `intelligence_quote` (read) `{action: "enrich"|"research"|"watch", contact_id, include_linkedin?: bool, runs?: 1..30}` -> `{available, reason, quote_id, credits: 0, requests: 1, total_requests, data_fields, exceeds_remaining, remaining, runs, repeat_days}`
  - `watch` runs weekly only.
- `ai_run` (write) — same fields as `ai_quote` plus `quote_id`, `max_credits: 0`, and `request_id` -> `{id, status}`
- `intelligence_run` (write) — same fields as `intelligence_quote` plus `quote_id`, `max_credits: 0`, and `request_id` -> `{id, status}`
- `ai_cancel` (write) `{id, request_id}`
- `intelligence_stop` (write) `{id, request_id}`

### Object shapes

- **Signal**: `{id, contact_id, kind, summary, created_at, baseline: boolean, url}`
- **Job**: `{id, contact_id?, action, status: "queued"|"running"|"done"|"failed"|"cancelled", answer, reason, objective, created_at, remaining: number, next_at?}`
  - `remaining` is the count of remaining future scheduled runs.
  - `next_at` is optional and present for scheduled recurring runs.
  - Completed AI `answer` text is retained for 30 days.

## Privacy and data flows

- **Default stack (no overlay)**: no outbound provider traffic occurs. Both `harksome` and `postgres` stay on `internal: true`.
- **AI requests**: only sent when `HARKSOME_AI_API_KEY` and `HARKSOME_AI_MODEL` are configured, the overlay is active, `ai_enabled` is `true`, and a job executes. `harksome` sends the job objective and relevant local workspace context over HTTPS to `HARKSOME_AI_BASE_URL` (default `https://api.openai.com/v1`) using `Authorization: Bearer <HARKSOME_AI_API_KEY>`. Advisory answers are stored locally in PostgreSQL and retained for 30 days.
- **Enrichment requests**: only sent when `HARKSOME_ENRICH_URL` and `HARKSOME_ENRICH_KEY` are configured, the overlay is active, `enrichment_enabled` is `true`, and a job executes. `harksome` sends `{action, contact: {name, company, linkedin_url?}, include_linkedin}` over HTTPS to `HARKSOME_ENRICH_URL` using `Authorization: Bearer <HARKSOME_ENRICH_KEY>`. Returned `profile` and `signals` are stored locally in PostgreSQL.
- **Database and credential boundaries**:
  - `postgres` remains on `internal: true` with no internet egress and no published host port.
  - Provider credentials live only in `deploy/self-host/.env` and the `harksome` container environment; they are never sent to or accepted from the UI or MCP clients.
  - No workspace data, prompts, or credentials are sent to Harksome or any hosted Harksome service.
  - Agents can use AI or enrichment only if a workspace owner explicitly enables `ai_agents` or `enrichment_agents`.

## Update, rotate credentials, and disable

### Rotate keys, change model/endpoint, or disable one provider

1. Update `HARKSOME_AI_*` or `HARKSOME_ENRICH_*` in `deploy/self-host/.env` (keep file mode `600`). To disable only one provider while keeping the other active, remove or clear its required pair (`HARKSOME_AI_API_KEY` + `HARKSOME_AI_MODEL` for AI, or `HARKSOME_ENRICH_URL` + `HARKSOME_ENRICH_KEY` for enrichment).
2. Recreate the affected containers with the overlay:

```sh
cd deploy/self-host
docker compose -f compose.yaml -f compose.providers.yaml up -d
```

### Upgrade Harksome with the overlay active

Plain `./upgrade.sh` starts only `compose.yaml` (the offline default stack). When using the providers overlay, back up and rebuild with both Compose files:

```sh
cd deploy/self-host
./backup.sh
# update this checkout to the revision you intend to run
docker compose -f compose.yaml -f compose.providers.yaml build
docker compose -f compose.yaml -f compose.providers.yaml up -d
```

Confirm [http://127.0.0.1:4317/health](http://127.0.0.1:4317/health) reports `"database_ready": true`.

### Pause without removing the overlay

In **Intelligence** (topbar or Settings), turn off `ai_enabled`, `enrichment_enabled`, `ai_agents`, and `enrichment_agents` (or set `monthly_limit` to `0`), and stop or cancel recurring jobs with `ai_cancel` / `intelligence_stop`.

### Disable completely and return to offline mode

1. Turn off workspace controls in **Intelligence** and stop/cancel recurring jobs (`ai_cancel`, `intelligence_stop`).
2. Remove or comment out all `HARKSOME_AI_*` and `HARKSOME_ENRICH_*` lines in `deploy/self-host/.env`.
3. Tear down the overlay network (keeping the `harksome_pgdata` volume) and restart the default offline stack:

```sh
cd deploy/self-host
docker compose -f compose.yaml -f compose.providers.yaml down
docker compose up -d
```

Do not pass `-v` to `docker compose down` unless you intend to delete local database data. After restarting, `credit_summary` reports `ai_available: false` and `enrichment_available: false`, and both `harksome` and `postgres` are back on `internal` only with no outbound egress.

## Checks

```sh
python3 -B tests/providers_test.py -v
```

The checks run offline using only Python's standard library. They verify the overlay YAML, documentation contract and fictional JSON examples, secret/URL hygiene, and (when Docker Compose is installed) rendered Compose network isolation and environment propagation.
