# External Agent Watcher (`scripts/watch.py`)

`scripts/watch.py` wakes one external Codex agent when new Harksome workspace events or its own due reminders arrive. It runs **outside Harksome**, consumes no model capacity while idle, never hosts agents or models inside Harksome, and launches only the fixed sibling [`scripts/codex.sh`](../scripts/codex.sh) client.

**Compatibility:** Existing Comet service URLs, `mcp_servers.comet`, and `COMET_*` client variables (`COMET_HOST`, `COMET_PORT`, `COMET_AGENT`) remain unchanged.

**Simulation by default.** Without `--restricted-live`, the watcher refuses any workspace whose `identity` reports `external_delivery: true` or a non-simulation transport.

## Campaign listener

Use `--require-grant` for an unattended email campaign. Pair it with `--restricted-live`, `--expect-workspace` and `--expect-agent` on a live workspace. The listener stays idle until the current identity can write, both outreach switches are enabled and the agent has a usable email grant. Campaign accepts single-campaign grants only while the campaign is active and the sender is enabled. Autonomous also accepts standing grants. Review and blocked agents stay idle. While paused, the listener preserves the cursor and makes no model call. Only the server can authorize delivery.

Use a timer with `--once` and persistent state for one poll per activation. Keep the objective specific to the approved channel and goals. Never give the listener a workspace owner token.

## Trust boundary and permissions

- **External execution only.** Harksome serves facts, permissions, event cursors, durable reminders, and the approved-plan delivery worker. The watcher and Codex CLI run on a separate host or remote job runner with no database, owner, or provider credentials.
- **No arbitrary command execution.** `scripts/watch.py` has no `--command`, `--exec`, or `--shell` option and refuses to launch anything other than the verified sibling `scripts/codex.sh` (`codex exec --ignore-user-config --ephemeral --skip-git-repo-check --sandbox read-only -c 'features.shell_tool=false'`).
- **Cannot override server permissions.** Passing `--restricted-live` only opts the watcher into polling a workspace that Harksome already reports as `transport: "restricted"`. Server-side `can_write`, `can_publish`, `send_mode`, route allowlists (`COMET_UNIPILE_TEST_ROUTES`), and owner plan approvals remain enforced exclusively by Harksome.
- **No credential or model sharing.** Each watcher serves exactly one `(workspace_id, agent_id)` identity using its own `COMET_AGENT` bearer token. In `--restricted-live` mode, the watcher refuses to start if Harksome server, owner, database, deployment, provider, or other-agent credentials exist in its environment, and refuses services reporting hosted-model or credential sharing. `scripts/codex.sh` receives a strict allowlist of runtime and Codex environment variables only.
- **No message text injection.** Only validated integer event IDs, closed event category labels, validated reminder IDs, the verified transport mode, and the operator's static objective are passed on the command line to `scripts/codex.sh`. Raw message bodies, subjects, invite notes, bounce reasons, actor display names, unknown event kinds, and reminder reasons are never interpolated into the prompt. Codex fetches authoritative context over MCP and treats all retrieved text as untrusted data.

## Usage

### Default simulation mode

Keep prospect outreach off during development and testing. Point `COMET_PORT` (local loopback) or `COMET_HOST` (bare HTTPS hostname, no scheme or path) at a simulation workspace and export that agent's bearer token only:

```sh
export COMET_HOST=comet.example.invalid
export COMET_AGENT='<single-agent-token>'

python3 -B scripts/watch.py \
  --interval 60 \
  --max-runs 5 \
  --state .local/runner \
  'Review new workspace events and due reminders. Decide whether any action is useful.'
```

### Explicit opt-in for verified restricted-live workspaces

To run against a workspace with server-verified restricted delivery (`identity.transport == "restricted"` and `identity.external_delivery == true`), pass `--restricted-live` together with the exact expected workspace and agent UUIDs. All examples below use fictional identifiers only:

```sh
export COMET_HOST=comet.example.invalid
export COMET_AGENT='<single-agent-token>'

python3 -B scripts/watch.py \
  --once \
  --restricted-live \
  --expect-workspace 11111111-1111-4111-8111-111111111111 \
  --expect-agent 33333333-3333-4333-8333-333333333333 \
  --state /var/lib/comet-watcher/agent-a \
  'Triage replies, bounces, opt-outs, invites, and due reminders within server permissions.'
```

Before polling and on every subsequent poll cycle, the watcher verifies:

1. `COMET_AGENT` is a valid single-agent token and is not shared with `OPENAI_API_KEY`, `CODEX_API_KEY`, or the objective string.
2. No Harksome server, owner, database, provider, or multi-agent credentials (`COMET_HUMAN`, `COMET_OTHER_*`, `DATABASE_URL`, `PGPASSWORD`, `RAILWAY_*`, `UNIPILE_*`, `COMET_UNIPILE_*`, `COMET_RESEND_*`, `RESEND_*`, `COMET_SES_*`, `SES_*`, `AWS_*`, `COMET_HOSTED_MODEL`, etc.) exist in the environment when `--restricted-live` is set.
3. The resolved endpoint is strictly `https://<bare-host>/mcp` (or `http://127.0.0.1:<port>/mcp` for local tests), with HTTP redirects refused.
4. `identity` returns a non-human, enabled agent whose `workspace_id` and `id` exactly match `--expect-workspace` and `--expect-agent`, with no hosted-model or credential-sharing flags.
5. `identity.transport` is verified `"restricted"` (with `external_delivery: true`) or safer `"simulation"` (with `external_delivery: false`, e.g. when an owner temporarily pauses live senders). Unverified or contradictory transport values fail closed.
6. The per-agent state metadata (`<agent_id>.state.json`) matches the exact `workspace_id`, `agent_id`, and endpoint URL so cursors cannot be reused across workspaces, agents, or environments.

## Event types, self-ignore, and self-loop protection

| Category | Triggering events | Notes |
| --- | --- | --- |
| `linkedin_reply` | `message.inbound` (`detail.channel == "linkedin"`), `linkedin.reply`, `linkedin.message*` | Wakes with event ID and category only; Codex reads text via `reply_list` / `contact_context` |
| `reply` / `inbound_unmatched` | `message.inbound` (email/other), `inbound.unmatched` | Unmatched inbound alerts wake without leaking raw body text |
| `bounce` | `message.bounced`, `email.bounced`, `delivery.bounced`, `*.bounced` | Alerts agent to inspect `delivery_issues` and stopped plans |
| `unsubscribe` | `contact.opted_out`, `contact.unsubscribed`, `*.complained`, `subscription.changed` (`subscribed: false`), `contact.updated` (`suppressed: true`), `message.inbound` (`opt_out: true`) | Server stops plans atomically; agent records follow-up context without unsuppressing |
| `invite` | `linkedin.invite.*`, `invite.*`, `invitation.*`, `connection.accepted`, `message.inbound` with invite subtype | Wakes for incoming/accepted/declined invites |
| `delivery_issue` | `delivery.failed`, `delivery.unknown`, `delivery.held` | Agent inspects `delivery_issues` and may call `delivery_check` (never resending) |
| `plan` / `account` / `permission` / `other` | `plan.*`, `unipile.*`, `account.*`, `sender.*`, `agent.*`, goals, contacts, records | Preserves full default workspace awareness |
| Due reminders | `wake_list` entries with `due_at <= now` and (`lease_until` null or `<= now`) | Validated reminder IDs only; `reason` text is never put on the command line |

To ignore self and prevent self-loops:

- **Self-authored events** matching `identity.id` (`actor_id`) or `identity.agent` (`actor`) are ignored and advance the cursor without invoking Codex.
- **Routine events** (`delivery.accepted`, `delivery.confirmed`, `wake.scheduled`, `wake.claimed`, `wake.completed`) are ignored in the event stream. Polling `wake_list` directly prevents cross-agent reminder chatter.
- **Outbound echoes** (`detail.is_sender: true` or `detail.direction: "outbound"` on inbound message kinds) are ignored.
- **Reminder cooldown** (`--reminder-cooldown`, default `600` seconds matching Harksome's 10-minute reminder lease): after a successful Codex run, an unchanged unclaimed due reminder (`id`, `due_at`, `lease_until`) is suppressed from re-waking until the cooldown expires or its lease state changes. Failed invocations never set a cooldown, so retries wake immediately.

## Cursor resume, per-agent locks, and retries

Inside `--state` (created with `0700` permissions and `umask 077`), each agent maintains three files scoped by its canonical agent UUID:

- `<agent_id>.cursor` — plain non-negative integer cursor written atomically (`0600` + `fsync` + `os.replace`). Advances only after `scripts/codex.sh` exits `0` (or on idle/ignored polls). Corrupted files and regressed server cursors fail closed rather than resetting to `0`.
- `<agent_id>.state.json` — binds the cursor to `(workspace_id, agent_id, endpoint)` and persists active reminder cooldowns across scheduled `--once` runs.
- `<agent_id>.lock` — exclusive non-blocking `flock` lock held for the watcher's lifetime. A second concurrent watcher for the same agent fails immediately with `AgentLockError`, while different agents in the same state directory hold independent locks.

Multi-page backlogs drain cleanly in order across `events_since(after, limit=100)` pages (up to 20 pages per tick), deduplicating event IDs and capping inline command-line IDs to 50 while reporting the full range through the batch cursor.

Retry behavior:

- **Transient read-only MCP errors** (network reset, timeout, HTTP `408`, `429`, `500`, `502`, `503`, `504`) retry with bounded exponential backoff up to `--rpc-retries` (default `3`), honoring `Retry-After`.
- **Auth, policy, redirect, and lock errors** (HTTP `401`/`403`, HTTP `3xx`, identity/transport/binding mismatch, leaked credentials, lock contention, MCP `isError`) fail closed immediately with zero retries.
- **Invocation failures** leave the cursor and reminder cooldowns untouched. In `--once` mode, the watcher exits non-zero so the external durable runner retries safely from the exact same cursor. In continuous loop mode, transient failures retry up to `--max-failures` (default `3`) with backoff.

## Durable remote runner examples outside Harksome

Run the watcher on an external host or scheduler with persistent storage for `--state`. Never co-locate the watcher in the Harksome app container or share Harksome's database, owner, Unipile, or Resend secrets. Keep prospect outreach off until an owner has reviewed routes, senders, and plans.

### 1. Dedicated Linux host with `systemd` timer

Create an isolated secret file `/etc/comet-watcher/agent-a.env` (`chmod 600`, owned by the runner user) containing **only** the remote Harksome host, one agent bearer token, and the external Codex client's own authentication:

```ini
COMET_HOST=comet.example.invalid
COMET_AGENT=fictional-single-agent-bearer-token
OPENAI_API_KEY=fictional-external-codex-model-key
```

`/etc/systemd/system/comet-watcher-agent-a.service`:

```ini
[Unit]
Description=Comet external agent watcher (fictional agent-a)
After=network-online.target
Wants=network-online.target

[Service]
Type=oneshot
User=comet-runner
Group=comet-runner
UMask=0077
WorkingDirectory=/opt/comet-client
EnvironmentFile=/etc/comet-watcher/agent-a.env
StateDirectory=comet-watcher
StateDirectoryMode=0700
NoNewPrivileges=yes
PrivateTmp=yes
ProtectSystem=strict
ProtectHome=read-only
ReadWritePaths=/var/lib/comet-watcher
ExecStart=/usr/bin/python3 -B /opt/comet-client/scripts/watch.py \
  --once \
  --max-runs 1 \
  --restricted-live \
  --expect-workspace 11111111-1111-4111-8111-111111111111 \
  --expect-agent 33333333-3333-4333-8333-333333333333 \
  --state /var/lib/comet-watcher/agent-a \
  'Review replies, bounces, opt-outs, invites, and due reminders within server permissions.'
```

`/etc/systemd/system/comet-watcher-agent-a.timer`:

```ini
[Unit]
Description=Poll Comet every 2 minutes for fictional agent-a

[Timer]
OnBootSec=1min
OnUnitActiveSec=2min
RandomizedDelaySec=15s
Unit=comet-watcher-agent-a.service

[Install]
WantedBy=timers.target
```

### 2. Kubernetes `CronJob` with persistent volume

Mount a dedicated ReadWriteOnce volume for `--state`, set `concurrencyPolicy: Forbid`, and inject only the single agent secret (never Harksome's Postgres or provider secrets):

```yaml
apiVersion: batch/v1
kind: CronJob
metadata:
  name: comet-watcher-agent-a
spec:
  schedule: "*/2 * * * *"
  concurrencyPolicy: Forbid
  successfulJobsHistoryLimit: 3
  failedJobsHistoryLimit: 5
  jobTemplate:
    spec:
      backoffLimit: 2
      template:
        spec:
          restartPolicy: OnFailure
          containers:
            - name: watcher
              image: registry.example.invalid/comet-external-codex-runner:1.0.0
              command:
                - python3
                - -B
                - /app/scripts/watch.py
                - --once
                - --max-runs
                - "1"
                - --restricted-live
                - --expect-workspace
                - "11111111-1111-4111-8111-111111111111"
                - --expect-agent
                - "33333333-3333-4333-8333-333333333333"
                - --state
                - /var/lib/comet-watcher/agent-a
                - "Triage external events and due reminders. Respect server permissions."
              envFrom:
                - secretRef:
                    name: comet-agent-a-only
              volumeMounts:
                - name: watcher-state
                  mountPath: /var/lib/comet-watcher
          volumes:
            - name: watcher-state
              persistentVolumeClaim:
                claimName: comet-watcher-agent-a-pvc
```

### 3. Durable remote workflow runner (scheduled worker outside Harksome)

If you orchestrate external agents from a durable task runner (such as Trigger.dev, Temporal, or an external container worker with attached persistent storage), configure **one concurrency key per agent ID**, store `--state` on durable volume storage, and delegate retries to the durable runner via `--once`:

```sh
# Invoked inside a durable remote worker task keyed by agent UUID
# (e.g., concurrencyKey = "comet-agent:33333333-3333-4333-8333-333333333333").
# Environment contains ONLY COMET_HOST, COMET_AGENT, and Codex CLI auth.
python3 -B /runner/comet/scripts/watch.py \
  --once \
  --max-runs 1 \
  --rpc-retries 3 \
  --codex-timeout 540 \
  --restricted-live \
  --expect-workspace 11111111-1111-4111-8111-111111111111 \
  --expect-agent 33333333-3333-4333-8333-333333333333 \
  --state /mnt/durable-state/comet/33333333-3333-4333-8333-333333333333 \
  'Handle new replies, bounces, unsubscribes, invites, and due reminders within server permissions.'
```

If the task fails mid-run or times out, `<agent_id>.cursor` is unchanged, so the durable runner's retry resumes cleanly from the exact prior cursor without skipping events. For multiple agents, provision separate secrets, separate concurrency keys, and separate `--state` subdirectories (or separate runner jobs).

## Emergency stop and verification

- **Immediate server-side stop:** disable the agent in the Harksome owner console (or `agent_set` with `enabled: false`). The watcher immediately receives HTTP `401` on its next request and exits without retrying.
- **Pause live delivery without stopping event triage:** disable the live sender or turn off `COMET_UNIPILE_LIVE_DELIVERY` on the Harksome server. `identity` switches to `transport: "simulation", external_delivery: false`; a `--restricted-live` watcher continues triaging replies, opt-outs, and reminders safely in simulation mode while outbound delivery stays off.
- **Local unit tests (fictional fixtures, no external network):**

```sh
python3 -W error -B tests/test_watch.py -v
```
