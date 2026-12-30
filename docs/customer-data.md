# Customer Data Migration, Export, and Portability (`scripts/customer_data.py`)

[`scripts/customer_data.py`](../scripts/customer_data.py) is an installation-free Python 3.10+ standard-library tool for customer-facing CSV preflight, header mapping, cross-file and workspace reconciliation, bounded MCP imports, paginated exports, and reversible dry-run reports.

**Compatibility:** Existing Comet service URLs, `/mcp` endpoints, MCP tool names (`contact_bulk_upsert`, `company_bulk_upsert`, `contact_export`, `company_export`), and `COMET_AGENT` bearer token configuration remain unchanged. See [Harksome over MCP](mcp.md) for the underlying MCP contract.

## Scope and safety boundaries

| Workflow | Mechanism | Who runs it | Writes? |
| --- | --- | --- | --- |
| Offline CSV preflight, mapping, dedup, cross-link preview | `scripts/customer_data.py preflight` or `import` (default) | Customer or agent | **No** (zero network calls) |
| Live read-only reconciliation & before-snapshot diff | `scripts/customer_data.py preflight --reconcile-live` | Agent with read access | **No** (read-only export) |
| Bounded contact & company CSV import | `scripts/customer_data.py import --apply` | Agent with write access | **Yes** (bounded MCP upserts only) |
| Paginated contact & company CSV / JSON export | `scripts/customer_data.py export` | Agent with read access | **No** (read-only export) |
| Compensating rollback / containment from saved report | `scripts/customer_data.py revert [--apply]` | Agent with write access | Offline preview by default; `--apply` writes |
| Full historical timeline, deal/activity, or Twenty provenance migration | **Separate operator-assisted history transfer** | Workspace owner + Harksome operator | Dedicated staged runbook (never CSV import) |
| Agency-to-client workspace ownership handoff | **Two-party workspace transfer** ([tenancy.md](tenancy.md)) | Agency owner + client admin | In-place workspace transfer |
| Individual data-subject erasure or full workspace deletion | **Separate operator-assisted deletion** | Verified workspace owner + Harksome operator | Dedicated erasure runbook (never MCP) |

Core guarantees enforced by `scripts/customer_data.py`:

- **Safe offline preview by default.** Running `preflight`, `import` (without `--apply`), or `revert` (without `--apply`) makes zero network calls, needs no bearer token, and performs zero writes.
- **Explicit destination, workspace, and apply confirmation.** Every write requires `--apply`, an explicit `--destination`, and an explicit `--workspace-id <UUID>`. Ambient `COMET_HOST` / `COMET_PORT` variables are never used implicitly for writes. HTTP redirects and ambient system proxies are refused.
- **Pre-write identity and tool verification.** Before any write, the CLI calls `tools/list`, `workspace_list`, `identity`, and `capabilities` to confirm the exact workspace ID (and optional `--expect-workspace-name` / `--expect-agent`), non-human enabled agent status, active subscription, `can_write: true`, non-read-only connection, and tool availability. Workspaces reporting `external_delivery: true` (`transport: "restricted"`) additionally require explicit `--allow-restricted-live`.
- **Bounded MCP operations.** Bulk writes strictly use `contact_bulk_upsert` and `company_bulk_upsert`, chunked dynamically to stay within both the 100-item batch ceiling and the 128 KiB (131,072-byte) `/mcp` JSON-RPC body ceiling, with deterministic content-derived `request_id` keys for safe idempotent retries.
- **Durable pre-write checkpointing and partial recovery.** Before sending the first write during `import --apply`, the CLI atomically writes a `0600` recovery checkpoint (`--checkpoint`, or `--report`, or an automatic file under `.local/harksome-recovery/`, overridable with `HARKSOME_RECOVERY_DIR`). Every batch is checkpointed `in_flight` before dispatch, updated with sanitized `accepted` receipts immediately after acceptance, and flagged `ambiguous` (or `rejected` on pre-commit refusal such as HTTP 401/413) if interrupted or failed. **No automatic restoration is ever performed on failure.**
- **Never marks marketing consent by default.** Marketing opt-in/consent/topic columns in CSVs are never imported as active newsletter or marketing subscriptions. Explicit opt-out, unsubscribe, do-not-contact, and bounce signals enforce protective `suppressed: true`. Existing suppression is never cleared, existing real contact emails are never overwritten, and outreach/sender/permission/billing settings are never modified.
- **No credentials in arguments or output.** Tokens are read exclusively from an environment variable (`COMET_AGENT` by default, or an uppercase env var name via `--token-env`). Credential flags (`--token`, `--api-key`, etc.), embedded URL credentials, and leaked token strings in CLI arguments are rejected, and outputs/reports (`0600` atomic writes) are checked so bearer tokens never appear on disk or stdout/stderr.

## Credentials and workspace check

Store a single-agent bearer token in the environment (never pass it on the command line or commit it):

```sh
export COMET_AGENT='<single-agent-token>'

python3 -B scripts/customer_data.py check-workspace \
  --destination https://harksome.example.invalid/mcp \
  --workspace-id 11111111-1111-4111-8111-111111111111 \
  --expect-agent 33333333-3333-4333-8333-333333333333 \
  --require-write
```

For local simulation testing, pass `--destination http://127.0.0.1:4317/mcp`. Plain `http://` is accepted on `127.0.0.1:<port>` loopback only; remote destinations require bare HTTPS hostnames (`https://<host>/mcp`).

## Step 1: Offline preflight, header mapping, and dry-run report

Run `preflight` (or `import` without `--apply`) offline first. No token or network access is needed:

```sh
python3 -B scripts/customer_data.py preflight \
  --contacts ./fictional-contacts.csv \
  --companies ./fictional-companies.csv \
  --source hubspot_csv \
  --report .local/import-preview.json
```

What preflight checks and reports:

- **UTF-8 / BOM handling & structure:** accepts UTF-8 with or without BOM (`utf-8-sig`), rejects duplicate column headers, and warns on ragged rows.
- **Automatic common-header mapping:** recognizes standard headers from HubSpot (`hs_object_id`, `First Name`, `Last Name`, `Email Address`, `Company Name`, `hs_email_optout`, `Marketing contact status`), Salesforce (`Account Name`, `NumberOfEmployees`, `Has Opted Out Of Email`, `Email Opt In`), Pipedrive, Twenty (`twenty_id`, `emails.primaryEmail`), spreadsheets, and Harksome export CSVs. Non-UUID bare `id` columns are automatically mapped to `external_id` with a clear mapping note.
- **Custom mapping overrides:** supply `--mapping mapping.json` (`{"contacts": {...}, "companies": {...}}`) and/or repeatable `--map-contact "Header=field"` / `--map-company "Header=field"` flags.
- **Server-accurate validation:** enforces Harksome's UTF-8 byte limits (name 200 B, company 200 B, title 250 B, notes 10,000 B, email 320 B, company properties 16,384 B, max 50 attributes, max 100 linked `contact_ids`), blocks reserved company attributes (`domain`, `twenty`, `twenty_id`, `twenty_workspace`), validates emails and domains (deriving company `domain` from `website` when absent), and fails closed on ambiguous suppression values.
- **Missing-email safety:** contact rows without an email that carry an `external_id` predict the exact deterministic `missing-<sha256>@no-email.invalid` placeholder Harksome assigns and remain suppressed without erasing missing-email-only provenance. Rows lacking all of `email`, `id`, and `external_id` are flagged as blocking errors.
- **Marketing consent protection:** opt-in consent columns (`marketing_consent`, `opt_in`, `subscribed`, `topics`, `gdpr_consent`, etc.) are never converted to active consent; positive values are counted and reported as ignored, while explicit negative values (`unsubscribed`, `opted_out`, `withdrawn`, `do_not_contact`, `bounced`) enforce `suppressed: true`.
- **Deduplication and cross-file reconciliation:** collapses exact duplicates, merges complementary non-conflicting fields (preserving protective suppression), flags conflicting duplicates as blocking errors, and links contacts to companies by explicit company ID, corporate domain (skipping personal webmail domains such as `gmail.com` and `@no-email.invalid`), or unique company name.
- **Reversible dry-run report (`--report`):** writes a `0600` JSON file containing exact mappings, validation errors/warnings, cross-links, chunked MCP batch budgets (verifying every batch stays under 100 items and 128 KiB), and a structured `reversal` section.

Optional context flags:

- `--append-extra-to-notes` appends recognized unmapped contact context columns (such as `Job Title`, `Phone`, `LinkedIn`) into `notes`. Left off by default so export roundtrips never alter `notes`.
- `--company-extra-to-attributes` maps non-reserved unmapped company columns into company `attributes` (automatically skipping reserved `twenty*` / `domain` keys).

## Step 2: Live read-only reconciliation (optional before apply)

Preview the exact diff against existing workspace contacts (including merged aliases) and companies with zero writes:

```sh
python3 -B scripts/customer_data.py preflight \
  --contacts ./fictional-contacts.csv \
  --companies ./fictional-companies.csv \
  --reconcile-live \
  --destination https://harksome.example.invalid/mcp \
  --workspace-id 11111111-1111-4111-8111-111111111111 \
  --report .local/live-dry-run.json
```

Live reconciliation classifies every row (`create`, `update`, `unchanged`, `alias_conflict`, `email_conflict`, `domain_conflict`, `ambiguous_match`, `mode_blocked`, `error`) and captures pre-import `before` snapshots in the report's `reversal` plan.

## Step 3: Apply bounded import

Once the dry-run report is reviewed and blocking errors are resolved (or intentionally bypassed with `--skip-invalid`), run `import --apply`:

```sh
python3 -B scripts/customer_data.py import \
  --contacts ./fictional-contacts.csv \
  --companies ./fictional-companies.csv \
  --source hubspot_csv \
  --apply \
  --destination https://harksome.example.invalid/mcp \
  --workspace-id 11111111-1111-4111-8111-111111111111 \
  --expect-agent 33333333-3333-4333-8333-333333333333 \
  --report .local/import-applied.json
```

Execution behavior:

1. Verifies workspace identity, permissions, active subscription, and MCP tool schemas.
2. Captures fresh pre-import workspace snapshots via `contact_export(include_aliases=true)` and `company_export`.
3. Atomically checkpoints preflight, workspace identity, `before` snapshots, and planned deterministic batch `request_id` keys to disk (`0600` + `fsync` + `os.replace`) **before** any write leaves the process. Uses `--checkpoint` if supplied, else `--report` if supplied, else an automatic recovery file in `.local/harksome-recovery/` (`0700`, overridable via `HARKSOME_RECOVERY_DIR`).
4. Marks each bounded `contact_bulk_upsert` batch `in_flight`, executes it, stores the sanitized `accepted` receipt (stripping secrets and bulky untrusted fields), and checkpoints atomically before moving to the next batch.
5. Resolves created/matched contact UUIDs onto linked companies (up to Harksome's 100 `contact_ids` per company ceiling, unless `--no-link-contacts` is set), checkpoints updated company batches, and executes bounded `company_bulk_upsert` batches with the same pre/post atomic checkpointing.
6. Writes the finalized JSON report (`0600`) with per-batch receipts, deterministic `request_id` keys, and a ready-to-verify `reversal` plan populated with created IDs and exact pre-import snapshots.

### Partial failure and interruption recovery

If `import --apply` fails partway (for example, network drop, timeout, persistent HTTP 503, HTTP 401, `KeyboardInterrupt`, or unclean process termination):

- **No automatic restoration is performed.** The CLI exits non-zero (`2` on error, `130` on `KeyboardInterrupt`) and prints the path to the durable recovery checkpoint on `stderr`.
- **Accepted receipts are preserved.** Every batch accepted before the failure is recorded as `status: "accepted"` with sanitized receipts and exact pre-import `before` snapshots, and `reversal` includes **only** confirmed accepted writes (never unsent or unconfirmed rows).
- **Ambiguous operations are flagged.** Any batch interrupted in flight (transport failure, timeout, HTTP 5xx, `KeyboardInterrupt`, or an unclean crash leaving `status: "in_flight"`) is flagged in `recovery.ambiguous_batches` and `reversal.ambiguous_operations` with its `request_id` and item identities because Harksome's batch tools commit per row and earlier rows in that batch may already have committed. An HTTP refusal on the first attempt can be marked `rejected`. After a lost response, a subsequent refusal still leaves the batch ambiguous.
- **Recovery options:**
  1. Inspect live workspace state (`scripts/customer_data.py export` or `contact_export`/`company_export`) to confirm which rows from any `ambiguous` batch committed.
  2. Preserve the first report. After reconciling uncertain writes, dry-run again using fresh output paths. Committed rows may be skipped, changing batch positions and request IDs. Review the revised plan before applying with a new report and checkpoint. Keep every report and review any compensating actions in reverse run order. Existing import output files are never overwritten.
  3. To roll back confirmed writes manually, preview `revert --report <checkpoint.json>` first. `revert --apply` refuses by default when `ambiguous` or `in_flight` batches are present; after verifying live workspace state, pass `--allow-ambiguous-partial` if you intentionally want to revert the confirmed accepted batches only.

## Step 4: Reversible rollback and containment (`revert`)

Inspect the rollback plan offline first (zero writes):

```sh
python3 -B scripts/customer_data.py revert \
  --report .local/import-applied.json \
  --suppress-created \
  --archive-created-companies
```

Apply compensating MCP updates back to the exact same workspace (cross-workspace reverts are refused):

```sh
python3 -B scripts/customer_data.py revert \
  --report .local/import-applied.json \
  --suppress-created \
  --archive-created-companies \
  --apply \
  --destination https://harksome.example.invalid/mcp \
  --workspace-id 11111111-1111-4111-8111-111111111111 \
  --out-report .local/revert-applied.json
```

What `revert --apply` can and cannot undo over MCP:

- **Restores overwritten non-empty contact fields** (`name`, `company`, `notes`) using `contact_bulk_upsert` with `overwrite_fields: true`.
- **Restores updated companies** (`title`, `stage`, `notes`, `parent_id`, `contact_ids`, and properties) while preserving any pre-existing reserved historical metadata (such as `twenty_id`).
- **Contains newly created records** when opted in: `--suppress-created` sets `suppressed: true` on newly created contacts (immediately blocking outreach eligibility), and `--archive-created-companies` sets `stage: "archived"` and clears `contact_ids` on newly created companies.
- **Explicit MCP boundaries:**
  - `revert` never runs automatically on import failure; it must be invoked explicitly after reviewing the checkpoint report.
  - On partial/interrupted checkpoints containing `ambiguous` or crashed `in_flight` batches, `revert --apply` fails closed until you inspect workspace state and explicitly pass `--allow-ambiguous-partial` to revert confirmed accepted batches only.
  - Fields that were previously blank (`""`) and populated by import cannot be cleared back to blank through `contact_bulk_upsert` / `company_bulk_upsert` (which ignore blank strings); clear those via `contact_update` / `record_save` or the owner console.
  - Global suppression added during import cannot be cleared by an agent; only a human workspace owner can review and clear suppression.
  - Hard deletion of newly created records requires the separate operator-assisted deletion workflow below.

## Step 5: Paginated export and lossless CSV roundtrips

Export workspace contacts and companies using Harksome's paginated `contact_export` and `company_export` tools:

```sh
python3 -B scripts/customer_data.py export \
  --destination https://harksome.example.invalid/mcp \
  --workspace-id 11111111-1111-4111-8111-111111111111 \
  --page-size 200 \
  --contacts-out .local/contacts-export.csv \
  --companies-out .local/companies-export.csv \
  --json-out .local/workspace-export.json
```

Export guarantees and roundtrip behavior:

- Pagination verifies monotonic `after_id` progress, rejects duplicate IDs or stalled cursors, and fails closed if `--max-pages` is exceeded so exports are never silently truncated.
- Supports server filters (`--query`, `--suppressed true|false`, `--stage`, `--updated-since`, `--include-aliases`, `--no-details`).
- Exported CSVs are directly roundtrip-compatible with `preflight` and `import`:
  - Read-only export columns (`version`, `updated_at`, `canonical_contact_id`, `alias_emails`, `addresses_json`, `record_ids`, `child_count`, `source_metadata_json`) are recognized cleanly as metadata.
  - Reserved historical company properties (`twenty`, `twenty_id`, `twenty_workspace`) are exported into `source_metadata_json` rather than `attributes_json`, so re-importing never hits reserved-attribute rejections.
  - Merged alias rows (`is_alias=true`) included via `--include-aliases` are skipped automatically on re-import.
  - Exported `topics` are never auto-subscribed on re-import; human owners manage topic opt-in consent explicitly with supporting evidence via `subscription_set`.

## Separate operator-assisted history transfer

Self-service CSV migration intentionally covers **current contact and company records** through Harksome's bounded MCP bulk tools. Two categories of history transfer are handled through separate, controlled procedures:

### 1. Legacy CRM history and timeline migration

Migrating historical data outside contact/company CSV rows — including historical email or LinkedIn conversations, message timelines, `events`, `actions`, `broadcast_deliveries`, `outreach_plans`, deals/tasks/tickets/meetings, custom field definitions and values (`field_define`), or Twenty CRM event provenance powering `reachability_report` and LinkedIn backfills — requires a **separate operator-assisted migration**:

1. **Authorization and staging:** The workspace owner authorizes the migration scope in writing. The operator stages and verifies the import on an isolated, disposable copy of the target schema before touching the customer workspace.
2. **Provenance and consent preservation:** Imported historical events stay tagged with their source provenance so reporting can exclude historical counters (`include_twenty_history: false`), missing-email holds remain distinct from opt-outs (`reachability_report`), and marketing consent is never synthesized without documented opt-in evidence.
3. **Outreach stays disabled:** Prospect outreach, autonomous outreach, broadcasts, and live sender accounts remain disabled throughout migration until the workspace owner reviews reconciled counts and reachability reports.

### 2. Agency-to-client workspace ownership transfer

Moving an existing managed workspace and its complete in-place CRM history out of an agency organization into a client's own direct organization uses Harksome's built-in **two-party workspace transfer** (documented in [Organizations and client workspaces](tenancy.md)):

- The agency organization owner initiates a time-limited transfer offer to an enabled workspace admin with a distinct email address.
- Only the designated recipient can accept the offer.
- Acceptance moves the workspace intact (preserving all contacts, companies, records, and historical events) into a new direct trial organization while automatically revoking prior agency memberships, sessions, agency agent links, delegated administration, campaign grants, active dispatch, and live sender connections.

## Separate operator-assisted deletion and erasure

Harksome's CRM tables and tenant-scoped database role (`comet_tenant_role()`) are intentionally **non-destructive**: `contact_aliases`, `events`, `actions`, `outreach_history`, `contacts`, and `records` preserve append-only auditability and expose **no MCP delete tool**. External agents and CSV scripts can never hard-delete customer data or purge audit trails.

### Immediate self-service containment (available anytime)

Before or while an operator deletion request is processed, a workspace owner or authorized operator can immediately stop all outbound activity and preserve a portable archive:

1. **Export a portable copy** of contacts and companies using `scripts/customer_data.py export` (CSV + JSON archive).
2. **Halt communication:** suppress affected contacts (`suppressed: true`), unsubscribe topics (`subscription_set` with `subscribed: false`), and pause or cancel any active outreach plans, campaigns, or scheduled newsletter editions.
3. **Cut off external access:** revoke agent credentials and OAuth connections in **Settings → Agent permissions**, remove agency links if applicable, and disconnect linked sender accounts.

### Operator-assisted deletion request (data-subject erasure or workspace offboarding)

When permanent erasure is required (for example, GDPR/CCPA right-to-erasure for an individual contact or full workspace/tenant offboarding):

1. **Verified owner request:** A verified workspace owner submits a deletion request specifying the exact workspace UUID, whether the scope is individual contact erasure (contact UUIDs / email addresses) or full workspace deletion, and whether minimal suppression hashes should be retained to prevent accidental re-contact.
2. **Pre-deletion checks:** The operator confirms that any requested data export has been delivered, active senders/webhooks are disconnected, billing subscriptions are cancelled, and no active delivery claims remain in flight.
3. **Controlled erasure:** Using privileged database administration outside `/mcp`, the operator removes or scrubs targeted PII across workspace tables (`contacts`, `contact_addresses`, `subscriptions`, `custom_field_values`, `record_contacts`, `contact_reachability_state`, `contact_aliases`, `actions`, `events`, `records`, and related tenant tables for workspace offboarding) without touching any other tenant's data.
4. **Completion confirmation:** The operator issues a written confirmation recording the workspace UUID, erased scope, completion timestamp (UTC), and the backup retention window after which encrypted database backups expire.

## Local verification

Run the installation-free stdlib unit and loopback MCP simulator tests (uses fictional fixtures only, contacts no external services):

```sh
python3 -B -m py_compile scripts/customer_data.py tests/customer_data_test.py
python3 -B tests/customer_data_test.py -v
```
