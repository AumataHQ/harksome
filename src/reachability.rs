//! Contact email reachability, Twenty missing-email separation, safe LinkedIn backfill, and
//! owner-only review/remediation MCP tools.
//!
//! Safety invariants:
//! - Missing-email placeholders (`@no-email.invalid`) are tracked separately from global
//!   suppression (`contacts.suppressed`) in `contact_reachability_state` and via [`missing_email`].
//! - Global opt-outs, unsubscribes, bounces, complaints, `ses_suppressions`, `dispatch_guards`,
//!   and post-import suppressions are strictly protected; contacts are never unsuppressed by
//!   guessing or without explicit owner confirmation and positive Twenty missing-email provenance.
//! - LinkedIn backfills from Twenty `contact.created` `detail.profile.linkedinLinkPrimaryLinkUrl`
//!   validate strict canonical `https://www.linkedin.com/in/<slug>/` URLs, never overwrite
//!   existing `contact_addresses`, reject workspace-wide collisions, bump `contacts.version`,
//!   cancel/invalidate stale pending outreach, and audit every change in `events`.
//! - Never enables outreach, payments, or external network connections.

use crate::Actor;
use anyhow::{Result, bail, ensure};
use chrono::{DateTime, Utc};
use rmcp::model::Tool;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool, Row};
use url::Url;
use uuid::Uuid;

/// Exact placeholder domain assigned to contacts imported without a real email address.
pub const MISSING_EMAIL_DOMAIN: &str = "no-email.invalid";

/// Tool names exposed by [`tools`] and dispatched by [`run`].
#[cfg(test)]
pub const TOOLS: [&str; 4] = [
    "reachability_report",
    "reachability_release_hold",
    "reachability_replace_email",
    "reachability_backfill_linkedin",
];

const MAX_LINKEDIN_URL_BYTES: usize = 320;
const MAX_LINKEDIN_SLUG_BYTES: usize = 120;
const MAX_REASON_BYTES: usize = 500;

const CATEGORIES: [&str; 8] = [
    "all",
    "missing_only_hold",
    "protected_opt_out",
    "placeholder_unproven",
    "email_unavailable",
    "linkedin_backfill_candidates",
    "linkedin_backfill_collisions",
    "remediated",
];

/// Returns `true` when `email` is blank or uses the exact `@no-email.invalid` placeholder domain
/// (with optional single trailing DNS dot).
///
/// Other RFC 2606 `.invalid` domains (such as `@example.invalid` used in simulated/test mailboxes)
/// return `false` so delivery-path guards block missing-email placeholders without breaking
/// non-placeholder test addresses.
pub fn missing_email(email: &str) -> bool {
    let trimmed = email.trim();
    if trimmed.is_empty() {
        return true;
    }
    let Some((_local, domain)) = trimmed.split_once('@') else {
        return false;
    };
    if domain.contains('@') {
        return false;
    }
    let domain = domain.strip_suffix('.').unwrap_or(domain);
    domain.eq_ignore_ascii_case(MISSING_EMAIL_DOMAIN)
}

fn is_canonical_linkedin_member_id(slug: &str) -> bool {
    let valid_prefix = slug.starts_with("ACo")
        || slug.starts_with("ACw")
        || slug.starts_with("ADo")
        || slug.starts_with("AE");
    valid_prefix
        && (6..=128).contains(&slug.len())
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// Strictly validate and canonicalize a personal LinkedIn `/in/<slug>` URL from
/// `https://(www.)linkedin.com/in/<slug>` or `(www.)linkedin.com/in/<slug>` into
/// `https://www.linkedin.com/in/<slug>/`.
///
/// Rejects `http://`, userinfo credentials, explicit ports, query strings, fragments,
/// company/non-profile paths, `me`, traversal segments, non-ASCII, and bare non-URL words.
pub fn canonicalize_linkedin_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_LINKEDIN_URL_BYTES
        || !trimmed.is_ascii()
        || trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f)
        || trimmed.contains(['?', '#'])
    {
        return None;
    }

    let slug_raw = if let Some((_scheme, after_scheme)) = trimmed.split_once("://") {
        let authority = after_scheme.split('/').next()?;
        if authority.contains(':') || authority.contains('@') {
            return None;
        }
        let url = Url::parse(trimmed).ok()?;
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
    } else {
        let (host, path_rest) = trimmed.split_once('/')?;
        let host_lower = host.to_ascii_lowercase();
        if host_lower != "linkedin.com" && host_lower != "www.linkedin.com" {
            return None;
        }
        let rest = path_rest.strip_prefix("in/")?;
        rest.strip_suffix('/').unwrap_or(rest).to_owned()
    };

    if slug_raw.is_empty()
        || slug_raw.len() > MAX_LINKEDIN_SLUG_BYTES
        || slug_raw.contains('/')
        || slug_raw.contains("..")
        || slug_raw.starts_with('.')
        || slug_raw.ends_with('.')
        || slug_raw.eq_ignore_ascii_case("me")
        || !slug_raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return None;
    }

    let canonical_slug = if is_canonical_linkedin_member_id(&slug_raw) {
        slug_raw
    } else {
        slug_raw.to_ascii_lowercase()
    };
    Some(format!("https://www.linkedin.com/in/{canonical_slug}/"))
}

/// Extract a lowercase LinkedIn identifier key for conservative collision detection against
/// canonical URLs, legacy URLs, URNs, or bare slugs stored in `contact_addresses`.
#[cfg(test)]
pub fn linkedin_slug_key(raw: &str) -> Option<String> {
    if let Some(canon) = canonicalize_linkedin_url(raw) {
        let slug = canon
            .strip_prefix("https://www.linkedin.com/in/")?
            .strip_suffix('/')?;
        return Some(slug.to_ascii_lowercase());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some((_, rest)) = lower.split_once("linkedin.com/in/") {
        let slug = rest.split(['?', '#', '/']).next().unwrap_or("");
        return (!slug.is_empty()).then(|| slug.to_owned());
    }
    let stripped = trimmed
        .strip_prefix("urn:li:fsd_profile:")
        .or_else(|| trimmed.strip_prefix("urn:li:fs_miniProfile:"))
        .unwrap_or(trimmed)
        .trim_end_matches('/');
    if !stripped.is_empty() && !stripped.contains('/') && !stripped.contains(' ') {
        return Some(stripped.to_ascii_lowercase());
    }
    Some(lower)
}

#[cfg(test)]
fn non_empty_json_str<'a>(obj: &'a Value, key: &str) -> Option<&'a str> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
fn is_twenty_source_tag(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("twenty") else {
        return false;
    };
    let rest = rest
        .strip_prefix("_crm")
        .or_else(|| rest.strip_prefix("-crm"))
        .or_else(|| rest.strip_prefix("crm"))
        .unwrap_or(rest);
    rest.is_empty() || !rest.as_bytes()[0].is_ascii_alphanumeric()
}

/// Returns `true` when `detail` proves a Twenty CRM `contact.created` event with a structured
/// `profile` object. Rejects any explicit non-Twenty source/provider/import_source.
#[cfg(test)]
pub fn is_twenty_created_detail(detail: &Value) -> bool {
    if !detail.is_object() {
        return false;
    }
    let Some(profile) = detail.get("profile").filter(|v| v.is_object()) else {
        return false;
    };
    let explicit_source = non_empty_json_str(detail, "source")
        .or_else(|| non_empty_json_str(detail, "provider"))
        .or_else(|| non_empty_json_str(detail, "import_source"))
        .or_else(|| non_empty_json_str(detail, "origin"))
        .or_else(|| non_empty_json_str(profile, "source"))
        .or_else(|| non_empty_json_str(profile, "provider"));
    if let Some(src) = explicit_source {
        return is_twenty_source_tag(src);
    }
    non_empty_json_str(detail, "twenty_id").is_some()
        || non_empty_json_str(detail, "twentyId").is_some()
        || non_empty_json_str(profile, "twenty_id").is_some()
        || non_empty_json_str(profile, "twentyId").is_some()
        || profile.get("linkedinLinkPrimaryLinkUrl").is_some()
        || profile.get("emailsPrimaryEmail").is_some()
}

/// Extract and canonicalize `detail.profile.linkedinLinkPrimaryLinkUrl` from a proven Twenty
/// `contact.created` event detail object.
#[cfg(test)]
pub fn extract_twenty_linkedin_url(detail: &Value) -> Option<String> {
    if !is_twenty_created_detail(detail) {
        return None;
    }
    let raw = detail
        .get("profile")
        .and_then(|p| p.get("linkedinLinkPrimaryLinkUrl"))
        .and_then(Value::as_str)?;
    canonicalize_linkedin_url(raw)
}

/// MCP tools for reachability reporting and owner-only review/remediation.
/// Every tool enforces strict JSON Schema with `additionalProperties: false`.
pub fn tools() -> Vec<Tool> {
    let uuid = json!({"type": "string", "format": "uuid"});
    let key = json!({
        "type": "string",
        "minLength": 1,
        "maxLength": 128,
        "description": "New unique key per intended change. Reuse only to retry the exact same request."
    });
    let version = json!({
        "type": "integer",
        "minimum": 1,
        "description": "Current contact version from reachability_report or contact_context."
    });
    let reason = json!({
        "type": "string",
        "minLength": 1,
        "maxLength": MAX_REASON_BYTES,
        "description": "Audit note explaining the owner's verification."
    });

    [
        (
            "reachability_report",
            "Read-only audit of contact email reachability: distinguishes missing placeholder emails (@no-email.invalid) from opt-out suppressions, reports Twenty provenance and opt-out blockers, and checks LinkedIn backfill readiness or collisions. Continue with after_id.",
            json!({
                "contact_id": uuid,
                "category": {
                    "type": "string",
                    "enum": CATEGORIES,
                    "default": "all"
                },
                "after_id": uuid,
                "limit": {"type": "integer", "minimum": 1, "maximum": 100, "default": 25}
            }),
            vec![],
        ),
        (
            "reachability_release_hold",
            "Owner-only. Safely release a missing-email-only suppression hold after confirming positive Twenty @no-email.invalid provenance and zero opt-out, bounce, complaint, or post-import suppression blockers. Keeps email_unavailable true while @no-email.invalid remains so email delivery stays blocked. Never enables outreach.",
            json!({
                "request_id": key,
                "contact_id": uuid,
                "version": version,
                "confirm": {
                    "type": "boolean",
                    "description": "Must be true to confirm releasing a verified missing-email-only hold."
                },
                "reason": reason
            }),
            vec!["request_id", "contact_id", "version", "confirm", "reason"],
        ),
        (
            "reachability_replace_email",
            "Owner-only. Replace a contact's @no-email.invalid placeholder email with a verified real email address. Preserves contacts.suppressed and all opt-outs by default; set release_missing_only_hold and confirm both true only to also release a verified Twenty missing-only hold with zero opt-out blockers. Never overwrites a non-placeholder email and never enables outreach.",
            json!({
                "request_id": key,
                "contact_id": uuid,
                "version": version,
                "email": {
                    "type": "string",
                    "minLength": 3,
                    "maxLength": 320,
                    "description": "Verified real replacement email address (must not use @no-email.invalid)."
                },
                "reason": reason,
                "release_missing_only_hold": {
                    "type": "boolean",
                    "default": false,
                    "description": "When true (with confirm=true), also release a verified missing-email-only suppression hold if zero opt-out blockers exist."
                },
                "confirm": {
                    "type": "boolean",
                    "default": false,
                    "description": "Must be true when release_missing_only_hold is true."
                }
            }),
            vec!["request_id", "contact_id", "version", "email", "reason"],
        ),
        (
            "reachability_backfill_linkedin",
            "Owner-only. Safely backfill a valid canonical LinkedIn contact_addresses entry from a contact's matching Twenty contact.created detail.profile.linkedinLinkPrimaryLinkUrl. Never overwrites existing addresses, rejects ambiguous workspace collisions, bumps contact version, audits in events, and keeps outreach disabled.",
            json!({
                "request_id": key,
                "contact_id": uuid,
                "version": version,
                "reason": reason
            }),
            vec!["request_id", "contact_id", "version"],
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

/// Dispatch a reachability MCP tool call. Caller/router injects and strips `workspace_id` before
/// calling this function.
pub async fn run(db: &PgPool, a: &Actor, name: &str, v: Value) -> Result<Value> {
    ensure!(v.is_object(), "Arguments must be an object");
    match name {
        "reachability_report" => report(db, a, &v).await,
        "reachability_release_hold"
        | "reachability_replace_email"
        | "reachability_backfill_linkedin" => mutate(db, a, name, v).await,
        _ => bail!("Unsupported reachability tool"),
    }
}

fn ensure_allowed_keys(v: &Value, allowed: &[&str]) -> Result<()> {
    let map = v
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("Arguments must be an object"))?;
    for key in map.keys() {
        ensure!(allowed.contains(&key.as_str()), "Unknown argument");
    }
    Ok(())
}

fn required_str<'a>(v: &'a Value, key: &str, max: usize) -> Result<&'a str> {
    let raw = v
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("Missing string: {key}"))?;
    ensure!(
        !raw.chars().any(char::is_control),
        "Invalid {key}: control characters are not allowed"
    );
    let trimmed = raw.trim();
    ensure!(
        !trimmed.is_empty() && trimmed.len() <= max,
        "Invalid {key} (1–{max} bytes)"
    );
    Ok(trimmed)
}

fn optional_str<'a>(v: &'a Value, key: &str, max: usize) -> Result<Option<&'a str>> {
    let Some(val) = v.get(key) else {
        return Ok(None);
    };
    let raw = val
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Expected string for {key}"))?;
    ensure!(
        !raw.chars().any(char::is_control),
        "Invalid {key}: control characters are not allowed"
    );
    let trimmed = raw.trim();
    ensure!(
        !trimmed.is_empty() && trimmed.len() <= max,
        "Invalid {key} (1–{max} bytes)"
    );
    Ok(Some(trimmed))
}

fn required_uuid(v: &Value, key: &str) -> Result<Uuid> {
    let raw = required_str(v, key, 36)?;
    let parsed: Uuid = raw
        .parse()
        .map_err(|_| anyhow::anyhow!("Invalid UUID: {key}"))?;
    ensure!(!parsed.is_nil(), "Invalid UUID: {key}");
    Ok(parsed)
}

fn optional_uuid(v: &Value, key: &str) -> Result<Option<Uuid>> {
    if v.get(key).is_none() {
        return Ok(None);
    }
    Ok(Some(required_uuid(v, key)?))
}

fn required_version(v: &Value) -> Result<i64> {
    v.get("version")
        .and_then(Value::as_i64)
        .filter(|n| *n >= 1)
        .ok_or_else(|| anyhow::anyhow!("A current version is required"))
}

fn required_bool(v: &Value, key: &str) -> Result<bool> {
    v.get(key)
        .and_then(Value::as_bool)
        .ok_or_else(|| anyhow::anyhow!("{key} must be a boolean"))
}

fn optional_bool(v: &Value, key: &str) -> Result<Option<bool>> {
    let Some(val) = v.get(key) else {
        return Ok(None);
    };
    val.as_bool()
        .map(Some)
        .ok_or_else(|| anyhow::anyhow!("{key} must be a boolean"))
}

fn parse_limit(v: &Value) -> Result<usize> {
    let Some(val) = v.get("limit") else {
        return Ok(25);
    };
    let n = val
        .as_i64()
        .filter(|n| (1..=100).contains(n))
        .ok_or_else(|| anyhow::anyhow!("limit must be an integer between 1 and 100"))?;
    Ok(n as usize)
}

async fn fence(t: &mut PgConnection, w: Uuid) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::uuid::text, 17))")
        .bind(w)
        .execute(t)
        .await?;
    Ok(())
}

async fn verify_active_actor(
    t: &mut PgConnection,
    a: &Actor,
    require_human: bool,
) -> Result<Actor> {
    let live: Actor = sqlx::query_as(
        r#"SELECT id, workspace_id, name, human, can_write, can_publish, send_mode, autonomy_mode
           FROM actors
           WHERE workspace_id = $1
             AND id = $2
             AND enabled
             AND id NOT IN (SELECT actor_id FROM system_actors)"#,
    )
    .bind(a.workspace_id)
    .bind(a.id)
    .fetch_optional(&mut *t)
    .await?
    .ok_or_else(|| anyhow::anyhow!("Enabled actor required"))?;
    if require_human {
        ensure!(live.human, "Human authority required");
    }
    Ok(live)
}

async fn emit_event(
    t: &mut PgConnection,
    a: &Actor,
    kind: &str,
    contact_id: Option<Uuid>,
    detail: Value,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO events(workspace_id, actor_id, kind, contact_id, detail) VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(a.workspace_id)
    .bind(a.id)
    .bind(kind)
    .bind(contact_id)
    .bind(detail)
    .execute(t)
    .await?;
    Ok(())
}

async fn cancel_pending_and_invalidate_plans(
    t: &mut PgConnection,
    a: &Actor,
    contact_id: Uuid,
) -> Result<()> {
    let cancelled = sqlx::query(
        "UPDATE actions SET status = 'cancelled', decided_at = now()
         WHERE workspace_id = $1 AND contact_id = $2 AND status = 'pending'
         RETURNING id",
    )
    .bind(a.workspace_id)
    .bind(contact_id)
    .fetch_all(&mut *t)
    .await?;
    for row in cancelled {
        let action_id: Uuid = row.get(0);
        emit_event(
            t,
            a,
            "message.cancelled",
            Some(contact_id),
            json!({"id": action_id}),
        )
        .await?;
    }

    sqlx::query(
        r#"WITH voided AS (
               UPDATE plan_decisions d
                  SET invalidated_at = now(),
                      invalidated_reason = 'contact changed'
                 FROM outreach_plans p
                WHERE d.workspace_id = $1
                  AND p.workspace_id = d.workspace_id
                  AND p.id = d.plan_id
                  AND p.contact_id = $3
                  AND d.approved
                  AND d.invalidated_at IS NULL
               RETURNING d.plan_id, d.plan_version, p.contact_id
           )
           INSERT INTO events(workspace_id, actor_id, kind, contact_id, detail)
           SELECT $1, $2, 'plan.approval_invalidated', contact_id,
                  jsonb_build_object('id', plan_id, 'version', plan_version, 'reason', 'contact changed')
           FROM voided"#,
    )
    .bind(a.workspace_id)
    .bind(a.id)
    .bind(contact_id)
    .execute(t)
    .await?;
    Ok(())
}

/// Shared tenant-scoped assessment query used by both `reachability_report` and the owner-only
/// remediation tools so classification, provenance, blockers, and LinkedIn collision checks can
/// never drift. Queries only tables granted to `comet_tenant_role()`.
const CONTACT_ASSESSMENT_SQL: &str = r#"
WITH linked_addresses AS MATERIALIZED (
    SELECT contact_id, comet_linkedin_slug_key(address) AS slug
      FROM contact_addresses WHERE workspace_id=$1 AND channel='linkedin'
),
linked_counts AS (
    SELECT slug, count(*) AS n, min(contact_id::text) AS first_id
      FROM linked_addresses WHERE slug IS NOT NULL GROUP BY slug
),
twenty_li_events AS MATERIALIZED (
    SELECT
        e.contact_id,
        e.id AS event_id,
        btrim(e.detail -> 'profile' ->> 'linkedinLinkPrimaryLinkUrl', E' \t\r\n') AS raw_url,
        comet_canonical_linkedin_url(e.detail -> 'profile' ->> 'linkedinLinkPrimaryLinkUrl') AS canon_url,
        comet_linkedin_slug_key(
            comet_canonical_linkedin_url(e.detail -> 'profile' ->> 'linkedinLinkPrimaryLinkUrl')
        ) AS slug_key
    FROM events e
    WHERE e.workspace_id = $1
      AND e.contact_id IS NOT NULL
      AND e.kind = 'contact.created'
      AND comet_is_twenty_created_event(e.detail)
      AND (
          nullif(btrim(e.detail ->> 'contact_id', E' \t\r\n'), '') IS NULL
          OR btrim(e.detail ->> 'contact_id', E' \t\r\n') = e.contact_id::text
      )
      AND jsonb_typeof(e.detail -> 'profile' -> 'linkedinLinkPrimaryLinkUrl') = 'string'
      AND nullif(btrim(e.detail -> 'profile' ->> 'linkedinLinkPrimaryLinkUrl', E' \t\r\n'), '') IS NOT NULL
),
twenty_li_per_contact AS (
    SELECT
        contact_id,
        min(event_id) FILTER (WHERE canon_url IS NOT NULL) AS event_id,
        min(raw_url) AS raw_url,
        min(canon_url) FILTER (WHERE canon_url IS NOT NULL) AS canon_url,
        min(slug_key) FILTER (WHERE slug_key IS NOT NULL) AS slug_key,
        count(DISTINCT slug_key) FILTER (WHERE slug_key IS NOT NULL) AS distinct_slugs,
        true AS has_raw_url
    FROM twenty_li_events
    GROUP BY contact_id
),
twenty_li_slug_counts AS (
    SELECT
        slug_key,
        count(DISTINCT contact_id) AS contact_cnt
    FROM twenty_li_per_contact
    WHERE distinct_slugs = 1 AND slug_key IS NOT NULL
    GROUP BY slug_key
),
twenty_profile_events AS (
    SELECT
        e.contact_id,
        e.id AS event_id,
        left(
            coalesce(
                CASE WHEN jsonb_typeof(e.detail -> 'profile' -> 'id') = 'string'
                     THEN nullif(btrim(e.detail -> 'profile' ->> 'id', E' \t\r\n'), '') END,
                CASE WHEN jsonb_typeof(e.detail -> 'twenty_id') = 'string'
                     THEN nullif(btrim(e.detail ->> 'twenty_id', E' \t\r\n'), '') END,
                CASE WHEN jsonb_typeof(e.detail -> 'twentyId') = 'string'
                     THEN nullif(btrim(e.detail ->> 'twentyId', E' \t\r\n'), '') END,
                CASE WHEN jsonb_typeof(e.detail -> 'profile' -> 'twenty_id') = 'string'
                     THEN nullif(btrim(e.detail -> 'profile' ->> 'twenty_id', E' \t\r\n'), '') END,
                CASE WHEN jsonb_typeof(e.detail -> 'profile' -> 'twentyId') = 'string'
                     THEN nullif(btrim(e.detail -> 'profile' ->> 'twentyId', E' \t\r\n'), '') END,
                CASE WHEN jsonb_typeof(e.detail -> 'external_id') = 'string'
                     THEN nullif(btrim(e.detail ->> 'external_id', E' \t\r\n'), '') END
            ),
            256
        ) AS profile_id,
        (
            (
                nullif(btrim(e.detail ->> 'email', E' \t\r\n'), '') IS NULL
                OR comet_missing_email(e.detail ->> 'email')
            )
            AND (
                nullif(btrim(e.detail -> 'profile' ->> 'emailsPrimaryEmail', E' \t\r\n'), '') IS NULL
                OR position('@' IN btrim(e.detail -> 'profile' ->> 'emailsPrimaryEmail', E' \t\r\n')) = 0
                OR comet_missing_email(e.detail -> 'profile' ->> 'emailsPrimaryEmail')
            )
            AND (
                nullif(btrim(e.detail -> 'profile' -> 'emails' ->> 'primaryEmail', E' \t\r\n'), '') IS NULL
                OR position('@' IN btrim(e.detail -> 'profile' -> 'emails' ->> 'primaryEmail', E' \t\r\n')) = 0
                OR comet_missing_email(e.detail -> 'profile' -> 'emails' ->> 'primaryEmail')
            )
        ) AS proves_missing_email,
        (e.detail -> 'suppressed' = 'false'::jsonb) AS created_unsuppressed,
        (
            e.detail -> 'opt_out' = 'true'::jsonb
            OR e.detail -> 'opted_out' = 'true'::jsonb
            OR e.detail -> 'unsubscribed' = 'true'::jsonb
            OR e.detail -> 'profile' -> 'optOut' = 'true'::jsonb
            OR e.detail -> 'profile' -> 'optedOut' = 'true'::jsonb
            OR e.detail -> 'profile' -> 'unsubscribed' = 'true'::jsonb
            OR e.detail -> 'profile' -> 'doNotContact' = 'true'::jsonb
            OR e.detail -> 'profile' -> 'do_not_contact' = 'true'::jsonb
            OR lower(e.detail #>> '{profile,suppressed}') IN ('true','1','yes')
            OR upper(e.detail #>> '{profile,outreachStatus}') = 'SUPPRESSED'
            OR nullif(btrim(e.detail #>> '{profile,suppressionReason}'),'') IS NOT NULL
        ) AS profile_opted_out
    FROM events e
    WHERE e.workspace_id = $1
      AND e.contact_id IS NOT NULL
      AND e.kind = 'contact.created'
      AND comet_is_twenty_created_event(e.detail)
      AND (
          nullif(btrim(e.detail ->> 'contact_id', E' \t\r\n'), '') IS NULL
          OR btrim(e.detail ->> 'contact_id', E' \t\r\n') = e.contact_id::text
      )
),
twenty_profile_per_contact AS (
    SELECT
        contact_id,
        min(event_id) FILTER (WHERE proves_missing_email) AS missing_event_id,
        max(profile_id) AS profile_id,
        count(DISTINCT profile_id) FILTER (WHERE profile_id IS NOT NULL) AS distinct_profile_ids,
        bool_or(created_unsuppressed) AS created_unsuppressed,
        bool_or(profile_opted_out) AS profile_opted_out
    FROM twenty_profile_events
    GROUP BY contact_id
),
twenty_profile_id_counts AS (
    SELECT
        profile_id,
        count(DISTINCT contact_id) AS contact_cnt
    FROM (
        SELECT contact_id, profile_id
        FROM twenty_profile_per_contact
        WHERE profile_id IS NOT NULL
        UNION
        SELECT contact_id, source_profile_id AS profile_id
        FROM contact_reachability_state
        WHERE workspace_id = $1 AND source_profile_id IS NOT NULL
    ) pids
    GROUP BY profile_id
)
SELECT
    c.id AS contact_id,
    c.name,
    c.company,
    c.email,
    c.version,
    c.suppressed,
    coalesce(comet_missing_email(c.email), true) AS is_missing_email,
    (crs.contact_id IS NOT NULL) AS side_table_present,
    coalesce(crs.email_unavailable, false) AS side_email_unavailable,
    crs.email_unavailable_source AS side_email_unavailable_source,
    crs.source_event_id AS side_source_event_id,
    crs.source_profile_id AS side_source_profile_id,
    crs.placeholder_email AS side_placeholder_email,
    crs.hold_released_at,
    crs.hold_released_by,
    coalesce(crs.hold_release_note, '') AS hold_release_note,
    crs.email_replaced_at,
    crs.email_replaced_by,
    crs.linkedin_backfilled_at,
    crs.linkedin_backfilled_address,
    ca_li.address AS existing_linkedin_address,
    tp.missing_event_id AS twenty_missing_event_id,
    tp.profile_id AS twenty_profile_id,
    coalesce(tp.distinct_profile_ids, 0::bigint) AS twenty_distinct_profile_ids,
    (coalesce(tpc.contact_cnt, 0::bigint) > 1) AS duplicate_profile_id_in_workspace,
    coalesce(tp.created_unsuppressed, false) AS twenty_created_unsuppressed,
    (coalesce(tp.profile_opted_out, false)
        OR EXISTS (SELECT 1 FROM contact_aliases aliases WHERE aliases.workspace_id=c.workspace_id
            AND aliases.reverted_at IS NULL AND c.id IN (aliases.duplicate_contact_id,aliases.canonical_contact_id))
        OR coalesce(c.notes,'') LIKE '%Do not contact · %'
        OR EXISTS (
            SELECT 1 FROM record_contacts rc JOIN records r
              ON r.workspace_id=rc.workspace_id AND r.id=rc.record_id
            WHERE rc.workspace_id=c.workspace_id AND rc.contact_id=c.id AND r.kind='company'
              AND (lower(r.properties #>> '{twenty,suppressed}') IN ('true','1','yes')
                OR nullif(btrim(r.properties #>> '{twenty,suppressionReason}'),'') IS NOT NULL)
        )) AS twenty_profile_opted_out,
    EXISTS (
        SELECT 1 FROM dispatch_guards dg
        WHERE dg.workspace_id = c.workspace_id
          AND dg.contact_id = c.id
          AND dg.active
          AND dg.reason IN ('opt_out', 'bounce')
    ) AS has_active_opt_out_guard,
    EXISTS (
        SELECT 1 FROM subscriptions s
        WHERE s.workspace_id = c.workspace_id
          AND s.contact_id = c.id
          AND NOT s.subscribed
          AND coalesce((
              SELECT x.detail -> 'subscribed' = 'false'::jsonb
              FROM events x
              WHERE x.workspace_id = s.workspace_id
                AND x.contact_id = s.contact_id
                AND x.kind = 'subscription.changed'
                AND x.detail ->> 'topic' = s.topic
              ORDER BY x.id DESC
              LIMIT 1
          ), true)
    ) AS has_subscription_opt_out,
    EXISTS (
        SELECT 1 FROM ses_suppressions ss
        WHERE ss.workspace_id = c.workspace_id
          AND (
              ss.contact_id = c.id
              OR ss.email = lower(btrim(c.email, E' \t\r\n'))
          )
    ) AS has_ses_suppression,
    EXISTS (
        SELECT 1 FROM broadcast_deliveries bd
        WHERE bd.workspace_id = c.workspace_id
          AND bd.contact_id = c.id
          AND bd.status IN ('bounced', 'complained', 'unsubscribed')
    ) AS has_broadcast_negative,
    EXISTS (
        SELECT 1 FROM events ev
        WHERE ev.workspace_id = c.workspace_id
          AND ev.contact_id = c.id
          AND (
              ev.kind IN (
                  'contact.opted_out',
                  'contact.unsubscribed',
                  'contact.suppressed',
                  'contact.complained',
                  'newsletter.unsubscribed',
                  'newsletter.complained',
                  'newsletter.suppressed',
                  'newsletter.bounced',
                  'message.bounced'
              )
              OR ev.kind LIKE '%.opted\_out' ESCAPE '\'
              OR ev.kind LIKE '%.unsubscribed' ESCAPE '\'
              OR ev.kind LIKE '%.complained' ESCAPE '\'
              OR ev.kind LIKE '%.suppressed' ESCAPE '\'
              OR (ev.kind = 'message.inbound' AND ev.detail -> 'opt_out' = 'true'::jsonb)
              OR (ev.kind = 'subscription.changed' AND ev.detail -> 'subscribed' = 'false'::jsonb)
              OR (ev.kind = 'delivery.failed' AND ev.detail -> 'bounced' = 'true'::jsonb)
          )
    ) AS has_opt_out_event,
    EXISTS (
        SELECT 1 FROM events ev
        WHERE ev.workspace_id = c.workspace_id
          AND ev.contact_id = c.id
          AND ev.kind = 'contact.updated'
          AND ev.detail -> 'suppressed' = 'true'::jsonb
    ) AS has_post_import_suppressed_update,
    tli.raw_url AS twenty_linkedin_raw_url,
    tli.canon_url AS twenty_linkedin_canon_url,
    tli.event_id AS twenty_linkedin_event_id,
    coalesce(tli.distinct_slugs, 0::bigint) AS twenty_linkedin_distinct_slugs,
    coalesce(tli.has_raw_url, false) AS twenty_linkedin_has_raw_url,
    coalesce(
        tli.slug_key IS NOT NULL
        AND (
            coalesce(tlsc.contact_cnt, 0::bigint) > 1
            OR (lc.n>1 OR lc.first_id<>c.id::text)
        ),
        false
    ) AS twenty_linkedin_collision
FROM contacts c
LEFT JOIN contact_reachability_state crs
  ON crs.workspace_id = c.workspace_id AND crs.contact_id = c.id
LEFT JOIN contact_addresses ca_li
  ON ca_li.workspace_id = c.workspace_id
 AND ca_li.contact_id = c.id
 AND ca_li.channel = 'linkedin'
LEFT JOIN twenty_profile_per_contact tp
  ON tp.contact_id = c.id
LEFT JOIN twenty_profile_id_counts tpc
  ON tpc.profile_id = coalesce(crs.source_profile_id, tp.profile_id)
LEFT JOIN twenty_li_per_contact tli
  ON tli.contact_id = c.id
LEFT JOIN linked_counts lc ON lc.slug=tli.slug_key
LEFT JOIN twenty_li_slug_counts tlsc
  ON tlsc.slug_key = tli.slug_key
WHERE c.workspace_id = $1
  AND (
      ($2::uuid IS NOT NULL AND c.id = $2)
      OR (
          $2::uuid IS NULL
          AND (
              comet_missing_email(c.email)
              OR crs.contact_id IS NOT NULL
              OR tli.contact_id IS NOT NULL
          )
      )
  )
ORDER BY c.id ASC
"#;

#[derive(Debug, sqlx::FromRow)]
struct AssessmentRow {
    contact_id: Uuid,
    name: String,
    company: String,
    email: String,
    version: i64,
    suppressed: bool,
    is_missing_email: bool,
    side_table_present: bool,
    side_email_unavailable: bool,
    side_email_unavailable_source: Option<String>,
    side_source_event_id: Option<i64>,
    side_source_profile_id: Option<String>,
    side_placeholder_email: Option<String>,
    hold_released_at: Option<DateTime<Utc>>,
    hold_released_by: Option<Uuid>,
    hold_release_note: String,
    email_replaced_at: Option<DateTime<Utc>>,
    email_replaced_by: Option<Uuid>,
    linkedin_backfilled_at: Option<DateTime<Utc>>,
    linkedin_backfilled_address: Option<String>,
    existing_linkedin_address: Option<String>,
    twenty_missing_event_id: Option<i64>,
    twenty_profile_id: Option<String>,
    twenty_distinct_profile_ids: i64,
    duplicate_profile_id_in_workspace: bool,
    twenty_created_unsuppressed: bool,
    twenty_profile_opted_out: bool,
    has_active_opt_out_guard: bool,
    has_subscription_opt_out: bool,
    has_ses_suppression: bool,
    has_broadcast_negative: bool,
    has_opt_out_event: bool,
    has_post_import_suppressed_update: bool,
    twenty_linkedin_raw_url: Option<String>,
    twenty_linkedin_canon_url: Option<String>,
    twenty_linkedin_event_id: Option<i64>,
    twenty_linkedin_distinct_slugs: i64,
    twenty_linkedin_has_raw_url: bool,
    twenty_linkedin_collision: bool,
}

impl AssessmentRow {
    fn effective_email_unavailable(&self) -> bool {
        self.is_missing_email || self.side_email_unavailable
    }

    fn proven_twenty_missing_email(&self) -> bool {
        let side_proven = self.side_email_unavailable_source.as_deref() == Some("twenty_import")
            && self
                .side_placeholder_email
                .as_deref()
                .is_some_and(missing_email);
        let live_proven = self.is_missing_email && self.twenty_missing_event_id.is_some();
        (side_proven || live_proven) && self.twenty_distinct_profile_ids <= 1
    }

    fn effective_source_event_id(&self) -> Option<i64> {
        self.side_source_event_id.or(self.twenty_missing_event_id)
    }

    fn effective_profile_id(&self) -> Option<&str> {
        self.side_source_profile_id
            .as_deref()
            .or(self.twenty_profile_id.as_deref())
    }

    fn effective_placeholder_email(&self) -> Option<String> {
        if let Some(p) = &self.side_placeholder_email {
            Some(p.clone())
        } else if self.is_missing_email {
            Some(self.email.trim().to_ascii_lowercase())
        } else {
            None
        }
    }

    fn has_opt_out_or_suppression_blocker(&self) -> bool {
        self.has_active_opt_out_guard
            || self.has_subscription_opt_out
            || self.has_ses_suppression
            || self.has_broadcast_negative
            || self.has_opt_out_event
            || self.has_post_import_suppressed_update
            || self.twenty_created_unsuppressed
            || self.twenty_profile_opted_out
    }

    fn hold_blockers(&self) -> Vec<&'static str> {
        let mut blockers = Vec::new();
        if !self.suppressed {
            blockers.push("not_suppressed");
        }
        if self.hold_released_at.is_some() {
            blockers.push("hold_already_released_previously");
        }
        if self.twenty_distinct_profile_ids > 1 {
            blockers.push("ambiguous_twenty_profile");
        }
        if self.duplicate_profile_id_in_workspace {
            blockers.push("duplicate_twenty_profile_id");
        }
        if !self.proven_twenty_missing_email() {
            blockers.push("missing_twenty_provenance");
        }
        if self.twenty_created_unsuppressed {
            blockers.push("created_unsuppressed");
        }
        if self.twenty_profile_opted_out {
            blockers.push("twenty_profile_opted_out");
        }
        if self.has_active_opt_out_guard {
            blockers.push("active_opt_out_guard");
        }
        if self.has_subscription_opt_out {
            blockers.push("subscription_opted_out");
        }
        if self.has_ses_suppression {
            blockers.push("ses_suppression");
        }
        if self.has_broadcast_negative {
            blockers.push("broadcast_negative_feedback");
        }
        if self.has_opt_out_event {
            blockers.push("opt_out_or_suppression_event");
        }
        if self.has_post_import_suppressed_update {
            blockers.push("post_import_contact_update_suppressed");
        }
        blockers
    }

    fn can_release_missing_only_hold(&self) -> bool {
        self.suppressed && self.hold_blockers().is_empty()
    }

    fn classification(&self) -> &'static str {
        if !self.is_missing_email && self.email_replaced_at.is_some() {
            return "email_replaced";
        }
        if self.effective_email_unavailable() {
            if self.suppressed {
                if self.has_opt_out_or_suppression_blocker() {
                    "protected_opt_out_or_suppressed"
                } else if !self.proven_twenty_missing_email() {
                    "placeholder_unproven"
                } else if !self.hold_blockers().is_empty() {
                    "protected_opt_out_or_suppressed"
                } else {
                    "missing_only_hold_candidate"
                }
            } else {
                "email_unavailable_unsuppressed"
            }
        } else {
            "normal"
        }
    }

    fn linkedin_backfill_status(&self) -> &'static str {
        if let Some(existing) = &self.existing_linkedin_address {
            if self.linkedin_backfilled_at.is_some()
                && self.linkedin_backfilled_address.as_deref() == Some(existing.as_str())
            {
                return "backfilled";
            }
            return "existing";
        }
        if !self.twenty_linkedin_has_raw_url {
            return "absent";
        }
        if self.twenty_linkedin_distinct_slugs == 0 {
            return "invalid_url";
        }
        if self.twenty_linkedin_distinct_slugs > 1 {
            return "ambiguous_events";
        }
        if self.twenty_linkedin_collision {
            return "collision";
        }
        "ready"
    }

    fn matches_category(&self, category: &str) -> bool {
        match category {
            "all" => true,
            "missing_only_hold" => self.classification() == "missing_only_hold_candidate",
            "protected_opt_out" => self.classification() == "protected_opt_out_or_suppressed",
            "placeholder_unproven" => self.classification() == "placeholder_unproven",
            "email_unavailable" => self.effective_email_unavailable(),
            "linkedin_backfill_candidates" => self.linkedin_backfill_status() == "ready",
            "linkedin_backfill_collisions" => {
                matches!(
                    self.linkedin_backfill_status(),
                    "collision" | "ambiguous_events"
                )
            }
            "remediated" => self.hold_released_at.is_some() || self.email_replaced_at.is_some(),
            _ => false,
        }
    }

    fn to_json(&self) -> Value {
        let email_unavailable = self.effective_email_unavailable();
        let blockers = self.hold_blockers();
        let email_delivery_blocked = self.suppressed
            || email_unavailable
            || self.has_active_opt_out_guard
            || self.has_subscription_opt_out
            || self.has_ses_suppression;

        json!({
            "contact_id": self.contact_id,
            "name": self.name,
            "company": self.company,
            "email": self.email,
            "version": self.version,
            "suppressed": self.suppressed,
            "missing_email": self.is_missing_email,
            "email_unavailable": email_unavailable,
            "email_delivery_blocked": email_delivery_blocked,
            "classification": self.classification(),
            "can_release_missing_only_hold": self.can_release_missing_only_hold(),
            "can_replace_placeholder_email": self.is_missing_email,
            "provenance": {
                "twenty_import": self.proven_twenty_missing_email(),
                "source_event_id": self.effective_source_event_id(),
                "source_profile_id": self.effective_profile_id(),
                "placeholder_email": self.effective_placeholder_email(),
                "recorded_in_side_table": self.side_table_present
            },
            "hold_blockers": blockers,
            "linkedin": {
                "current_address": self.existing_linkedin_address,
                "twenty_raw_url": self.twenty_linkedin_raw_url,
                "twenty_canonical_url": self.twenty_linkedin_canon_url,
                "backfill_status": self.linkedin_backfill_status(),
                "backfilled_at": self.linkedin_backfilled_at
            },
            "remediation": {
                "hold_released_at": self.hold_released_at,
                "hold_released_by": self.hold_released_by,
                "hold_release_note": self.hold_release_note,
                "email_replaced_at": self.email_replaced_at,
                "email_replaced_by": self.email_replaced_by
            }
        })
    }
}

async fn load_assessments(
    t: &mut PgConnection,
    w: Uuid,
    target_contact: Option<Uuid>,
) -> Result<Vec<AssessmentRow>> {
    Ok(sqlx::query_as::<_, AssessmentRow>(CONTACT_ASSESSMENT_SQL)
        .bind(w)
        .bind(target_contact)
        .fetch_all(t)
        .await?)
}

fn summarize(rows: &[AssessmentRow]) -> Value {
    let mut total_missing_email = 0u64;
    let mut proven_twenty_missing_email = 0u64;
    let mut missing_only_hold_candidates = 0u64;
    let mut protected_opt_out_or_suppressed = 0u64;
    let mut placeholder_unproven = 0u64;
    let mut email_unavailable_unsuppressed = 0u64;
    let mut holds_released = 0u64;
    let mut placeholder_emails_replaced = 0u64;
    let mut linkedin_backfilled = 0u64;
    let mut linkedin_backfill_ready = 0u64;
    let mut linkedin_backfill_collisions = 0u64;
    let mut linkedin_backfill_invalid_urls = 0u64;

    for r in rows {
        if r.is_missing_email {
            total_missing_email += 1;
        }
        if r.proven_twenty_missing_email() {
            proven_twenty_missing_email += 1;
        }
        match r.classification() {
            "missing_only_hold_candidate" => missing_only_hold_candidates += 1,
            "protected_opt_out_or_suppressed" => protected_opt_out_or_suppressed += 1,
            "placeholder_unproven" => placeholder_unproven += 1,
            "email_unavailable_unsuppressed" => email_unavailable_unsuppressed += 1,
            _ => {}
        }
        if r.hold_released_at.is_some() {
            holds_released += 1;
        }
        if r.email_replaced_at.is_some() {
            placeholder_emails_replaced += 1;
        }
        match r.linkedin_backfill_status() {
            "backfilled" => linkedin_backfilled += 1,
            "ready" => linkedin_backfill_ready += 1,
            "collision" | "ambiguous_events" => linkedin_backfill_collisions += 1,
            "invalid_url" => linkedin_backfill_invalid_urls += 1,
            _ => {}
        }
    }

    json!({
        "total_missing_email": total_missing_email,
        "proven_twenty_missing_email": proven_twenty_missing_email,
        "missing_only_hold_candidates": missing_only_hold_candidates,
        "protected_opt_out_or_suppressed": protected_opt_out_or_suppressed,
        "placeholder_unproven": placeholder_unproven,
        "email_unavailable_unsuppressed": email_unavailable_unsuppressed,
        "holds_released": holds_released,
        "placeholder_emails_replaced": placeholder_emails_replaced,
        "linkedin_backfilled": linkedin_backfilled,
        "linkedin_backfill_ready": linkedin_backfill_ready,
        "linkedin_backfill_collisions": linkedin_backfill_collisions,
        "linkedin_backfill_invalid_urls": linkedin_backfill_invalid_urls
    })
}

async fn report(db: &PgPool, a: &Actor, v: &Value) -> Result<Value> {
    ensure_allowed_keys(v, &["contact_id", "category", "after_id", "limit"])?;
    let target = optional_uuid(v, "contact_id")?;
    let category = optional_str(v, "category", 40)?.unwrap_or("all");
    ensure!(CATEGORIES.contains(&category), "Unknown category");
    let after_id = optional_uuid(v, "after_id")?;
    let limit = parse_limit(v)?;

    let mut tx = db.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    crate::tenant_scope::enter(&mut tx, a.workspace_id).await?;
    verify_active_actor(&mut tx, a, false).await?;

    sqlx::raw_sql(
        "SET LOCAL statement_timeout='12s'; SET LOCAL enable_nestloop=off; SET LOCAL jit=off",
    )
    .execute(&mut *tx)
    .await?;
    let rows = load_assessments(&mut tx, a.workspace_id, target).await?;
    if target.is_some() && rows.is_empty() {
        return Err(sqlx::Error::RowNotFound.into());
    }
    let summary = summarize(&rows);

    let contacts: Vec<Value> = if target.is_some() {
        rows.iter().map(AssessmentRow::to_json).collect()
    } else {
        rows.iter()
            .filter(|r| r.matches_category(category))
            .filter(|r| after_id.is_none_or(|cursor| r.contact_id > cursor))
            .take(limit)
            .map(AssessmentRow::to_json)
            .collect()
    };
    let next_after_id = if target.is_some() {
        Value::Null
    } else {
        contacts
            .last()
            .and_then(|item| item.get("contact_id"))
            .cloned()
            .unwrap_or(Value::Null)
    };

    Ok(json!({
        "category": category,
        "summary": summary,
        "contacts": contacts,
        "after_id": next_after_id
    }))
}

async fn mutate(db: &PgPool, a: &Actor, name: &str, mut v: Value) -> Result<Value> {
    ensure!(a.human, "Human authority required");
    match name {
        "reachability_release_hold" => {
            ensure_allowed_keys(
                &v,
                &["request_id", "contact_id", "version", "confirm", "reason"],
            )?;
        }
        "reachability_replace_email" => {
            ensure_allowed_keys(
                &v,
                &[
                    "request_id",
                    "contact_id",
                    "version",
                    "email",
                    "reason",
                    "release_missing_only_hold",
                    "confirm",
                ],
            )?;
        }
        "reachability_backfill_linkedin" => {
            ensure_allowed_keys(&v, &["request_id", "contact_id", "version", "reason"])?;
        }
        _ => bail!("Unsupported reachability tool"),
    }

    let request_key = required_str(&v, "request_id", 128)?.to_owned();
    crate::tenants::authorize_command(db, a, name, &v).await?;

    v.as_object_mut().unwrap().remove("request_id");
    let request_hash = Sha256::digest(serde_json::to_vec(&(name, &v))?).to_vec();

    let w = a.workspace_id;
    let mut tx = db.begin().await?;
    crate::tenant_scope::enter(&mut tx, w).await?;
    fence(&mut tx, w).await?;

    let live_actor = verify_active_actor(&mut tx, a, true).await?;

    if let Some(prev) = sqlx::query(
        "SELECT request_hash, result FROM commands WHERE workspace_id = $1 AND actor_id = $2 AND request_key = $3",
    )
    .bind(w)
    .bind(live_actor.id)
    .bind(&request_key)
    .fetch_optional(&mut *tx)
    .await?
    {
        ensure!(
            prev.get::<Vec<u8>, _>(0) == request_hash,
            "Idempotency key belongs to a different intent"
        );
        return Ok(prev.get(1));
    }

    let out = match name {
        "reachability_release_hold" => release_hold(&mut tx, &live_actor, &v).await?,
        "reachability_replace_email" => replace_email(&mut tx, &live_actor, &v).await?,
        "reachability_backfill_linkedin" => backfill_linkedin(&mut tx, &live_actor, &v).await?,
        _ => bail!("Unsupported reachability tool"),
    };

    sqlx::query(
        "INSERT INTO commands(workspace_id, actor_id, request_key, request_hash, result) VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(w)
    .bind(live_actor.id)
    .bind(request_key)
    .bind(request_hash)
    .bind(&out)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(out)
}

async fn lock_contact_at_version(
    t: &mut PgConnection,
    w: Uuid,
    contact_id: Uuid,
    expected_version: i64,
) -> Result<(String, bool)> {
    let row: Option<(String, bool)> = sqlx::query_as(
        "SELECT email, suppressed FROM contacts WHERE workspace_id = $1 AND id = $2 AND version = $3 FOR UPDATE",
    )
    .bind(w)
    .bind(contact_id)
    .bind(expected_version)
    .fetch_optional(t)
    .await?;
    row.ok_or_else(|| sqlx::Error::RowNotFound.into())
}

async fn release_hold(t: &mut PgConnection, a: &Actor, v: &Value) -> Result<Value> {
    let w = a.workspace_id;
    let contact_id = required_uuid(v, "contact_id")?;
    let expected_version = required_version(v)?;
    let confirm = required_bool(v, "confirm")?;
    ensure!(
        confirm,
        "Explicit confirm=true is required to release a missing-only hold"
    );
    let reason = required_str(v, "reason", MAX_REASON_BYTES)?;

    let (current_email, current_suppressed) =
        lock_contact_at_version(t, w, contact_id, expected_version).await?;
    ensure!(current_suppressed, "Contact is not suppressed");

    let assessment = load_assessments(t, w, Some(contact_id))
        .await?
        .into_iter()
        .next()
        .ok_or(sqlx::Error::RowNotFound)?;

    let blockers = assessment.hold_blockers();
    ensure!(
        blockers.is_empty(),
        "Cannot release suppression hold: {}",
        blockers.join(", ")
    );

    let keep_email_unavailable = missing_email(&current_email);
    let placeholder_for_upsert =
        keep_email_unavailable.then(|| current_email.trim().to_ascii_lowercase());

    let next_version: i64 = sqlx::query_scalar(
        "UPDATE contacts SET suppressed = false, version = version + 1, updated_at = now()
         WHERE workspace_id = $1 AND id = $2
         RETURNING version",
    )
    .bind(w)
    .bind(contact_id)
    .fetch_one(&mut *t)
    .await?;

    sqlx::query(
        r#"INSERT INTO contact_reachability_state (
               workspace_id,
               contact_id,
               email_unavailable,
               email_unavailable_source,
               email_unavailable_reason,
               source_event_id,
               source_profile_id,
               placeholder_email,
               hold_released_at,
               hold_released_by,
               hold_release_note
           )
           VALUES ($1, $2, $3, 'twenty_import', $4, $5, $6, $7, now(), $8, $9)
           ON CONFLICT (workspace_id, contact_id) DO UPDATE SET
               email_unavailable = $3,
               email_unavailable_source = coalesce(
                   contact_reachability_state.email_unavailable_source,
                   'twenty_import'
               ),
               email_unavailable_reason = CASE
                   WHEN contact_reachability_state.email_unavailable_reason = '' THEN $4
                   ELSE contact_reachability_state.email_unavailable_reason
               END,
               source_event_id = coalesce(contact_reachability_state.source_event_id, $5),
               source_profile_id = coalesce(contact_reachability_state.source_profile_id, $6),
               placeholder_email = coalesce(contact_reachability_state.placeholder_email, $7),
               hold_released_at = now(),
               hold_released_by = $8,
               hold_release_note = $9,
               updated_at = now()"#,
    )
    .bind(w)
    .bind(contact_id)
    .bind(keep_email_unavailable)
    .bind("Imported from Twenty without an email address (placeholder @no-email.invalid)")
    .bind(assessment.effective_source_event_id())
    .bind(assessment.effective_profile_id())
    .bind(placeholder_for_upsert)
    .bind(a.id)
    .bind(reason)
    .execute(&mut *t)
    .await?;

    cancel_pending_and_invalidate_plans(t, a, contact_id).await?;

    let out = json!({
        "contact_id": contact_id,
        "previous_version": expected_version,
        "version": next_version,
        "email": current_email,
        "suppressed": false,
        "email_unavailable": keep_email_unavailable,
        "email_delivery_blocked": keep_email_unavailable,
        "source_event_id": assessment.effective_source_event_id(),
        "source_profile_id": assessment.effective_profile_id(),
        "reason": reason
    });

    emit_event(
        t,
        a,
        "contact.missing_email_hold_released",
        Some(contact_id),
        out.clone(),
    )
    .await?;
    Ok(out)
}

async fn replace_email(t: &mut PgConnection, a: &Actor, v: &Value) -> Result<Value> {
    let w = a.workspace_id;
    let contact_id = required_uuid(v, "contact_id")?;
    let expected_version = required_version(v)?;
    let raw_email = required_str(v, "email", 320)?;
    let new_email =
        crate::resend::validate_bare_email("email", raw_email).map_err(anyhow::Error::msg)?;
    ensure!(
        !missing_email(&new_email),
        "Replacement email cannot use the @no-email.invalid placeholder domain"
    );
    let reason = required_str(v, "reason", MAX_REASON_BYTES)?;
    let release_hold = optional_bool(v, "release_missing_only_hold")?.unwrap_or(false);
    let confirm = optional_bool(v, "confirm")?.unwrap_or(false);
    if release_hold {
        ensure!(
            confirm,
            "Explicit confirm=true is required when release_missing_only_hold is true"
        );
    }

    let (current_email, current_suppressed) =
        lock_contact_at_version(t, w, contact_id, expected_version).await?;
    ensure!(
        missing_email(&current_email),
        "Contact does not have a missing-email placeholder; use contact_update to change a real email address"
    );

    let duplicate_email: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM contacts WHERE workspace_id = $1 AND email = $2 AND id <> $3)",
    )
    .bind(w)
    .bind(&new_email)
    .bind(contact_id)
    .fetch_one(&mut *t)
    .await?;
    ensure!(
        !duplicate_email,
        "Another contact in this workspace already uses this email address"
    );

    let assessment = load_assessments(t, w, Some(contact_id))
        .await?
        .into_iter()
        .next()
        .ok_or(sqlx::Error::RowNotFound)?;

    let new_email_ses_suppressed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM ses_suppressions WHERE workspace_id = $1 AND email = $2)",
    )
    .bind(w)
    .bind(&new_email)
    .fetch_one(&mut *t)
    .await?;

    ensure!(
        !new_email_ses_suppressed,
        "Replacement email is suppressed in ses_suppressions"
    );
    let next_suppressed = if release_hold {
        ensure!(current_suppressed, "Contact is not suppressed");
        let blockers = assessment.hold_blockers();
        ensure!(
            blockers.is_empty(),
            "Cannot release suppression hold: {}",
            blockers.join(", ")
        );
        false
    } else {
        current_suppressed
    };

    // Clear active newsletter opt-ins so consent never carries over to the new address,
    // while strictly preserving prior explicit opt-outs (`subscribed = false`).
    sqlx::query(
        "DELETE FROM subscriptions WHERE workspace_id = $1 AND contact_id = $2 AND subscribed",
    )
    .bind(w)
    .bind(contact_id)
    .execute(&mut *t)
    .await?;

    let next_version: i64 = sqlx::query_scalar(
        "UPDATE contacts SET email = $3, suppressed = $4, version = version + 1, updated_at = now()
         WHERE workspace_id = $1 AND id = $2
         RETURNING version",
    )
    .bind(w)
    .bind(contact_id)
    .bind(&new_email)
    .bind(next_suppressed)
    .fetch_one(&mut *t)
    .await?;

    let source_tag = if assessment.proven_twenty_missing_email() {
        "twenty_import"
    } else {
        "placeholder_domain"
    };
    let old_placeholder = current_email.trim().to_ascii_lowercase();

    sqlx::query(
        r#"INSERT INTO contact_reachability_state (
               workspace_id,
               contact_id,
               email_unavailable,
               email_unavailable_source,
               source_event_id,
               source_profile_id,
               placeholder_email,
               hold_released_at,
               hold_released_by,
               hold_release_note,
               email_replaced_at,
               email_replaced_by
           )
           VALUES (
               $1, $2, false, $3, $4, $5, $6,
               CASE WHEN $7 THEN now() ELSE NULL END,
               CASE WHEN $7 THEN $8 ELSE NULL END,
               CASE WHEN $7 THEN $9 ELSE '' END,
               now(),
               $8
           )
           ON CONFLICT (workspace_id, contact_id) DO UPDATE SET
               email_unavailable = false,
               email_unavailable_source = coalesce(
                   contact_reachability_state.email_unavailable_source,
                   $3
               ),
               source_event_id = coalesce(contact_reachability_state.source_event_id, $4),
               source_profile_id = coalesce(contact_reachability_state.source_profile_id, $5),
               placeholder_email = coalesce(contact_reachability_state.placeholder_email, $6),
               hold_released_at = CASE
                   WHEN $7 THEN now()
                   ELSE contact_reachability_state.hold_released_at
               END,
               hold_released_by = CASE
                   WHEN $7 THEN $8
                   ELSE contact_reachability_state.hold_released_by
               END,
               hold_release_note = CASE
                   WHEN $7 THEN $9
                   ELSE contact_reachability_state.hold_release_note
               END,
               email_replaced_at = now(),
               email_replaced_by = $8,
               updated_at = now()"#,
    )
    .bind(w)
    .bind(contact_id)
    .bind(source_tag)
    .bind(assessment.effective_source_event_id())
    .bind(assessment.effective_profile_id())
    .bind(&old_placeholder)
    .bind(release_hold)
    .bind(a.id)
    .bind(reason)
    .execute(&mut *t)
    .await?;

    cancel_pending_and_invalidate_plans(t, a, contact_id).await?;

    let out = json!({
        "contact_id": contact_id,
        "previous_version": expected_version,
        "version": next_version,
        "previous_email": old_placeholder,
        "email": new_email,
        "suppressed": next_suppressed,
        "email_unavailable": false,
        "hold_released": release_hold,
        "ses_suppressed": new_email_ses_suppressed,
        "reason": reason
    });

    emit_event(
        t,
        a,
        "contact.placeholder_email_replaced",
        Some(contact_id),
        out.clone(),
    )
    .await?;
    Ok(out)
}

async fn backfill_linkedin(t: &mut PgConnection, a: &Actor, v: &Value) -> Result<Value> {
    let w = a.workspace_id;
    let contact_id = required_uuid(v, "contact_id")?;
    let expected_version = required_version(v)?;
    let reason = optional_str(v, "reason", MAX_REASON_BYTES)?;

    let (_email, _suppressed) = lock_contact_at_version(t, w, contact_id, expected_version).await?;

    let assessment = load_assessments(t, w, Some(contact_id))
        .await?
        .into_iter()
        .next()
        .ok_or(sqlx::Error::RowNotFound)?;

    ensure!(
        assessment.existing_linkedin_address.is_none(),
        "Contact already has a LinkedIn address; existing addresses are never overwritten"
    );

    match assessment.linkedin_backfill_status() {
        "ready" => {}
        "absent" => bail!("No matching Twenty contact.created LinkedIn URL found"),
        "invalid_url" => {
            bail!("Twenty LinkedIn URL is not a valid canonical /in/<slug> profile URL")
        }
        "ambiguous_events" => {
            bail!("Contact has conflicting Twenty LinkedIn URLs across contact.created events")
        }
        "collision" => {
            bail!("Ambiguous LinkedIn collision with another contact in this workspace")
        }
        _ => bail!("Contact is not eligible for LinkedIn backfill"),
    }

    let canon_url = assessment
        .twenty_linkedin_canon_url
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("Missing canonical LinkedIn URL"))?;
    ensure!(
        canonicalize_linkedin_url(canon_url).as_deref() == Some(canon_url),
        "Canonical LinkedIn URL validation failed"
    );
    let source_event_id = assessment.twenty_linkedin_event_id;

    let inserted = sqlx::query(
        "INSERT INTO contact_addresses(workspace_id, contact_id, channel, address)
         VALUES ($1, $2, 'linkedin', $3)
         ON CONFLICT (workspace_id, contact_id, channel) DO NOTHING",
    )
    .bind(w)
    .bind(contact_id)
    .bind(canon_url)
    .execute(&mut *t)
    .await?
    .rows_affected();
    ensure!(
        inserted == 1,
        "Contact already has a LinkedIn address; existing addresses are never overwritten"
    );

    let next_version: i64 = sqlx::query_scalar(
        "UPDATE contacts SET version = version + 1, updated_at = now()
         WHERE workspace_id = $1 AND id = $2
         RETURNING version",
    )
    .bind(w)
    .bind(contact_id)
    .fetch_one(&mut *t)
    .await?;

    sqlx::query(
        r#"INSERT INTO contact_reachability_state (
               workspace_id,
               contact_id,
               email_unavailable,
               linkedin_backfilled_at,
               linkedin_backfill_event_id,
               linkedin_backfilled_address
           )
           VALUES ($1, $2, false, now(), $3, $4)
           ON CONFLICT (workspace_id, contact_id) DO UPDATE SET
               linkedin_backfilled_at = coalesce(
                   contact_reachability_state.linkedin_backfilled_at,
                   now()
               ),
               linkedin_backfill_event_id = coalesce(
                   contact_reachability_state.linkedin_backfill_event_id,
                   $3
               ),
               linkedin_backfilled_address = coalesce(
                   contact_reachability_state.linkedin_backfilled_address,
                   $4
               ),
               updated_at = now()"#,
    )
    .bind(w)
    .bind(contact_id)
    .bind(source_event_id)
    .bind(canon_url)
    .execute(&mut *t)
    .await?;

    cancel_pending_and_invalidate_plans(t, a, contact_id).await?;

    let mut detail = json!({
        "channel": "linkedin",
        "address": canon_url,
        "version": next_version,
        "source": "twenty_backfill",
        "source_event_id": source_event_id
    });
    if let Some(note) = reason {
        detail["reason"] = json!(note);
    }

    emit_event(t, a, "contact.address_changed", Some(contact_id), detail).await?;

    Ok(json!({
        "contact_id": contact_id,
        "previous_version": expected_version,
        "version": next_version,
        "channel": "linkedin",
        "address": canon_url,
        "source_event_id": source_event_id
    }))
}

#[cfg(test)]
#[path = "reachability_test.rs"]
mod tests;
