# Helpdesk

Signed-in human members can file in-app support and pricing-interest requests from an active or expired organization. Harksome stores the request and any operator reply in the workspace. It does not send email, SMS, or other outbound messages.

## Access

`GET` and `POST /api/helpdesk` require the existing authenticated human session or human bearer token. The server re-checks that the actor is an enabled human member of the current workspace, using the same membership join as tenant sign-in. Agent credentials are denied. Viewer, operator, approver, admin, and owner members may use the helpdesk. Subscription expiry does not block these routes.

Records are scoped to the current workspace and actor. A member never lists another member's requests.

## Create a request

`POST /api/helpdesk`

```json
{"topic":"support","message":"Need help exporting a fictional report.","request_id":"2f1c0a6e-4b7d-4c11-9a2e-7d8f1b0c3a55"}
```

`topic` is `starter`, `agency`, `support`, or `privacy`. `message` is trimmed text from 1 to 4000 bytes. `request_id` is a client UUID. Repeating the same `request_id` with the same topic and message returns the original `{id,status}`. Reusing the id with a different payload is rejected.

The server allows 8 new requests per actor per hour and 20 per day. Idempotent replays do not count as new requests.

Successful response:

```json
{"id":"9c0e2d71-6a44-4f0b-8d3a-1e5b7c9a0123","status":"open"}
```

## List own requests

`GET /api/helpdesk` returns the caller's latest requests only:

```json
{"items":[{"id":"9c0e2d71-6a44-4f0b-8d3a-1e5b7c9a0123","topic":"support","status":"open","message":"Need help exporting a fictional report.","created_at":"2026-12-29T12:00:00Z","reply":null}]}
```

After an operator stores a reply, `status` is `replied` and `reply` contains the in-app text.

## Operator queue

Use a supplied database URL. The CLI talks to PostgreSQL through `psql` and never sends outbound messages. SQL is sent on stdin with `psql -f -`. The database URL and reply text stay out of process arguments: the URL is mapped to libpq environment variables, and the reply is read from stdin.

```sh
DATABASE_URL=postgres://... python3 scripts/support_queue.py list
DATABASE_URL=postgres://... python3 scripts/support_queue.py show \
  --id 9c0e2d71-6a44-4f0b-8d3a-1e5b7c9a0123
printf '%s\n' "We received this and will follow up in the app." \
  | DATABASE_URL=postgres://... python3 scripts/support_queue.py reply \
    --id 9c0e2d71-6a44-4f0b-8d3a-1e5b7c9a0123 \
    --confirm 9c0e2d71-6a44-4f0b-8d3a-1e5b7c9a0123
```

`--confirm` must match `--id`. `list` prints request ids, topics, statuses, and timestamps. `show --id` prints the full message and reply for that request. The CLI does not log emails or actor names.

## Integration

Add `mod helpdesk;` and `.merge(helpdesk::routes())` on the private `Router<PgPool>` after auth. Apply `migrations/0037_helpdesk.sql`. This change does not alter permissions, outreach switches, or payment gates.
