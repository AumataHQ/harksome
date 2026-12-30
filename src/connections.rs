//! Human-operated LinkedIn invitation management, MCP status reads, and signed Unipile V2
//! `relation.new` acceptance ingestion.
//!
//! Safety boundaries:
//! - Agents may prepare invitation notes, post-acceptance follow-up message drafts, and safe
//!   manual LinkedIn profile links (`linkedin_invitation_prepare`), and read status
//!   (`linkedin_connection_list`), but Comet NEVER sends LinkedIn invitations or messages here.
//! - Only human owners record manual invitation outcomes (`linkedin_invitation_record`:
//!   `sent`, `declined`, `cancelled`, `accepted`) via the owner API.
//! - Signed `POST /webhooks/unipile/relations` stays disabled (`503 Service Unavailable`) unless
//!   `COMET_UNIPILE_RELATION_ENABLED=1` and a valid `COMET_UNIPILE_RELATION_SECRET` (>= 16 bytes)
//!   are configured.
//! - Relation webhooks require official Unipile V2 Event Object envelopes (`type: "relation.new"`)
//!   signed with `unipile-signature: t=<unix_sec>,v0=<hex_hmac_sha256>`.
//! - Matching requires an active LinkedIn Unipile account binding (`unipile_accounts`) and an
//!   existing invitation in the same workspace for the same sender account and exact canonical
//!   LinkedIn member ID (`ACo...`/`ACw...`/`ADo...`/`AE...`).
//! - Unrelated profiles are discarded before any database write (zero retention).
//! - Suppressed and opted-out contacts cannot be prepared, marked sent/accepted, or auto-accepted
//!   via webhook.

use super::*;
use axum::{body::Bytes, extract::DefaultBodyLimit};
use rmcp::model::Tool;
use std::collections::BTreeSet;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use url::Url;

const RELATION_WEBHOOK_PATH: &str = "/webhooks/unipile/relations";
const MAX_BODY_BYTES: usize = 262_144;
const MIN_SECRET_LEN: usize = 16;
const DEFAULT_MAX_SKEW_SECS: i64 = 300;
const MAX_ALLOWED_SKEW_SECS: i64 = 86_400;
const MAX_NOTE_DRAFT_CHARS: usize = 300;
const MAX_NOTE_DRAFT_BYTES: usize = 1_200;
const MAX_MESSAGE_DRAFT_BYTES: usize = 10_000;
const MAX_REASON_BYTES: usize = 500;
const MAX_OWNER_NOTE_BYTES: usize = 500;
const MAX_PUBLIC_IDENTIFIER_BYTES: usize = 120;
const MAX_PROVIDER_EVENT_ID_BYTES: usize = 256;
const RELATION_SYSTEM_ACTOR_NAME: &str = "Unipile relations";
const FALLBACK_RELATION_SYSTEM_ACTOR_NAME: &str = "Unipile relations (system)";

static RELATION_INGESTION_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Configuration for the signed Unipile V2 `relation.new` webhook route.
#[derive(Clone)]
pub(crate) struct RelationWebhookConfig {
    pub enabled: bool,
    pub webhook_secret: Option<String>,
    pub max_skew_secs: i64,
}

impl fmt::Debug for RelationWebhookConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelationWebhookConfig")
            .field("enabled", &self.enabled)
            .field(
                "webhook_secret",
                &self.webhook_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("max_skew_secs", &self.max_skew_secs)
            .finish()
    }
}

impl RelationWebhookConfig {
    pub(crate) fn disabled() -> Self {
        Self {
            enabled: false,
            webhook_secret: None,
            max_skew_secs: DEFAULT_MAX_SKEW_SECS,
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        self.enabled && self.webhook_secret.is_some()
    }

    pub(crate) fn from_env() -> Result<Self> {
        let enabled = env_opt("COMET_UNIPILE_RELATION_ENABLED")?;
        let secret = env_opt("COMET_UNIPILE_RELATION_SECRET")?;
        let max_skew = match env_opt("COMET_UNIPILE_RELATION_MAX_SKEW_SECS")? {
            Some(v) if !v.trim().is_empty() => Some(v),
            _ => env_opt("COMET_UNIPILE_WEBHOOK_MAX_SKEW_SECS")?,
        };
        Self::parse(enabled.as_deref(), secret.as_deref(), max_skew.as_deref())
    }

    pub(crate) fn parse(
        enabled_raw: Option<&str>,
        secret_raw: Option<&str>,
        max_skew_raw: Option<&str>,
    ) -> Result<Self> {
        let enabled = match enabled_raw.map(str::trim) {
            None | Some("" | "0" | "false") => false,
            Some("1") => true,
            Some(_) => bail!("COMET_UNIPILE_RELATION_ENABLED must be 1 to enable, or unset/0"),
        };

        let max_skew_secs = match max_skew_raw.map(str::trim) {
            Some(v) if !v.is_empty() => {
                let parsed: i64 = v.parse().map_err(|_| {
                    anyhow::anyhow!("COMET_UNIPILE_RELATION_MAX_SKEW_SECS must be an integer")
                })?;
                ensure!(
                    (1..=MAX_ALLOWED_SKEW_SECS).contains(&parsed),
                    "COMET_UNIPILE_RELATION_MAX_SKEW_SECS must be between 1 and {MAX_ALLOWED_SKEW_SECS}"
                );
                parsed
            }
            _ => DEFAULT_MAX_SKEW_SECS,
        };

        if !enabled {
            return Ok(Self {
                max_skew_secs,
                ..Self::disabled()
            });
        }

        let secret = match secret_raw {
            Some(v)
                if v.len() >= MIN_SECRET_LEN
                    && !v.bytes().any(|b| b == 0 || b == b'\r' || b == b'\n') =>
            {
                v.to_owned()
            }
            _ => bail!(
                "COMET_UNIPILE_RELATION_ENABLED=1 requires COMET_UNIPILE_RELATION_SECRET of at least {MIN_SECRET_LEN} bytes without NUL or newlines"
            ),
        };

        Ok(Self {
            enabled: true,
            webhook_secret: Some(secret),
            max_skew_secs,
        })
    }
}

fn env_opt(name: &str) -> Result<Option<String>> {
    match env::var(name) {
        Ok(v) => Ok(Some(v)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(e) => Err(anyhow::anyhow!("Invalid {name}: {e}")),
    }
}

#[derive(Clone)]
struct RelationRouterState {
    db: PgPool,
    config: RelationWebhookConfig,
}

/// Public router for signed Unipile V2 relation acceptance webhooks.
/// Disabled (`503`) unless `COMET_UNIPILE_RELATION_ENABLED=1` with a valid
/// `COMET_UNIPILE_RELATION_SECRET`. Invalid configuration fails closed.
pub(crate) fn router(db: PgPool) -> axum::Router {
    let config = match RelationWebhookConfig::from_env() {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("Unipile relation webhook disabled due to invalid configuration: {err}");
            RelationWebhookConfig::disabled()
        }
    };
    RELATION_INGESTION_ACTIVE.store(config.is_active(), Ordering::Relaxed);
    build_router(db, config)
}

fn build_router(db: PgPool, config: RelationWebhookConfig) -> axum::Router {
    Router::new()
        .route(RELATION_WEBHOOK_PATH, post(relation_webhook_handler))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(RelationRouterState { db, config })
}

#[cfg(test)]
pub(crate) fn router_with_config(db: PgPool, config: RelationWebhookConfig) -> axum::Router {
    build_router(db, config)
}

async fn relation_webhook_handler(
    State(state): State<RelationRouterState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    ingest_relation_webhook(&state.db, &state.config, &headers, &body, Utc::now())
        .await
        .into_response()
}

/// MCP tools for external agents. `linkedin_invitation_record` is owner-only via `/api/command`
/// and intentionally excluded from `/mcp`.
pub(crate) fn tools() -> Vec<Tool> {
    let uuid = json!({"type": "string", "format": "uuid"});
    let key = json!({
        "type": "string",
        "description": "New unique key per intended change. Reuse only to retry exactly the same request.",
        "minLength": 1,
        "maxLength": 128
    });
    let limit = json!({"type": "integer", "minimum": 1, "maximum": 100, "default": 25});
    let status = json!({
        "type": "string",
        "enum": ["prepared", "sent", "accepted", "declined", "cancelled"]
    });

    [
        (
            "linkedin_invitation_prepare",
            "Prepare or revise a human-operated LinkedIn invitation draft, optional post-acceptance message draft, and manual LinkedIn profile link. Never sends invitations or messages remotely. Supply contact_id, contact_version and sender_id on create, or id and version to revise a prepared draft.",
            json!({
                "request_id": key,
                "id": uuid,
                "version": {"type": "integer", "minimum": 1, "description": "Last read invitation version. Required with id."},
                "contact_id": uuid,
                "contact_version": {"type": "integer", "minimum": 1, "description": "Current contact version. Required on create."},
                "sender_id": uuid,
                "member_id": {"type": "string", "minLength": 6, "maxLength": 160, "description": "Canonical LinkedIn member id (for example ACo... or urn:li:fsd_profile:ACo...). Optional when contact_addresses already stores a canonical id; required when contact_addresses stores a profile URL or slug."},
                "public_identifier": {"type": "string", "minLength": 1, "maxLength": MAX_PUBLIC_IDENTIFIER_BYTES, "description": "Optional LinkedIn public profile slug used to build https://www.linkedin.com/in/<slug>/."},
                "note_draft": {"type": "string", "maxLength": MAX_NOTE_DRAFT_CHARS, "description": "Optional manual LinkedIn invitation note draft (up to 300 characters)."},
                "message_draft": {"type": "string", "maxLength": MAX_MESSAGE_DRAFT_BYTES, "description": "Optional post-acceptance follow-up message draft for manual owner send."},
                "reason": {"type": "string", "maxLength": MAX_REASON_BYTES, "description": "Optional brief rationale for the human owner."}
            }),
            vec!["request_id"],
        ),
        (
            "linkedin_connection_list",
            "List human-operated LinkedIn invitations and connection acceptance status in this workspace, including manual profile links, drafts, timeline event ids, and live suppression or opt-out status. Continue with after_id.",
            json!({
                "contact_id": uuid,
                "sender_id": uuid,
                "status": status,
                "after_id": uuid,
                "limit": limit
            }),
            vec![],
        ),
    ]
    .into_iter()
    .map(|(name, description, properties, required)| {
        let schema = json!({
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false
        });
        Tool::new(name, description, schema.as_object().unwrap().clone())
    })
    .collect()
}

/// Dispatch entry point wired by `crate::crm` for `linkedin_invitation_prepare`,
/// `linkedin_connection_list`, and human-only `linkedin_invitation_record`.
pub(crate) async fn run(t: &mut PgConnection, a: &Actor, name: &str, v: &Value) -> Result<Value> {
    ensure!(v.is_object(), "Arguments must be an object");
    match name {
        "linkedin_invitation_prepare" => prepare(t, a, v).await,
        "linkedin_connection_list" => list(t, a, v).await,
        "linkedin_invitation_record" => record(t, a, v).await,
        _ => bail!("Unsupported connections command"),
    }
}

// ---------------------------------------------------------------------------
// Canonical LinkedIn Identifiers & Safe Profile Link Generation
// ---------------------------------------------------------------------------

/// Canonicalize a LinkedIn member / provider ID (`ACo...`, `ACw...`, `ADo...`, `AE...`),
/// stripping an optional `urn:li:fsd_profile:` or `urn:li:fs_miniProfile:` prefix while
/// preserving exact case. Never accepts display names, emails, URLs, or mutable profile slugs.
fn canonicalize_linkedin_member_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let candidate = trimmed
        .strip_prefix("urn:li:fsd_profile:")
        .or_else(|| trimmed.strip_prefix("urn:li:fs_miniProfile:"))
        .unwrap_or(trimmed);
    let valid_prefix = candidate.starts_with("ACo")
        || candidate.starts_with("ACw")
        || candidate.starts_with("ADo")
        || candidate.starts_with("AE");
    if !valid_prefix || !(6..=128).contains(&candidate.len()) {
        return None;
    }
    if !candidate
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return None;
    }
    Some(candidate.to_owned())
}

/// Extract and strictly validate a LinkedIn `/in/<slug>` public identifier from either a plain
/// `https://(www.)linkedin.com/in/<slug>` URL or a raw slug.
fn normalize_linkedin_public_identifier(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    let url;
    let slug = if trimmed.contains("://") {
        url = Url::parse(trimmed).ok()?;
        if url.scheme() != "https"
            || !url.username().is_empty()
            || url.password().is_some()
            || url.port().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return None;
        }
        let host = url.host_str()?.to_ascii_lowercase();
        if host != "linkedin.com" && host != "www.linkedin.com" {
            return None;
        }
        let rest = url.path().strip_prefix("/in/")?;
        rest.strip_suffix('/').unwrap_or(rest).to_owned()
    } else if let Some(rest) = trimmed
        .strip_prefix("https://www.linkedin.com/in/")
        .or_else(|| trimmed.strip_prefix("https://linkedin.com/in/"))
        .or_else(|| trimmed.strip_prefix("www.linkedin.com/in/"))
        .or_else(|| trimmed.strip_prefix("linkedin.com/in/"))
    {
        if rest.contains(['?', '#']) {
            return None;
        }
        rest.strip_suffix('/').unwrap_or(rest).to_owned()
    } else {
        trimmed.to_owned()
    };

    if slug.is_empty()
        || slug.len() > MAX_PUBLIC_IDENTIFIER_BYTES
        || slug.contains('/')
        || slug.contains("..")
        || slug.starts_with('.')
        || slug.ends_with('.')
        || slug.eq_ignore_ascii_case("me")
        || !slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return None;
    }
    Some(slug)
}

fn build_linkedin_profile_url(
    canonical_member_id: &str,
    public_identifier: Option<&str>,
) -> String {
    let segment = public_identifier.unwrap_or(canonical_member_id);
    format!("https://www.linkedin.com/in/{segment}/")
}

// ---------------------------------------------------------------------------
// Suppression, Opt-Out, and Timeline Helpers
// ---------------------------------------------------------------------------

struct ContactEligibility {
    version: i64,
    suppressed: bool,
    opted_out: bool,
}

impl ContactEligibility {
    fn blocked_reason(&self) -> Option<&'static str> {
        if self.suppressed {
            Some("suppressed")
        } else if self.opted_out {
            Some("opt_out")
        } else {
            None
        }
    }
}

async fn load_contact_eligibility(
    t: &mut PgConnection,
    workspace_id: Uuid,
    contact_id: Uuid,
) -> Result<Option<ContactEligibility>> {
    let row = sqlx::query(
        "SELECT c.version, c.suppressed, \
                (EXISTS(SELECT 1 FROM dispatch_guards dg \
                        WHERE dg.workspace_id = c.workspace_id \
                          AND dg.contact_id = c.id \
                          AND dg.active \
                          AND dg.reason = 'opt_out' \
                          AND dg.channel IN ('all', 'linkedin')) \
                 OR EXISTS(SELECT 1 FROM subscriptions s \
                           WHERE s.workspace_id = c.workspace_id \
                             AND s.contact_id = c.id \
                             AND NOT s.subscribed)) AS opted_out \
         FROM contacts c \
         WHERE c.workspace_id = $1 AND c.id = $2",
    )
    .bind(workspace_id)
    .bind(contact_id)
    .fetch_optional(t)
    .await?;

    Ok(row.map(|r| ContactEligibility {
        version: r.get("version"),
        suppressed: r.get("suppressed"),
        opted_out: r.get("opted_out"),
    }))
}

async fn record_timeline_event(
    t: &mut PgConnection,
    workspace_id: Uuid,
    actor_id: Uuid,
    kind: &str,
    contact_id: Uuid,
    detail: Value,
) -> Result<i64> {
    let event_id: i64 = sqlx::query_scalar(
        "INSERT INTO events(workspace_id, actor_id, kind, contact_id, detail) \
         VALUES($1, $2, $3, $4, $5) RETURNING id",
    )
    .bind(workspace_id)
    .bind(actor_id)
    .bind(kind)
    .bind(contact_id)
    .bind(detail)
    .fetch_one(t)
    .await?;
    Ok(event_id)
}

#[derive(sqlx::FromRow)]
struct InvitationViewRow {
    id: Uuid,
    contact_id: Uuid,
    contact_version: i64,
    sender_id: Uuid,
    canonical_member_id: String,
    public_identifier: Option<String>,
    linkedin_url: String,
    note_draft: String,
    message_draft: String,
    reason: String,
    owner_note: String,
    status: String,
    version: i64,
    prepared_by_actor_id: Uuid,
    sent_by_actor_id: Option<Uuid>,
    last_recorded_by_actor_id: Option<Uuid>,
    accepted_source: Option<String>,
    accepted_provider_event_id: Option<String>,
    prepared_at: DateTime<Utc>,
    sent_at: Option<DateTime<Utc>>,
    accepted_at: Option<DateTime<Utc>>,
    decided_at: Option<DateTime<Utc>>,
    prepared_event_id: Option<i64>,
    sent_event_id: Option<i64>,
    accepted_event_id: Option<i64>,
    outcome_event_id: Option<i64>,
    last_event_id: Option<i64>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    contact_suppressed: bool,
    contact_opted_out: bool,
}

impl InvitationViewRow {
    fn to_json(&self) -> Value {
        let connected = self.status == "accepted";
        let messaging_blocked = !connected || self.contact_suppressed || self.contact_opted_out;
        json!({
            "id": self.id,
            "contact_id": self.contact_id,
            "contact_version": self.contact_version,
            "sender_id": self.sender_id,
            "canonical_member_id": self.canonical_member_id,
            "public_identifier": self.public_identifier,
            "linkedin_url": self.linkedin_url,
            "note_draft": self.note_draft,
            "message_draft": self.message_draft,
            "reason": self.reason,
            "owner_note": self.owner_note,
            "status": self.status,
            "connected": connected,
            "version": self.version,
            "manual_send_required": true,
            "automated_send": false,
            "contact_suppressed": self.contact_suppressed,
            "contact_opted_out": self.contact_opted_out,
            "messaging_blocked": messaging_blocked,
            "prepared_by_actor_id": self.prepared_by_actor_id,
            "sent_by_actor_id": self.sent_by_actor_id,
            "last_recorded_by_actor_id": self.last_recorded_by_actor_id,
            "accepted_source": self.accepted_source,
            "accepted_provider_event_id": self.accepted_provider_event_id,
            "prepared_at": self.prepared_at,
            "sent_at": self.sent_at,
            "accepted_at": self.accepted_at,
            "decided_at": self.decided_at,
            "timeline_event_ids": {
                "prepared": self.prepared_event_id,
                "sent": self.sent_event_id,
                "accepted": self.accepted_event_id,
                "outcome": self.outcome_event_id,
                "last": self.last_event_id,
            },
            "created_at": self.created_at,
            "updated_at": self.updated_at,
        })
    }
}

const INVITATION_SELECT: &str = r#"
SELECT i.id, i.contact_id, i.contact_version, i.sender_id,
       i.canonical_member_id, i.public_identifier, i.linkedin_url,
       i.note_draft, i.message_draft, i.reason, i.owner_note,
       i.status, i.version,
       i.prepared_by_actor_id, i.sent_by_actor_id, i.last_recorded_by_actor_id,
       i.accepted_source, i.accepted_provider_event_id,
       i.prepared_at, i.sent_at, i.accepted_at, i.decided_at,
       i.prepared_event_id, i.sent_event_id, i.accepted_event_id,
       i.outcome_event_id, i.last_event_id,
       i.created_at, i.updated_at,
       c.suppressed AS contact_suppressed,
       (EXISTS(SELECT 1 FROM dispatch_guards dg
               WHERE dg.workspace_id = i.workspace_id
                 AND dg.contact_id = i.contact_id
                 AND dg.active
                 AND dg.reason = 'opt_out'
                 AND dg.channel IN ('all', 'linkedin'))
        OR EXISTS(SELECT 1 FROM subscriptions s
                  WHERE s.workspace_id = i.workspace_id
                    AND s.contact_id = i.contact_id
                    AND NOT s.subscribed)) AS contact_opted_out
FROM linkedin_invitations i
JOIN contacts c ON c.workspace_id = i.workspace_id AND c.id = i.contact_id
"#;

async fn fetch_invitation_view(
    t: &mut PgConnection,
    workspace_id: Uuid,
    invitation_id: Uuid,
) -> Result<InvitationViewRow> {
    let row = sqlx::query_as::<_, InvitationViewRow>(AssertSqlSafe(format!(
        "{INVITATION_SELECT} WHERE i.workspace_id = $1 AND i.id = $2"
    )))
    .bind(workspace_id)
    .bind(invitation_id)
    .fetch_one(t)
    .await?;
    Ok(row)
}

fn optional_note_draft(v: &Value) -> Result<Option<String>> {
    let Some(raw) = optional(v, "note_draft", MAX_NOTE_DRAFT_BYTES)? else {
        return Ok(None);
    };
    ensure!(
        raw.chars().count() <= MAX_NOTE_DRAFT_CHARS,
        "note_draft must be at most {MAX_NOTE_DRAFT_CHARS} characters"
    );
    Ok(Some(raw.to_owned()))
}

fn optional_uuid_arg(v: &Value, key: &str) -> Result<Option<Uuid>> {
    v.get(key).map(|_| id(v, key)).transpose()
}

fn positive_i64(v: &Value, key: &str) -> Result<i64> {
    v.get(key)
        .and_then(Value::as_i64)
        .filter(|n| *n >= 1)
        .ok_or_else(|| anyhow::anyhow!("A current {key} is required"))
}

// ---------------------------------------------------------------------------
// Command: linkedin_invitation_prepare (MCP & Owner)
// ---------------------------------------------------------------------------

async fn prepare(t: &mut PgConnection, a: &Actor, v: &Value) -> Result<Value> {
    ensure!(a.human || a.can_write, "Write access denied");
    if v.get("id").is_some() {
        prepare_revise(t, a, v).await
    } else {
        prepare_create(t, a, v).await
    }
}

async fn prepare_create(t: &mut PgConnection, a: &Actor, v: &Value) -> Result<Value> {
    let w = a.workspace_id;
    let contact_id = id(v, "contact_id")?;
    let contact_version = positive_i64(v, "contact_version")?;
    let sender_id = id(v, "sender_id")?;

    // Verify LinkedIn sender exists in this workspace.
    let sender_channel: Option<String> = sqlx::query_scalar(
        "SELECT channel FROM sender_accounts WHERE workspace_id = $1 AND id = $2",
    )
    .bind(w)
    .bind(sender_id)
    .fetch_optional(&mut *t)
    .await?;
    match sender_channel.as_deref() {
        Some("linkedin") => {}
        Some(_) => bail!("Sender must be a LinkedIn sender account"),
        None => return Err(sqlx::Error::RowNotFound.into()),
    }

    // Verify contact exists, version is current, and neither suppressed nor opted out.
    let Some(elig) = load_contact_eligibility(t, w, contact_id).await? else {
        return Err(sqlx::Error::RowNotFound.into());
    };
    ensure!(
        elig.version == contact_version,
        "Contact version changed. Refresh and retry."
    );
    if let Some(reason) = elig.blocked_reason() {
        bail!("Contact is {reason}; LinkedIn invitation preparation refused");
    }

    // Resolve stored contact LinkedIn address (owner-managed via contact_address_set).
    let stored_address: Option<String> = sqlx::query_scalar(
        "SELECT address FROM contact_addresses \
         WHERE workspace_id = $1 AND contact_id = $2 AND channel = 'linkedin'",
    )
    .bind(w)
    .bind(contact_id)
    .fetch_optional(&mut *t)
    .await?;
    let stored_address = stored_address.ok_or_else(|| {
        anyhow::anyhow!("Contact has no LinkedIn address. Set one with contact_address_set first.")
    })?;

    let supplied_member = optional(v, "member_id", 160)?;
    let supplied_public = optional(v, "public_identifier", MAX_PUBLIC_IDENTIFIER_BYTES)?;

    let (canonical_member_id, public_identifier) =
        resolve_prepare_identifiers(&stored_address, supplied_member, supplied_public)?;
    let linkedin_url =
        build_linkedin_profile_url(&canonical_member_id, public_identifier.as_deref());

    let note_draft = optional_note_draft(v)?.unwrap_or_default();
    let message_draft = optional(v, "message_draft", MAX_MESSAGE_DRAFT_BYTES)?
        .unwrap_or("")
        .to_owned();
    let reason = optional(v, "reason", MAX_REASON_BYTES)?
        .unwrap_or("")
        .to_owned();

    // Prevent duplicate active invitations or accepted connections on the same sender/contact or
    // sender/canonical member id.
    let duplicate_active: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM linkedin_invitations \
         WHERE workspace_id = $1 AND sender_id = $2 \
           AND status IN ('prepared', 'sent', 'accepted') \
           AND (contact_id = $3 OR canonical_member_id = $4))",
    )
    .bind(w)
    .bind(sender_id)
    .bind(contact_id)
    .bind(&canonical_member_id)
    .fetch_one(&mut *t)
    .await?;
    ensure!(
        !duplicate_active,
        "An active LinkedIn invitation or accepted connection already exists for this sender and contact or member"
    );

    let invitation_id: Uuid = sqlx::query_scalar(
        "INSERT INTO linkedin_invitations( \
            workspace_id, contact_id, contact_version, sender_id, \
            canonical_member_id, public_identifier, linkedin_url, \
            note_draft, message_draft, reason, status, version, prepared_by_actor_id \
         ) VALUES($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'prepared', 1, $11) \
         RETURNING id",
    )
    .bind(w)
    .bind(contact_id)
    .bind(contact_version)
    .bind(sender_id)
    .bind(&canonical_member_id)
    .bind(&public_identifier)
    .bind(&linkedin_url)
    .bind(&note_draft)
    .bind(&message_draft)
    .bind(&reason)
    .bind(a.id)
    .fetch_one(&mut *t)
    .await?;

    let event_id = record_timeline_event(
        t,
        w,
        a.id,
        "linkedin.invitation_prepared",
        contact_id,
        json!({
            "invitation_id": invitation_id,
            "sender_id": sender_id,
            "canonical_member_id": canonical_member_id,
            "linkedin_url": linkedin_url,
            "status": "prepared",
            "version": 1,
            "revised": false,
            "has_note_draft": !note_draft.is_empty(),
            "has_message_draft": !message_draft.is_empty(),
            "manual_send_required": true,
        }),
    )
    .await?;

    sqlx::query(
        "UPDATE linkedin_invitations \
         SET prepared_event_id = $3, last_event_id = $3 \
         WHERE workspace_id = $1 AND id = $2",
    )
    .bind(w)
    .bind(invitation_id)
    .bind(event_id)
    .execute(&mut *t)
    .await?;

    let mut out = fetch_invitation_view(t, w, invitation_id).await?.to_json();
    out["event_id"] = json!(event_id);
    Ok(out)
}

async fn prepare_revise(t: &mut PgConnection, a: &Actor, v: &Value) -> Result<Value> {
    let w = a.workspace_id;
    let invitation_id = id(v, "id")?;
    let expected_version = version(v)?;
    ensure!(
        v.get("contact_id").is_none()
            && v.get("sender_id").is_none()
            && v.get("member_id").is_none(),
        "An invitation keeps its contact, sender and canonical member_id. Cancel it and prepare a new one."
    );

    let existing = sqlx::query(
        "SELECT contact_id, sender_id, canonical_member_id, public_identifier, \
                note_draft, message_draft, reason, status, version \
         FROM linkedin_invitations \
         WHERE workspace_id = $1 AND id = $2 AND version = $3",
    )
    .bind(w)
    .bind(invitation_id)
    .bind(expected_version)
    .fetch_one(&mut *t)
    .await?;

    let current_status: String = existing.get("status");
    ensure!(
        current_status == "prepared",
        "Only a prepared invitation can be revised"
    );
    let contact_id: Uuid = existing.get("contact_id");
    let sender_id: Uuid = existing.get("sender_id");
    let canonical_member_id: String = existing.get("canonical_member_id");

    let Some(elig) = load_contact_eligibility(t, w, contact_id).await? else {
        return Err(sqlx::Error::RowNotFound.into());
    };
    if v.get("contact_version").is_some() {
        let cv = positive_i64(v, "contact_version")?;
        ensure!(
            elig.version == cv,
            "Contact version changed. Refresh and retry."
        );
    }
    if let Some(reason) = elig.blocked_reason() {
        bail!("Contact is {reason}; LinkedIn invitation revision refused");
    }

    let stored_address: Option<String> = sqlx::query_scalar(
        "SELECT address FROM contact_addresses \
         WHERE workspace_id = $1 AND contact_id = $2 AND channel = 'linkedin'",
    )
    .bind(w)
    .bind(contact_id)
    .fetch_optional(&mut *t)
    .await?;
    if let Some(addr) = stored_address.as_deref()
        && let Some(addr_member_id) = canonicalize_linkedin_member_id(addr)
    {
        ensure!(
            addr_member_id == canonical_member_id,
            "Contact LinkedIn canonical member id changed since preparation; cancel and prepare a new invitation"
        );
    }

    let next_public =
        if let Some(raw_pub) = optional(v, "public_identifier", MAX_PUBLIC_IDENTIFIER_BYTES)? {
            if raw_pub.is_empty() {
                bail!("public_identifier cannot be empty");
            }
            let slug = normalize_linkedin_public_identifier(raw_pub)
                .ok_or_else(|| anyhow::anyhow!("Invalid LinkedIn public_identifier"))?;
            if let Some(addr) = stored_address.as_deref()
                && canonicalize_linkedin_member_id(addr).is_none()
                && let Some(addr_slug) = normalize_linkedin_public_identifier(addr)
            {
                ensure!(
                    addr_slug.eq_ignore_ascii_case(&slug),
                    "Supplied public_identifier does not match the contact's LinkedIn address"
                );
            }
            Some(slug)
        } else {
            existing.get("public_identifier")
        };

    let next_linkedin_url =
        build_linkedin_profile_url(&canonical_member_id, next_public.as_deref());
    let next_note = optional_note_draft(v)?.unwrap_or_else(|| existing.get("note_draft"));
    let next_message = optional(v, "message_draft", MAX_MESSAGE_DRAFT_BYTES)?
        .map(str::to_owned)
        .unwrap_or_else(|| existing.get("message_draft"));
    let next_reason = optional(v, "reason", MAX_REASON_BYTES)?
        .map(str::to_owned)
        .unwrap_or_else(|| existing.get("reason"));
    let next_version = expected_version + 1;

    let event_id = record_timeline_event(
        t,
        w,
        a.id,
        "linkedin.invitation_prepared",
        contact_id,
        json!({
            "invitation_id": invitation_id,
            "sender_id": sender_id,
            "canonical_member_id": canonical_member_id,
            "linkedin_url": next_linkedin_url,
            "status": "prepared",
            "version": next_version,
            "revised": true,
            "has_note_draft": !next_note.is_empty(),
            "has_message_draft": !next_message.is_empty(),
            "manual_send_required": true,
        }),
    )
    .await?;

    sqlx::query(
        "UPDATE linkedin_invitations \
         SET contact_version = $4, public_identifier = $5, linkedin_url = $6, \
             note_draft = $7, message_draft = $8, reason = $9, \
             version = version + 1, last_event_id = $10, updated_at = now() \
         WHERE workspace_id = $1 AND id = $2 AND version = $3 AND status = 'prepared'",
    )
    .bind(w)
    .bind(invitation_id)
    .bind(expected_version)
    .bind(elig.version)
    .bind(&next_public)
    .bind(&next_linkedin_url)
    .bind(&next_note)
    .bind(&next_message)
    .bind(&next_reason)
    .bind(event_id)
    .execute(&mut *t)
    .await?;

    let mut out = fetch_invitation_view(t, w, invitation_id).await?.to_json();
    out["event_id"] = json!(event_id);
    Ok(out)
}

fn resolve_prepare_identifiers(
    stored_address: &str,
    supplied_member: Option<&str>,
    supplied_public: Option<&str>,
) -> Result<(String, Option<String>)> {
    if let Some(addr_member_id) = canonicalize_linkedin_member_id(stored_address) {
        if let Some(raw_member) = supplied_member {
            let parsed = canonicalize_linkedin_member_id(raw_member)
                .ok_or_else(|| anyhow::anyhow!("Invalid canonical LinkedIn member_id"))?;
            ensure!(
                parsed == addr_member_id,
                "Supplied member_id does not match the contact's LinkedIn address"
            );
        }
        let public_identifier = match supplied_public {
            None => None,
            Some("") => bail!("public_identifier cannot be empty"),
            Some(raw_pub) => Some(
                normalize_linkedin_public_identifier(raw_pub)
                    .ok_or_else(|| anyhow::anyhow!("Invalid LinkedIn public_identifier"))?,
            ),
        };
        return Ok((addr_member_id, public_identifier));
    }

    let addr_slug = normalize_linkedin_public_identifier(stored_address).ok_or_else(|| {
        anyhow::anyhow!(
            "Contact LinkedIn address must be a canonical LinkedIn member id, profile URL, or public identifier"
        )
    })?;

    let raw_member = supplied_member.ok_or_else(|| {
        anyhow::anyhow!(
            "A canonical LinkedIn member_id (for example ACo...) is required when the contact's LinkedIn address is a profile URL or slug"
        )
    })?;
    let canonical_member_id = canonicalize_linkedin_member_id(raw_member)
        .ok_or_else(|| anyhow::anyhow!("Invalid canonical LinkedIn member_id"))?;

    if let Some(raw_pub) = supplied_public {
        ensure!(!raw_pub.is_empty(), "public_identifier cannot be empty");
        let parsed_pub = normalize_linkedin_public_identifier(raw_pub)
            .ok_or_else(|| anyhow::anyhow!("Invalid LinkedIn public_identifier"))?;
        ensure!(
            parsed_pub.eq_ignore_ascii_case(&addr_slug),
            "Supplied public_identifier does not match the contact's LinkedIn address"
        );
    }

    Ok((canonical_member_id, Some(addr_slug)))
}

// ---------------------------------------------------------------------------
// Command: linkedin_invitation_record (Human Owner Only)
// ---------------------------------------------------------------------------

async fn record(t: &mut PgConnection, a: &Actor, v: &Value) -> Result<Value> {
    ensure!(a.human, "Human authority required");
    let w = a.workspace_id;
    let invitation_id = id(v, "id")?;
    let expected_version = version(v)?;
    let next_status = string(v, "status", 20)?;
    ensure!(
        matches!(next_status, "sent" | "declined" | "cancelled" | "accepted"),
        "status must be sent, declined, cancelled, or accepted"
    );

    let occurred_at = match optional(v, "occurred_at", 64)? {
        Some(raw) if !raw.is_empty() => raw
            .parse::<DateTime<Utc>>()
            .map_err(|_| anyhow::anyhow!("occurred_at must be an RFC 3339 timestamp"))?,
        Some(_) => bail!("occurred_at cannot be empty"),
        None => Utc::now(),
    };
    let owner_note = optional(v, "note", MAX_OWNER_NOTE_BYTES)?;
    let provider_event_id = match optional(v, "provider_event_id", MAX_PROVIDER_EVENT_ID_BYTES)? {
        Some("") => bail!("provider_event_id cannot be empty"),
        Some(s) => {
            ensure!(
                next_status == "accepted",
                "provider_event_id is only allowed when recording accepted status"
            );
            Some(s.to_owned())
        }
        None => None,
    };

    let existing = sqlx::query(
        "SELECT contact_id, sender_id, canonical_member_id, status, version \
         FROM linkedin_invitations \
         WHERE workspace_id = $1 AND id = $2 AND version = $3",
    )
    .bind(w)
    .bind(invitation_id)
    .bind(expected_version)
    .fetch_one(&mut *t)
    .await?;

    let contact_id: Uuid = existing.get("contact_id");
    let sender_id: Uuid = existing.get("sender_id");
    let canonical_member_id: String = existing.get("canonical_member_id");
    let current_status: String = existing.get("status");

    match (current_status.as_str(), next_status) {
        ("prepared", "sent" | "cancelled" | "accepted")
        | ("sent", "accepted" | "declined" | "cancelled") => {}
        ("prepared", "declined") => bail!("Only a sent invitation can be marked declined"),
        _ => bail!("Invitation is already {current_status} and cannot transition to {next_status}"),
    }

    if matches!(next_status, "sent" | "accepted") {
        let Some(elig) = load_contact_eligibility(t, w, contact_id).await? else {
            return Err(sqlx::Error::RowNotFound.into());
        };
        if let Some(reason) = elig.blocked_reason() {
            bail!("Cannot record invitation as {next_status}: contact is {reason}");
        }
    }

    if next_status == "sent" {
        let stored_address: Option<String> = sqlx::query_scalar(
            "SELECT address FROM contact_addresses \
             WHERE workspace_id = $1 AND contact_id = $2 AND channel = 'linkedin'",
        )
        .bind(w)
        .bind(contact_id)
        .fetch_optional(&mut *t)
        .await?;
        if let Some(addr) = stored_address
            && let Some(addr_member_id) = canonicalize_linkedin_member_id(&addr)
        {
            ensure!(
                addr_member_id == canonical_member_id,
                "Contact LinkedIn canonical member id changed since preparation; cancel and prepare a new invitation"
            );
        }
    }

    let next_version = expected_version + 1;
    let event_kind = match next_status {
        "sent" => "linkedin.invitation_sent",
        "accepted" => "linkedin.invitation_accepted",
        "declined" => "linkedin.invitation_declined",
        "cancelled" => "linkedin.invitation_cancelled",
        _ => unreachable!(),
    };

    let mut detail = json!({
        "invitation_id": invitation_id,
        "sender_id": sender_id,
        "canonical_member_id": canonical_member_id,
        "status": next_status,
        "previous_status": current_status,
        "version": next_version,
        "source": "owner_recorded",
        "occurred_at": occurred_at,
    });
    if let Some(note) = owner_note.filter(|s| !s.is_empty()) {
        detail["note"] = json!(note);
    }
    if let Some(peid) = &provider_event_id {
        detail["provider_event_id"] = json!(peid);
    }

    let event_id = record_timeline_event(t, w, a.id, event_kind, contact_id, detail).await?;

    match next_status {
        "sent" => {
            sqlx::query(
                "UPDATE linkedin_invitations \
                 SET status = 'sent', version = version + 1, \
                     sent_at = $4, sent_by_actor_id = $5, last_recorded_by_actor_id = $5, \
                     owner_note = coalesce($6, owner_note), \
                     sent_event_id = $7, last_event_id = $7, updated_at = now() \
                 WHERE workspace_id = $1 AND id = $2 AND version = $3",
            )
            .bind(w)
            .bind(invitation_id)
            .bind(expected_version)
            .bind(occurred_at)
            .bind(a.id)
            .bind(owner_note)
            .bind(event_id)
            .execute(&mut *t)
            .await?;
        }
        "accepted" => {
            sqlx::query(
                "UPDATE linkedin_invitations \
                 SET status = 'accepted', version = version + 1, \
                     accepted_at = $4, accepted_source = 'owner_recorded', \
                     accepted_provider_event_id = $5, \
                     last_recorded_by_actor_id = $6, \
                     owner_note = coalesce($7, owner_note), \
                     accepted_event_id = $8, last_event_id = $8, updated_at = now() \
                 WHERE workspace_id = $1 AND id = $2 AND version = $3",
            )
            .bind(w)
            .bind(invitation_id)
            .bind(expected_version)
            .bind(occurred_at)
            .bind(&provider_event_id)
            .bind(a.id)
            .bind(owner_note)
            .bind(event_id)
            .execute(&mut *t)
            .await?;
        }
        "declined" | "cancelled" => {
            sqlx::query(
                "UPDATE linkedin_invitations \
                 SET status = $4, version = version + 1, \
                     decided_at = $5, last_recorded_by_actor_id = $6, \
                     owner_note = coalesce($7, owner_note), \
                     outcome_event_id = $8, last_event_id = $8, updated_at = now() \
                 WHERE workspace_id = $1 AND id = $2 AND version = $3",
            )
            .bind(w)
            .bind(invitation_id)
            .bind(expected_version)
            .bind(next_status)
            .bind(occurred_at)
            .bind(a.id)
            .bind(owner_note)
            .bind(event_id)
            .execute(&mut *t)
            .await?;
        }
        _ => unreachable!(),
    }

    let mut out = fetch_invitation_view(t, w, invitation_id).await?.to_json();
    out["event_id"] = json!(event_id);
    Ok(out)
}

// ---------------------------------------------------------------------------
// Command: linkedin_connection_list (MCP & Owner Read)
// ---------------------------------------------------------------------------

async fn list(t: &mut PgConnection, a: &Actor, v: &Value) -> Result<Value> {
    let w = a.workspace_id;
    let limit = v["limit"].as_i64().unwrap_or(25).clamp(1, 100);
    let contact_filter = optional_uuid_arg(v, "contact_id")?;
    let sender_filter = optional_uuid_arg(v, "sender_id")?;
    let after_id = optional_uuid_arg(v, "after_id")?;
    let status_filter = optional(v, "status", 20)?;
    ensure!(
        matches!(
            status_filter,
            None | Some("prepared" | "sent" | "accepted" | "declined" | "cancelled")
        ),
        "Invalid status filter"
    );

    let rows: Vec<InvitationViewRow> = sqlx::query_as(AssertSqlSafe(format!(
        "{INVITATION_SELECT} \
         WHERE i.workspace_id = $1 \
           AND ($2::uuid IS NULL OR i.contact_id = $2) \
           AND ($3::uuid IS NULL OR i.sender_id = $3) \
           AND ($4::text IS NULL OR i.status = $4) \
           AND ($5::uuid IS NULL OR i.id > $5) \
         ORDER BY i.id LIMIT $6"
    )))
    .bind(w)
    .bind(contact_filter)
    .bind(sender_filter)
    .bind(status_filter)
    .bind(after_id)
    .bind(limit)
    .fetch_all(t)
    .await?;

    let items: Vec<Value> = rows.iter().map(InvitationViewRow::to_json).collect();
    let next_after_id = items.last().map(|x| x["id"].clone());
    let webhook_ingestion = if RELATION_INGESTION_ACTIVE.load(Ordering::Relaxed) {
        "unipile_v2"
    } else {
        "disabled"
    };
    Ok(json!({
        "after_id": next_after_id,
        "webhook_ingestion": webhook_ingestion,
        "automated_invitations": false,
        "connections": items,
    }))
}

// ---------------------------------------------------------------------------
// Signed Unipile V2 Relation Webhook (`POST /webhooks/unipile/relations`)
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct WebhookReply {
    pub status: StatusCode,
    pub body: Value,
}

impl IntoResponse for WebhookReply {
    fn into_response(self) -> Response {
        (self.status, Json(self.body)).into_response()
    }
}

#[derive(Debug)]
enum ParsedRelationWebhook {
    RelationNew {
        provider_event_id: Option<String>,
        dedup_key: String,
        provider_account_id: String,
        canonical_member_id: String,
        occurred_at: DateTime<Utc>,
    },
    Ignored,
}

pub(crate) async fn ingest_relation_webhook(
    db: &PgPool,
    config: &RelationWebhookConfig,
    headers: &HeaderMap,
    raw_body: &[u8],
    now: DateTime<Utc>,
) -> WebhookReply {
    if !config.is_active() {
        return WebhookReply {
            status: StatusCode::SERVICE_UNAVAILABLE,
            body: json!({"error": "Unipile relation webhook is disabled"}),
        };
    }
    if raw_body.len() > MAX_BODY_BYTES {
        return WebhookReply {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            body: json!({"error": "Payload too large"}),
        };
    }
    let Some(secret) = config.webhook_secret.as_deref() else {
        return WebhookReply {
            status: StatusCode::SERVICE_UNAVAILABLE,
            body: json!({"error": "Unipile relation webhook is disabled"}),
        };
    };
    if authenticate_relation_signature(secret, config.max_skew_secs, headers, raw_body, now)
        .is_err()
    {
        return WebhookReply {
            status: StatusCode::UNAUTHORIZED,
            body: json!({"error": "Relation webhook authentication failed"}),
        };
    }

    let parsed = match parse_relation_webhook(raw_body, now) {
        Ok(ev) => ev,
        Err(msg) => {
            return WebhookReply {
                status: StatusCode::BAD_REQUEST,
                body: json!({"error": msg}),
            };
        }
    };

    let ParsedRelationWebhook::RelationNew {
        provider_event_id,
        dedup_key,
        provider_account_id,
        canonical_member_id,
        occurred_at,
    } = parsed
    else {
        return WebhookReply {
            status: StatusCode::OK,
            body: json!({"ok": true, "outcome": "ignored"}),
        };
    };

    match process_relation_new(
        db,
        provider_event_id.as_deref(),
        &dedup_key,
        &provider_account_id,
        &canonical_member_id,
        occurred_at,
    )
    .await
    {
        Ok(outcome) => WebhookReply {
            status: StatusCode::OK,
            body: json!({"ok": true, "outcome": outcome.as_str()}),
        },
        Err(_) => {
            eprintln!("unipile relation webhook persistence failed (details withheld)");
            WebhookReply {
                status: StatusCode::SERVICE_UNAVAILABLE,
                body: json!({"error": "Temporary persistence error"}),
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RelationOutcome {
    Processed,
    Duplicate,
    Unmatched,
    Ignored,
}

impl RelationOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Processed => "processed",
            Self::Duplicate => "duplicate",
            Self::Unmatched => "unmatched",
            Self::Ignored => "ignored",
        }
    }
}

fn single_header<'a>(
    headers: &'a HeaderMap,
    name: &str,
) -> std::result::Result<Option<&'a str>, &'static str> {
    let mut values = headers.get_all(name).iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err("duplicate header");
    }
    let text = first.to_str().map_err(|_| "non-utf8 header")?;
    Ok(Some(text))
}

fn prevalidate_signature_syntax(
    header_value: &str,
    now: DateTime<Utc>,
    max_skew_secs: i64,
) -> std::result::Result<(), &'static str> {
    if header_value.is_empty() || header_value.len() > 512 {
        return Err("invalid signature header length");
    }
    let mut t_str: Option<&str> = None;
    let mut v0_hex: Option<&str> = None;
    for part in header_value.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err("empty signature part");
        }
        let (k, v) = part
            .split_once('=')
            .ok_or("malformed signature component")?;
        let (k, v) = (k.trim(), v.trim());
        match k {
            "t" if t_str.replace(v).is_some() => return Err("duplicate timestamp"),
            "v0" if v0_hex.replace(v).is_some() => return Err("duplicate v0 digest"),
            _ => {}
        }
    }
    let t_str = t_str.ok_or("missing timestamp")?;
    let v0_hex = v0_hex.ok_or("missing v0 digest")?;
    if t_str.is_empty() || !t_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err("invalid timestamp syntax");
    }
    if v0_hex.len() != 64 || !v0_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalid v0 digest syntax");
    }
    let ts: i64 = t_str.parse().map_err(|_| "timestamp parse error")?;
    let skew = now
        .timestamp()
        .checked_sub(ts)
        .ok_or("timestamp overflow")?
        .saturating_abs();
    if skew > max_skew_secs {
        return Err("timestamp outside skew window");
    }
    Ok(())
}

fn authenticate_relation_signature(
    secret: &str,
    max_skew_secs: i64,
    headers: &HeaderMap,
    raw_body: &[u8],
    now: DateTime<Utc>,
) -> std::result::Result<(), &'static str> {
    let sig = single_header(headers, "unipile-signature")?.ok_or("missing signature")?;
    prevalidate_signature_syntax(sig, now, max_skew_secs)?;
    crate::unipile::verify_unipile_signature(secret, sig, raw_body, now, max_skew_secs)
        .map_err(|_| "signature mismatch")?;
    Ok(())
}

fn json_contains_nul(value: &Value) -> bool {
    match value {
        Value::String(s) => s.contains('\0'),
        Value::Array(items) => items.iter().any(json_contains_nul),
        Value::Object(map) => map
            .iter()
            .any(|(k, v)| k.contains('\0') || json_contains_nul(v)),
        _ => false,
    }
}

fn non_empty_str(value: Option<&Value>, max_bytes: usize) -> Option<&str> {
    let s = value?.as_str()?.trim();
    if s.is_empty() || s.len() > max_bytes || s.contains('\0') {
        return None;
    }
    Some(s)
}

fn parse_optional_timestamp(
    value: Option<&Value>,
) -> std::result::Result<Option<DateTime<Utc>>, &'static str> {
    let Some(v) = value else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let parsed = DateTime::parse_from_rfc3339(trimmed)
            .map(|dt| dt.with_timezone(&Utc))
            .map_err(|_| "Invalid RFC 3339 timestamp")?;
        return Ok(Some(parsed));
    }
    if let Some(num) = v.as_i64() {
        let dt = if num.abs() >= 1_000_000_000_000 {
            DateTime::from_timestamp_millis(num)
        } else {
            DateTime::from_timestamp(num, 0)
        }
        .ok_or("Invalid Unix timestamp")?;
        return Ok(Some(dt));
    }
    Err("Invalid timestamp field")
}

/// Parse an official Unipile V2 Event Object (`type`, `account_id`, `payload` object, optional
/// `id`, `account_provider`, `created_at`). Extracts ONLY sanitized routing/dedup metadata and
/// a verified canonical LinkedIn member ID; never retains profile fields or raw payloads.
fn parse_relation_webhook(
    raw_body: &[u8],
    now: DateTime<Utc>,
) -> std::result::Result<ParsedRelationWebhook, &'static str> {
    if raw_body.contains(&0) {
        return Err("Payload contains NUL byte");
    }
    let root_val: Value = serde_json::from_slice(raw_body).map_err(|_| "Invalid JSON payload")?;
    if json_contains_nul(&root_val) {
        return Err("Payload contains NUL character");
    }
    let root = root_val
        .as_object()
        .ok_or("Webhook body must be a JSON object")?;

    let event_type = non_empty_str(root.get("type"), 100).ok_or("Missing Unipile V2 type")?;
    let provider_account_id =
        non_empty_str(root.get("account_id"), 200).ok_or("Missing account_id")?;
    let payload = root
        .get("payload")
        .and_then(Value::as_object)
        .ok_or("Missing Unipile V2 payload object")?;

    let provider_event_id = match root.get("id") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            non_empty_str(Some(v), MAX_PROVIDER_EVENT_ID_BYTES)
                .ok_or("Invalid event id")?
                .to_owned(),
        ),
    };

    if !event_type.eq_ignore_ascii_case("relation.new") {
        return Ok(ParsedRelationWebhook::Ignored);
    }

    if let Some(provider_val) = root.get("account_provider")
        && !provider_val.is_null()
    {
        let provider = non_empty_str(Some(provider_val), 64).ok_or("Invalid account_provider")?;
        if !provider.eq_ignore_ascii_case("LINKEDIN") {
            return Ok(ParsedRelationWebhook::Ignored);
        }
    }

    let relation_obj = payload
        .get("relation")
        .and_then(Value::as_object)
        .unwrap_or(payload);
    let user_obj = relation_obj
        .get("user")
        .and_then(Value::as_object)
        .or_else(|| payload.get("user").and_then(Value::as_object));

    // Extract canonical LinkedIn member ID strictly from documented V2 User Relation identifier
    // fields. Mutable slugs (`public_identifier`), URLs, names, and emails are never used.
    let mut canonical_ids = BTreeSet::new();
    for container in [Some(relation_obj), Some(payload), user_obj]
        .into_iter()
        .flatten()
    {
        for field in ["member_id", "provider_id", "user_id", "id"] {
            if let Some(raw_val) = non_empty_str(container.get(field), 160)
                && let Some(canon) = canonicalize_linkedin_member_id(raw_val)
            {
                canonical_ids.insert(canon);
            }
        }
    }

    if canonical_ids.len() != 1 {
        return Ok(ParsedRelationWebhook::Ignored);
    }
    let canonical_member_id = canonical_ids.into_iter().next().unwrap();

    let occurred_at = parse_optional_timestamp(relation_obj.get("created_at"))?
        .or(parse_optional_timestamp(payload.get("created_at"))?)
        .or(parse_optional_timestamp(payload.get("connected_at"))?)
        .or(parse_optional_timestamp(root.get("created_at"))?)
        .unwrap_or(now);

    let dedup_key = match provider_event_id.as_deref() {
        Some(eid) => format!("evt:{eid}"),
        None => format!("body:{}", hex::encode(Sha256::digest(raw_body))),
    };

    Ok(ParsedRelationWebhook::RelationNew {
        provider_event_id,
        dedup_key,
        provider_account_id: provider_account_id.to_owned(),
        canonical_member_id,
        occurred_at,
    })
}

async fn resolve_active_linkedin_account(
    t: &mut PgConnection,
    provider_account_id: &str,
) -> Result<Option<(Uuid, Uuid)>> {
    let row = sqlx::query(
        "SELECT u.workspace_id, u.sender_id \
         FROM unipile_accounts u \
         JOIN sender_accounts s \
           ON s.workspace_id = u.workspace_id AND s.id = u.sender_id \
         WHERE u.provider_account_id = $1 \
           AND u.disconnected_at IS NULL \
           AND u.status NOT IN ('disconnected', 'deleted') \
           AND s.channel = 'linkedin'",
    )
    .bind(provider_account_id)
    .fetch_optional(t)
    .await?;

    Ok(row.map(|r| (r.get("workspace_id"), r.get("sender_id"))))
}

async fn ensure_relation_system_actor(t: &mut PgConnection, workspace_id: Uuid) -> Result<Uuid> {
    for name in [
        RELATION_SYSTEM_ACTOR_NAME,
        FALLBACK_RELATION_SYSTEM_ACTOR_NAME,
    ] {
        if let Some(actor_id) = sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM actors \
             WHERE workspace_id = $1 AND name = $2 AND human AND NOT enabled",
        )
        .bind(workspace_id)
        .bind(name)
        .fetch_optional(&mut *t)
        .await?
        {
            return Ok(actor_id);
        }
        let key_hash = Sha256::digest(
            format!("relations-disabled:{}:{}", workspace_id, Uuid::new_v4()).as_bytes(),
        )
        .to_vec();
        if let Some(actor_id) = sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO actors(workspace_id, name, key_hash, human, enabled, can_write, can_publish, send_mode) \
             VALUES($1, $2, $3, true, false, false, false, 'deny') \
             ON CONFLICT (workspace_id, name) DO NOTHING RETURNING id",
        )
        .bind(workspace_id)
        .bind(name)
        .bind(key_hash)
        .fetch_optional(&mut *t)
        .await?
        {
            return Ok(actor_id);
        }
    }
    let fallback_name = format!(
        "Unipile relations {}",
        &Uuid::new_v4().simple().to_string()[..8]
    );
    let key_hash = Sha256::digest(
        format!("relations-disabled:{}:{}", workspace_id, Uuid::new_v4()).as_bytes(),
    )
    .to_vec();
    let actor_id = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO actors(workspace_id, name, key_hash, human, enabled, can_write, can_publish, send_mode) \
         VALUES($1, $2, $3, true, false, false, false, 'deny') RETURNING id",
    )
    .bind(workspace_id)
    .bind(fallback_name)
    .bind(key_hash)
    .fetch_one(t)
    .await?;
    Ok(actor_id)
}

async fn process_relation_new(
    db: &PgPool,
    provider_event_id: Option<&str>,
    dedup_key: &str,
    provider_account_id: &str,
    canonical_member_id: &str,
    occurred_at: DateTime<Utc>,
) -> Result<RelationOutcome> {
    let mut lookup_conn = db.acquire().await?;
    let Some((workspace_id, _)) =
        resolve_active_linkedin_account(&mut lookup_conn, provider_account_id).await?
    else {
        return Ok(RelationOutcome::Unmatched);
    };
    drop(lookup_conn);

    let mut tx = db.begin().await?;
    let t = &mut *tx;
    fence(t, workspace_id).await?;

    // Re-verify account binding inside the workspace commit fence to avoid disconnect races.
    let Some((locked_ws, sender_id)) =
        resolve_active_linkedin_account(t, provider_account_id).await?
    else {
        tx.rollback().await?;
        return Ok(RelationOutcome::Unmatched);
    };
    if locked_ws != workspace_id {
        tx.rollback().await?;
        return Ok(RelationOutcome::Unmatched);
    }

    // Deduplicate exact webhook retries or replayed provider event IDs within this workspace.
    let already_seen: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM linkedin_relation_events \
         WHERE workspace_id = $1 \
           AND (dedup_key = $2 OR ($3::text IS NOT NULL AND provider_event_id = $3)))",
    )
    .bind(workspace_id)
    .bind(dedup_key)
    .bind(provider_event_id)
    .fetch_one(&mut *t)
    .await?;
    if already_seen {
        tx.rollback().await?;
        return Ok(RelationOutcome::Duplicate);
    }

    // Match ONLY an existing sent (or already accepted, for idempotent dedup) invitation for
    // this exact workspace, LinkedIn sender account, and canonical member ID.
    let invitation = sqlx::query(
        "SELECT id, contact_id, status, version \
         FROM linkedin_invitations \
         WHERE workspace_id = $1 \
           AND sender_id = $2 \
           AND canonical_member_id = $3 \
           AND status IN ('sent', 'accepted') \
         LIMIT 1 FOR UPDATE",
    )
    .bind(workspace_id)
    .bind(sender_id)
    .bind(canonical_member_id)
    .fetch_optional(&mut *t)
    .await?;

    let Some(invitation) = invitation else {
        // Unrelated profile, un-sent draft, or declined/cancelled invitation: discard with zero DB writes.
        tx.rollback().await?;
        return Ok(RelationOutcome::Unmatched);
    };

    let invitation_id: Uuid = invitation.get("id");
    let contact_id: Uuid = invitation.get("contact_id");
    let status: String = invitation.get("status");
    let current_version: i64 = invitation.get("version");

    if status == "accepted" {
        sqlx::query(
            "INSERT INTO linkedin_relation_events( \
                workspace_id, dedup_key, provider_event_id, event_type, \
                sender_id, invitation_id, contact_id, outcome, occurred_at, crm_event_id \
             ) VALUES($1, $2, $3, 'relation.new', $4, $5, $6, 'already_accepted', $7, NULL) \
             ON CONFLICT (workspace_id, dedup_key) DO NOTHING",
        )
        .bind(workspace_id)
        .bind(dedup_key)
        .bind(provider_event_id)
        .bind(sender_id)
        .bind(invitation_id)
        .bind(contact_id)
        .bind(occurred_at)
        .execute(&mut *t)
        .await?;
        tx.commit().await?;
        return Ok(RelationOutcome::Duplicate);
    }

    // Verify contact has not been reassigned to a different canonical LinkedIn member ID.
    let stored_address: Option<String> = sqlx::query_scalar(
        "SELECT address FROM contact_addresses \
         WHERE workspace_id = $1 AND contact_id = $2 AND channel = 'linkedin'",
    )
    .bind(workspace_id)
    .bind(contact_id)
    .fetch_optional(&mut *t)
    .await?;
    if let Some(addr) = stored_address
        && let Some(addr_member_id) = canonicalize_linkedin_member_id(&addr)
        && addr_member_id != canonical_member_id
    {
        tx.rollback().await?;
        return Ok(RelationOutcome::Unmatched);
    }

    let Some(elig) = load_contact_eligibility(t, workspace_id, contact_id).await? else {
        tx.rollback().await?;
        return Ok(RelationOutcome::Unmatched);
    };

    let system_actor_id = ensure_relation_system_actor(t, workspace_id).await?;

    if let Some(block_reason) = elig.blocked_reason() {
        let mut detail = json!({
            "invitation_id": invitation_id,
            "sender_id": sender_id,
            "canonical_member_id": canonical_member_id,
            "status": "sent",
            "reason": block_reason,
            "source": "unipile_webhook",
            "occurred_at": occurred_at,
        });
        if let Some(peid) = provider_event_id {
            detail["provider_event_id"] = json!(peid);
        }
        let crm_event_id = record_timeline_event(
            t,
            workspace_id,
            system_actor_id,
            "linkedin.invitation_acceptance_suppressed",
            contact_id,
            detail,
        )
        .await?;

        sqlx::query(
            "UPDATE linkedin_invitations \
             SET last_event_id = $3, updated_at = now() \
             WHERE workspace_id = $1 AND id = $2",
        )
        .bind(workspace_id)
        .bind(invitation_id)
        .bind(crm_event_id)
        .execute(&mut *t)
        .await?;

        sqlx::query(
            "INSERT INTO linkedin_relation_events( \
                workspace_id, dedup_key, provider_event_id, event_type, \
                sender_id, invitation_id, contact_id, outcome, occurred_at, crm_event_id \
             ) VALUES($1, $2, $3, 'relation.new', $4, $5, $6, 'suppressed', $7, $8)",
        )
        .bind(workspace_id)
        .bind(dedup_key)
        .bind(provider_event_id)
        .bind(sender_id)
        .bind(invitation_id)
        .bind(contact_id)
        .bind(occurred_at)
        .bind(crm_event_id)
        .execute(&mut *t)
        .await?;

        tx.commit().await?;
        return Ok(RelationOutcome::Ignored);
    }

    let next_version = current_version + 1;
    let mut detail = json!({
        "invitation_id": invitation_id,
        "sender_id": sender_id,
        "canonical_member_id": canonical_member_id,
        "status": "accepted",
        "previous_status": "sent",
        "version": next_version,
        "source": "unipile_webhook",
        "occurred_at": occurred_at,
    });
    if let Some(peid) = provider_event_id {
        detail["provider_event_id"] = json!(peid);
    }

    let crm_event_id = record_timeline_event(
        t,
        workspace_id,
        system_actor_id,
        "linkedin.invitation_accepted",
        contact_id,
        detail,
    )
    .await?;

    sqlx::query(
        "UPDATE linkedin_invitations \
         SET status = 'accepted', version = version + 1, \
             accepted_at = $3, accepted_source = 'unipile_webhook', \
             accepted_provider_event_id = $4, \
             accepted_event_id = $5, last_event_id = $5, updated_at = now() \
         WHERE workspace_id = $1 AND id = $2 AND status = 'sent'",
    )
    .bind(workspace_id)
    .bind(invitation_id)
    .bind(occurred_at)
    .bind(provider_event_id)
    .bind(crm_event_id)
    .execute(&mut *t)
    .await?;

    sqlx::query(
        "INSERT INTO linkedin_relation_events( \
            workspace_id, dedup_key, provider_event_id, event_type, \
            sender_id, invitation_id, contact_id, outcome, occurred_at, crm_event_id \
         ) VALUES($1, $2, $3, 'relation.new', $4, $5, $6, 'accepted', $7, $8)",
    )
    .bind(workspace_id)
    .bind(dedup_key)
    .bind(provider_event_id)
    .bind(sender_id)
    .bind(invitation_id)
    .bind(contact_id)
    .bind(occurred_at)
    .bind(crm_event_id)
    .execute(&mut *t)
    .await?;

    tx.commit().await?;
    Ok(RelationOutcome::Processed)
}

#[cfg(test)]
#[path = "connections_test.rs"]
mod tests;
