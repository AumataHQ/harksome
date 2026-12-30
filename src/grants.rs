//! Bounded autonomous campaign and standing grants.
//!
//! Owners grant one specific agent authority over a frozen audience version (membership, contact
//! version and channel recipient), anchor campaign, scope (`campaign` default or `standing` across
//! campaigns sharing the exact same frozen audience), sender, channel, expiry, optional outreach
//! cutoff, daily new-contact limit (default 25), per-contact touch limit and total touch budget.
//!
//! Nothing is enabled by default: `COMET_AUTONOMOUS_OUTREACH=enabled` is mandatory in addition to
//! existing rules (`send_mode = 'allow'`, `actors.autonomy_mode` = `campaign`|`autonomous` for
//! campaign grants and `autonomous` for standing grants, `live::allowed` for Unipile live senders,
//! LinkedIn owner-only rules, opt-out, suppression and owner pause/rejection boundaries). Ordinary
//! owner plan approvals stay intact.

use super::super::{event, flag, id, lifecycle::optional_id, optional, string, version};
use super::CHANNELS;
use crate::Actor;
use anyhow::{Result, anyhow, bail, ensure};
use chrono::{DateTime, Utc};
use rmcp::model::Tool;
use serde_json::{Value, json};
use sqlx::{PgConnection, Row};
use std::env;
use uuid::Uuid;

/// Separate server-side opt-in flag mandatory for autonomous campaign grants.
pub const AUTONOMOUS_OUTREACH_ENV: &str = "COMET_AUTONOMOUS_OUTREACH";

const DEFAULT_NEW_CONTACTS_PER_DAY: i32 = 25;
const MAX_NEW_CONTACTS_PER_DAY: i64 = 1000;
const MAX_TOUCHES: i64 = 50;
const MAX_TOTAL_BUDGET: i64 = 100_000;

#[cfg(test)]
tokio::task_local! {
    static TEST_AUTONOMOUS_OUTREACH: Option<bool>;
}

/// Scope a deterministic `COMET_AUTONOMOUS_OUTREACH` state to the current async task in tests
/// without mutating process environment variables.
#[cfg(test)]
pub(crate) async fn with_autonomous_outreach<F, T>(enabled: bool, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    TEST_AUTONOMOUS_OUTREACH.scope(Some(enabled), fut).await
}

/// Returns `true` only when `COMET_AUTONOMOUS_OUTREACH=enabled` is explicitly set.
pub(super) fn autonomous_outreach_enabled() -> bool {
    #[cfg(test)]
    if let Ok(Some(flag)) = TEST_AUTONOMOUS_OUTREACH.try_with(|v| *v) {
        return flag;
    }
    env::var(AUTONOMOUS_OUTREACH_ENV).ok().as_deref() == Some("enabled")
}

/// MCP tool surface for autonomous grants: read-only `grant_list` only.
/// `grant_save` and `grant_revoke` are owner-only via `/api/command`.
#[allow(dead_code)] // Wired by coordinator in crm.rs / mcp.rs.
pub(crate) fn tools() -> Vec<Tool> {
    let uuid = json!({"type": "string", "format": "uuid"});
    let schema = json!({
        "type": "object",
        "properties": {
            "campaign_id": uuid,
            "sender_id": uuid,
            "scope": {
                "type": "string",
                "enum": ["campaign", "standing"],
                "description": "Filter by grant scope: campaign (single campaign) or standing (same frozen audience across campaigns)."
            },
            "active_only": {
                "type": "boolean",
                "description": "When true, return only unrevoked, unexpired grants within their outreach cutoff."
            },
            "after_id": uuid,
            "limit": {
                "type": "integer",
                "minimum": 1,
                "maximum": 100,
                "default": 25
            }
        },
        "required": [],
        "additionalProperties": false
    });
    vec![Tool::new(
        "grant_list",
        "List your bounded autonomous campaign and standing grants with scope, frozen audience version, limits, expiry, revocation state and current usage. Continue with after_id.",
        schema.as_object().unwrap().clone(),
    )]
}

/// Command entry point for `grant_save`, `grant_revoke` (owner-only via `/api/command`) and
/// `grant_list` (scoped to the caller for agents, workspace-wide for owners).
#[allow(dead_code)] // Wired by coordinator in crm.rs.
pub(crate) async fn run(t: &mut PgConnection, a: &Actor, name: &str, v: &Value) -> Result<Value> {
    ensure!(v.is_object(), "Arguments must be an object");
    match name {
        "grant_save" => save(t, a, v).await,
        "grant_revoke" => revoke(t, a, v).await,
        "grant_list" => list(t, a, v).await,
        _ => bail!("Unsupported grant command"),
    }
}

fn check_keys(v: &Value, allowed: &[&str]) -> Result<()> {
    let obj = v
        .as_object()
        .ok_or_else(|| anyhow!("Arguments must be an object"))?;
    ensure!(
        obj.keys().all(|k| allowed.contains(&k.as_str())),
        "Unknown argument"
    );
    Ok(())
}

fn bounded_i32(v: &Value, key: &str, min: i64, max: i64) -> Result<Option<i32>> {
    let Some(raw) = v.get(key) else {
        return Ok(None);
    };
    let n = raw
        .as_i64()
        .filter(|n| (min..=max).contains(n))
        .ok_or_else(|| anyhow!("{key} must be an integer between {min} and {max}"))?;
    Ok(Some(n as i32))
}

fn parse_timestamp(v: &Value, key: &str) -> Result<DateTime<Utc>> {
    string(v, key, 64)?
        .parse::<DateTime<Utc>>()
        .map_err(|_| anyhow!("{key} must be a valid RFC 3339 timestamp"))
}

fn parse_optional_nullable_timestamp(
    v: &Value,
    key: &str,
) -> Result<Option<Option<DateTime<Utc>>>> {
    let Some(raw) = v.get(key) else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(Some(None));
    }
    Ok(Some(Some(parse_timestamp(v, key)?)))
}

fn parse_grant_scope(v: &Value) -> Result<&'static str> {
    match v.get("scope") {
        None => Ok("campaign"),
        Some(_) => match string(v, "scope", 20)? {
            "campaign" => Ok("campaign"),
            "standing" => Ok("standing"),
            _ => bail!("Grant scope must be campaign or standing"),
        },
    }
}

fn parse_optional_grant_scope(v: &Value) -> Result<Option<&'static str>> {
    match v.get("scope") {
        None => Ok(None),
        Some(_) => Ok(Some(parse_grant_scope(v)?)),
    }
}

fn mode_allows_campaign_grants(autonomy_mode: &str) -> bool {
    matches!(autonomy_mode, "campaign" | "autonomous")
}

fn mode_allows_standing_grants(autonomy_mode: &str) -> bool {
    autonomy_mode == "autonomous"
}

#[derive(sqlx::FromRow)]
struct ActorAuthority {
    enabled: bool,
    human: bool,
    can_write: bool,
    send_mode: String,
    autonomy_mode: String,
}

async fn load_actor_authority(
    t: &mut PgConnection,
    w: Uuid,
    actor_id: Uuid,
) -> Result<Option<ActorAuthority>> {
    Ok(sqlx::query_as(
        "SELECT enabled, human, can_write, send_mode,
                coalesce(autonomy_mode, 'review') AS autonomy_mode
         FROM actors
         WHERE workspace_id=$1 AND id=$2
           AND id NOT IN (SELECT actor_id FROM system_actors)",
    )
    .bind(w)
    .bind(actor_id)
    .fetch_optional(t)
    .await?)
}

/// Verify that the calling agent holds non-review, non-denied grant authority in the database.
/// Called early during `plan_save` / `plan_preview` when `grant_id` is supplied.
pub(super) async fn ensure_actor_may_use_grants(t: &mut PgConnection, a: &Actor) -> Result<()> {
    ensure!(
        !a.human,
        "Grants authorize agents, not owners. Use plan_decide."
    );
    ensure!(
        a.can_write && a.send_mode == "allow",
        "Autonomous grants require send_mode allow"
    );
    let Some(auth) = load_actor_authority(t, a.workspace_id, a.id).await? else {
        bail!(sqlx::Error::RowNotFound);
    };
    ensure!(
        auth.enabled && !auth.human && auth.can_write && auth.send_mode == "allow",
        "Autonomous grants require send_mode allow"
    );
    ensure!(
        mode_allows_campaign_grants(&auth.autonomy_mode),
        "Review mode agents cannot use autonomous grants"
    );
    Ok(())
}

async fn verify_grant_owner(t: &mut PgConnection, w: Uuid, granted_by: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT 1 FROM actors
             WHERE workspace_id=$1 AND id=$2 AND human AND enabled
         )",
    )
    .bind(w)
    .bind(granted_by)
    .fetch_one(t)
    .await?)
}

async fn db_now(t: &mut PgConnection) -> Result<DateTime<Utc>> {
    Ok(sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(t)
        .await?)
}

async fn validate_sender_for_grant(
    t: &mut PgConnection,
    w: Uuid,
    sender_id: Uuid,
    channel: &str,
) -> Result<()> {
    let row: Option<(String, String, String, Option<String>, bool)> = sqlx::query_as(
        "SELECT channel, provider, address, credential_ref, enabled
         FROM sender_accounts
         WHERE workspace_id=$1 AND id=$2",
    )
    .bind(w)
    .bind(sender_id)
    .fetch_optional(&mut *t)
    .await?;
    let Some((sender_channel, provider, address, credential_ref, enabled)) = row else {
        bail!(sqlx::Error::RowNotFound);
    };
    ensure!(
        sender_channel == channel,
        "Sender channel does not match grant channel"
    );
    ensure!(enabled, "Sender is disabled");
    if provider == "unipile" {
        ensure!(
            channel != "linkedin",
            "LinkedIn delivery requires an individual owner decision"
        );
        ensure!(
            crate::live::enabled(),
            "Live Unipile delivery is disabled. Grants require an authorized sender."
        );
        ensure!(
            crate::live::sender_channel_allowed(w, sender_id, channel),
            "Sender is not authorized for this channel"
        );
        crate::unipile::ensure_live_sender_verified(
            t,
            w,
            sender_id,
            channel,
            &address,
            credential_ref.as_deref(),
        )
        .await?;
    }
    Ok(())
}

async fn freeze_audience_recipients(
    t: &mut PgConnection,
    w: Uuid,
    grant_id: Uuid,
    grant_version: i64,
    audience_id: Uuid,
    channel: &str,
) -> Result<u64> {
    let frozen = sqlx::query(
        r#"INSERT INTO campaign_grant_recipients(
               workspace_id, grant_id, grant_version, contact_id, contact_version, recipient
           )
           SELECT c.workspace_id, $2, $3, c.id, c.version, r.recipient
           FROM audience_members m
           JOIN contacts c ON c.workspace_id=m.workspace_id AND c.id=m.contact_id
           CROSS JOIN LATERAL (
               SELECT CASE
                   WHEN $5='email' THEN c.email
                   ELSE (
                       SELECT ca.address FROM contact_addresses ca
                       WHERE ca.workspace_id=c.workspace_id
                         AND ca.contact_id=c.id
                         AND ca.channel=$5
                   )
               END AS recipient
           ) r
           WHERE m.workspace_id=$1
             AND m.audience_id=$4
             AND m.active
             AND NOT c.suppressed
             AND coalesce(r.recipient, '')<>''
             AND NOT EXISTS(
                 SELECT 1 FROM subscriptions s
                 WHERE s.workspace_id=c.workspace_id AND s.contact_id=c.id AND NOT s.subscribed
                   AND coalesce((
                       SELECT x.detail->'subscribed'='false' FROM events x
                       WHERE x.workspace_id=s.workspace_id
                         AND x.contact_id=s.contact_id
                         AND x.kind='subscription.changed'
                         AND x.detail->>'topic'=s.topic
                       ORDER BY x.id DESC LIMIT 1
                   ), true)
             )"#,
    )
    .bind(w)
    .bind(grant_id)
    .bind(grant_version)
    .bind(audience_id)
    .bind(channel)
    .execute(t)
    .await?
    .rows_affected();
    Ok(frozen)
}

async fn copy_frozen_recipients(
    t: &mut PgConnection,
    w: Uuid,
    grant_id: Uuid,
    from_version: i64,
    to_version: i64,
    audience_id: Uuid,
    audience_version: i64,
) -> Result<u64> {
    let copied = sqlx::query(
        r#"INSERT INTO campaign_grant_recipients(
               workspace_id, grant_id, grant_version, contact_id, contact_version, recipient, revoked_at
           )
           SELECT gr.workspace_id, gr.grant_id, $4, gr.contact_id, gr.contact_version, gr.recipient,
                  CASE
                      WHEN gr.revoked_at IS NOT NULL THEN gr.revoked_at
                      WHEN EXISTS(
                          SELECT 1 FROM audience_versions av
                          WHERE av.workspace_id=$1 AND av.id=$5 AND av.version>$6
                            AND NOT coalesce(av.snapshot->'contact_ids' @> to_jsonb(gr.contact_id::text), false)
                      ) THEN now()
                      ELSE NULL
                  END
           FROM campaign_grant_recipients gr
           WHERE gr.workspace_id=$1 AND gr.grant_id=$2 AND gr.grant_version=$3"#,
    )
    .bind(w)
    .bind(grant_id)
    .bind(from_version)
    .bind(to_version)
    .bind(audience_id)
    .bind(audience_version)
    .execute(t)
    .await?
    .rows_affected();
    Ok(copied)
}

async fn remember_grant(
    t: &mut PgConnection,
    a: &Actor,
    grant_id: Uuid,
    grant_version: i64,
    snapshot: &Value,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO campaign_grant_versions(workspace_id, id, version, actor_id, snapshot, created_at)
         VALUES($1, $2, $3, $4, $5, clock_timestamp())",
    )
    .bind(a.workspace_id)
    .bind(grant_id)
    .bind(grant_version)
    .bind(a.id)
    .bind(snapshot)
    .execute(t)
    .await?;
    Ok(())
}

async fn grant_value(
    t: &mut PgConnection,
    w: Uuid,
    grant_id: Uuid,
    now: DateTime<Utc>,
) -> Result<Value> {
    Ok(sqlx::query_scalar(
        r#"SELECT jsonb_build_object(
               'id', g.id,
               'version', g.version,
               'agent_id', g.agent_id,
               'agent', a.name,
               'granted_by', g.granted_by,
               'campaign_id', g.campaign_id,
               'scope', g.scope,
               'audience_id', g.audience_id,
               'audience_version', g.audience_version,
               'sender_id', g.sender_id,
               'channel', g.channel,
               'expires_at', g.expires_at,
               'outreach_cutoff_at', g.outreach_cutoff_at,
               'max_new_contacts_per_day', g.max_new_contacts_per_day,
               'max_touches', g.max_touches,
               'total_budget', g.total_budget,
               'frozen_contacts', (
                   SELECT count(*) FROM campaign_grant_recipients gr
                   WHERE gr.workspace_id=g.workspace_id AND gr.grant_id=g.id AND gr.grant_version=g.version
               ),
               'active_frozen_contacts', (
                   SELECT count(*) FROM campaign_grant_recipients gr
                   WHERE gr.workspace_id=g.workspace_id AND gr.grant_id=g.id AND gr.grant_version=g.version
                     AND gr.revoked_at IS NULL
               ),
               'usage', jsonb_build_object(
                   'total_used', u.total_used,
                   'remaining_total_budget', greatest(g.total_budget - u.total_used, 0),
                   'new_contacts_24h', c24.new_24h,
                   'remaining_new_contacts_today', greatest(g.max_new_contacts_per_day - c24.new_24h, 0),
                   'contacts_reached', c24.total_contacts
               ),
               'status', CASE
                   WHEN g.revoked_at IS NOT NULL THEN 'revoked'
                   WHEN g.expires_at <= $3 THEN 'expired'
                   WHEN g.outreach_cutoff_at IS NOT NULL AND g.outreach_cutoff_at <= $3 THEN 'cutoff'
                   ELSE 'active'
               END,
               'active', (
                   g.revoked_at IS NULL
                   AND g.expires_at > $3
                   AND (g.outreach_cutoff_at IS NULL OR g.outreach_cutoff_at > $3)
               ),
               'revoked_at', g.revoked_at,
               'revoked_by', g.revoked_by,
               'revoked_reason', g.revoked_reason,
               'created_at', g.created_at,
               'updated_at', g.updated_at
           )
           FROM campaign_grants g
           JOIN actors a ON a.workspace_id=g.workspace_id AND a.id=g.agent_id
           CROSS JOIN LATERAL (
               SELECT count(*)::int AS total_used
               FROM campaign_grant_usage x
               WHERE x.workspace_id=g.workspace_id AND x.grant_id=g.id
           ) u
           CROSS JOIN LATERAL (
               SELECT count(*)::int AS total_contacts,
                      count(*) FILTER(WHERE x.first_claimed_at > $3 - interval '1 day')::int AS new_24h
               FROM campaign_grant_contacts x
               WHERE x.workspace_id=g.workspace_id AND x.grant_id=g.id
           ) c24
           WHERE g.workspace_id=$1 AND g.id=$2"#,
    )
    .bind(w)
    .bind(grant_id)
    .bind(now)
    .fetch_one(t)
    .await?)
}

#[derive(sqlx::FromRow)]
struct GrantRow {
    id: Uuid,
    agent_id: Uuid,
    granted_by: Uuid,
    campaign_id: Uuid,
    scope: String,
    audience_id: Uuid,
    audience_version: i64,
    sender_id: Uuid,
    channel: String,
    expires_at: DateTime<Utc>,
    outreach_cutoff_at: Option<DateTime<Utc>>,
    max_new_contacts_per_day: i32,
    max_touches: i32,
    total_budget: i32,
    revoked_at: Option<DateTime<Utc>>,
    version: i64,
    created_at: DateTime<Utc>,
}

async fn invalidate_stale_grant_decisions(
    t: &mut PgConnection,
    a: &Actor,
    grant_id: Uuid,
    now: DateTime<Utc>,
    reason_override: Option<&str>,
) -> Result<i64> {
    let count: i64 = sqlx::query_scalar(
        r#"WITH voided AS (
               UPDATE plan_decisions d
               SET invalidated_at=now(),
                   invalidated_reason=coalesce(
                       $4,
                       CASE
                           WHEN g.revoked_at IS NOT NULL THEN 'grant revoked'
                           WHEN g.expires_at <= $3 THEN 'grant expired'
                           WHEN g.outreach_cutoff_at IS NOT NULL AND g.outreach_cutoff_at <= $3 THEN 'grant outreach cutoff'
                           ELSE 'grant invalidated'
                       END
                   )
               FROM plan_details p, campaign_grants g
               WHERE d.workspace_id=$1
                 AND d.grant_id=$2
                 AND d.approved
                 AND d.invalidated_at IS NULL
                 AND d.id = (
                     SELECT x.id FROM plan_decisions x
                     WHERE x.workspace_id=d.workspace_id AND x.plan_id=d.plan_id
                     ORDER BY x.id DESC LIMIT 1
                 )
                 AND p.workspace_id=d.workspace_id
                 AND p.id=d.plan_id
                 AND g.workspace_id=$1
                 AND g.id=$2
                 AND (
                     ($4 IS NOT NULL AND $4='grant revoked')
                     OR p.approval <> 'approved'
                     OR g.expires_at <= $3
                     OR (g.outreach_cutoff_at IS NOT NULL AND g.outreach_cutoff_at <= $3)
                     OR (
                         (SELECT count(*) FROM campaign_grant_usage u
                          WHERE u.workspace_id=$1 AND u.grant_id=$2)
                         + (SELECT count(*) FROM plan_touches pt
                            WHERE pt.workspace_id=p.workspace_id AND pt.plan_id=p.id
                              AND NOT EXISTS(
                                  SELECT 1 FROM actions m
                                  WHERE m.workspace_id=pt.workspace_id AND m.touch_id=pt.id
                              ))
                     ) > g.total_budget
                     OR (
                         (SELECT count(*) FROM campaign_grant_usage u
                          WHERE u.workspace_id=$1 AND u.grant_id=$2 AND u.contact_id=p.contact_id)
                         + (SELECT count(*) FROM plan_touches pt
                            WHERE pt.workspace_id=p.workspace_id AND pt.plan_id=p.id
                              AND NOT EXISTS(
                                  SELECT 1 FROM actions m
                                  WHERE m.workspace_id=pt.workspace_id AND m.touch_id=pt.id
                              ))
                     ) > g.max_touches
                 )
               RETURNING d.plan_id, d.plan_version, p.contact_id, d.invalidated_reason
           ),
           logged AS (
               INSERT INTO events(workspace_id, actor_id, kind, contact_id, detail)
               SELECT $1, $5, 'plan.approval_invalidated', contact_id,
                      jsonb_build_object(
                          'id', plan_id,
                          'version', plan_version,
                          'grant_id', $2,
                          'reason', invalidated_reason
                      )
               FROM voided
               RETURNING 1
           )
           SELECT count(*) FROM logged"#,
    )
    .bind(a.workspace_id)
    .bind(grant_id)
    .bind(now)
    .bind(reason_override)
    .bind(a.id)
    .fetch_one(t)
    .await?;
    Ok(count)
}

async fn save(t: &mut PgConnection, a: &Actor, v: &Value) -> Result<Value> {
    ensure!(a.human, "Human authority required");
    ensure!(
        autonomous_outreach_enabled(),
        "Autonomous outreach is disabled. Set COMET_AUTONOMOUS_OUTREACH=enabled to manage autonomous grants."
    );
    check_keys(
        v,
        &[
            "id",
            "version",
            "agent_id",
            "campaign_id",
            "audience_version",
            "sender_id",
            "channel",
            "scope",
            "expires_at",
            "outreach_cutoff_at",
            "max_new_contacts_per_day",
            "max_touches",
            "total_budget",
        ],
    )?;

    let w = a.workspace_id;
    let now = db_now(t).await?;

    if v.get("id").is_some() {
        ensure!(
            v.get("agent_id").is_none()
                && v.get("campaign_id").is_none()
                && v.get("scope").is_none()
                && v.get("sender_id").is_none()
                && v.get("channel").is_none(),
            "A grant keeps its agent, campaign, scope, sender and channel. Create another grant."
        );
        let grant_id = id(v, "id")?;
        let seen = version(v)?;
        let old: GrantRow = sqlx::query_as(
            "SELECT id, agent_id, granted_by, campaign_id, scope, audience_id, audience_version,
                    sender_id, channel, expires_at, outreach_cutoff_at,
                    max_new_contacts_per_day, max_touches, total_budget,
                    revoked_at, version, created_at
             FROM campaign_grants
             WHERE workspace_id=$1 AND id=$2 AND version=$3
             FOR UPDATE",
        )
        .bind(w)
        .bind(grant_id)
        .bind(seen)
        .fetch_one(&mut *t)
        .await?;
        ensure!(
            old.revoked_at.is_none(),
            "A revoked grant cannot be edited. Create another grant."
        );
        let any_change = [
            "audience_version",
            "expires_at",
            "outreach_cutoff_at",
            "max_new_contacts_per_day",
            "max_touches",
            "total_budget",
        ]
        .iter()
        .any(|k| v.get(*k).is_some());
        ensure!(any_change, "Nothing to change");

        // Permanently materialize any currently invalid/expired approvals BEFORE mutating the
        // grant so extending expiry or raising limits can never revive a stale approval.
        let mut invalidated = invalidate_stale_grant_decisions(t, a, grant_id, now, None).await?;

        // Recheck current agent, campaign and sender state.
        let Some(auth) = load_actor_authority(t, w, old.agent_id).await? else {
            bail!(sqlx::Error::RowNotFound);
        };
        ensure!(!auth.human, "Grants can only be issued to an agent");
        ensure!(auth.enabled, "Agent is disabled");
        if old.scope == "standing" {
            ensure!(
                auth.can_write
                    && auth.send_mode == "allow"
                    && mode_allows_standing_grants(&auth.autonomy_mode),
                "Standing grants require an agent in autonomous mode"
            );
        }

        let (campaign_status, current_audience_version): (String, i64) = sqlx::query_as(
            "SELECT c.status, au.version
             FROM campaigns c
             JOIN audiences au ON au.workspace_id=c.workspace_id AND au.id=c.audience_id
             WHERE c.workspace_id=$1 AND c.id=$2",
        )
        .bind(w)
        .bind(old.campaign_id)
        .fetch_one(&mut *t)
        .await?;
        if old.scope == "campaign" {
            ensure!(
                !matches!(campaign_status.as_str(), "completed" | "cancelled"),
                "Campaign is already {campaign_status}"
            );
        }
        validate_sender_for_grant(t, w, old.sender_id, &old.channel).await?;

        let next_expires_at = if v.get("expires_at").is_some() {
            parse_timestamp(v, "expires_at")?
        } else {
            old.expires_at
        };
        ensure!(next_expires_at > now, "expires_at must be in the future");

        let next_cutoff = match parse_optional_nullable_timestamp(v, "outreach_cutoff_at")? {
            Some(c) => c,
            None => old.outreach_cutoff_at,
        };
        if let Some(cutoff) = next_cutoff {
            ensure!(cutoff > now, "outreach_cutoff_at must be in the future");
            ensure!(
                cutoff <= next_expires_at,
                "outreach_cutoff_at cannot be after expires_at"
            );
        }

        let next_daily = bounded_i32(v, "max_new_contacts_per_day", 1, MAX_NEW_CONTACTS_PER_DAY)?
            .unwrap_or(old.max_new_contacts_per_day);
        let next_max_touches =
            bounded_i32(v, "max_touches", 1, MAX_TOUCHES)?.unwrap_or(old.max_touches);
        let next_total_budget =
            bounded_i32(v, "total_budget", 1, MAX_TOTAL_BUDGET)?.unwrap_or(old.total_budget);

        let refreeze_audience = if let Some(raw_av) = v.get("audience_version") {
            let av = raw_av
                .as_i64()
                .filter(|n| *n > 0)
                .ok_or_else(|| anyhow!("A current audience_version is required"))?;
            ensure!(
                av == current_audience_version,
                "Audience version changed. Refresh and retry."
            );
            Some(av)
        } else {
            None
        };
        let next_audience_version = refreeze_audience.unwrap_or(old.audience_version);
        let next_version = old.version + 1;

        sqlx::query(
            "UPDATE campaign_grants
             SET audience_version=$3, expires_at=$4, outreach_cutoff_at=$5,
                 max_new_contacts_per_day=$6, max_touches=$7, total_budget=$8,
                 version=$9, updated_at=now()
             WHERE workspace_id=$1 AND id=$2",
        )
        .bind(w)
        .bind(grant_id)
        .bind(next_audience_version)
        .bind(next_expires_at)
        .bind(next_cutoff)
        .bind(next_daily)
        .bind(next_max_touches)
        .bind(next_total_budget)
        .bind(next_version)
        .execute(&mut *t)
        .await?;

        if refreeze_audience.is_some() {
            let frozen = freeze_audience_recipients(
                t,
                w,
                grant_id,
                next_version,
                old.audience_id,
                &old.channel,
            )
            .await?;
            ensure!(
                frozen > 0,
                "Audience has no eligible recipients for channel {}",
                old.channel
            );
        } else {
            copy_frozen_recipients(
                t,
                w,
                grant_id,
                old.version,
                next_version,
                old.audience_id,
                old.audience_version,
            )
            .await?;
        }

        // Recheck all remaining live approvals against the updated grant bounds and permissions.
        invalidated +=
            invalidate_stale_grant_decisions(t, a, grant_id, now, Some("grant updated")).await?;

        let out = grant_value(t, w, grant_id, now).await?;
        remember_grant(t, a, grant_id, next_version, &out).await?;
        event(
            t,
            a,
            "grant.saved",
            None,
            json!({
                "id": grant_id,
                "version": next_version,
                "action": "updated",
                "agent_id": old.agent_id,
                "campaign_id": old.campaign_id,
                "scope": old.scope,
                "audience_id": old.audience_id,
                "audience_version": next_audience_version,
                "sender_id": old.sender_id,
                "channel": old.channel,
                "expires_at": next_expires_at,
                "outreach_cutoff_at": next_cutoff,
                "max_new_contacts_per_day": next_daily,
                "max_touches": next_max_touches,
                "total_budget": next_total_budget,
                "frozen_contacts": out["frozen_contacts"],
                "invalidated_plans": invalidated
            }),
        )
        .await?;
        return Ok(out);
    }

    // Create a new grant.
    ensure!(
        v.get("version").is_none(),
        "version is only used when updating an existing grant"
    );
    let agent_id = id(v, "agent_id")?;
    let campaign_id = id(v, "campaign_id")?;
    let audience_version = v["audience_version"]
        .as_i64()
        .filter(|n| *n > 0)
        .ok_or_else(|| anyhow!("A current audience_version is required"))?;
    let sender_id = id(v, "sender_id")?;
    let channel = string(v, "channel", 20)?;
    ensure!(CHANNELS.contains(&channel), "Unknown channel");
    let scope = parse_grant_scope(v)?;
    let expires_at = parse_timestamp(v, "expires_at")?;
    ensure!(expires_at > now, "expires_at must be in the future");
    let outreach_cutoff_at = parse_optional_nullable_timestamp(v, "outreach_cutoff_at")?.flatten();
    if let Some(cutoff) = outreach_cutoff_at {
        ensure!(cutoff > now, "outreach_cutoff_at must be in the future");
        ensure!(
            cutoff <= expires_at,
            "outreach_cutoff_at cannot be after expires_at"
        );
    }
    let max_new_contacts_per_day =
        bounded_i32(v, "max_new_contacts_per_day", 1, MAX_NEW_CONTACTS_PER_DAY)?
            .unwrap_or(DEFAULT_NEW_CONTACTS_PER_DAY);
    let max_touches = bounded_i32(v, "max_touches", 1, MAX_TOUCHES)?
        .ok_or_else(|| anyhow!("max_touches must be an integer between 1 and {MAX_TOUCHES}"))?;
    let total_budget = bounded_i32(v, "total_budget", 1, MAX_TOTAL_BUDGET)?.ok_or_else(|| {
        anyhow!("total_budget must be an integer between 1 and {MAX_TOTAL_BUDGET}")
    })?;

    let Some(auth) = load_actor_authority(t, w, agent_id).await? else {
        bail!(sqlx::Error::RowNotFound);
    };
    ensure!(
        !auth.human,
        "Grants can only be issued to an agent, not a human owner"
    );
    ensure!(auth.enabled, "Agent is disabled");
    if scope == "standing" {
        ensure!(
            auth.can_write
                && auth.send_mode == "allow"
                && mode_allows_standing_grants(&auth.autonomy_mode),
            "Standing grants require an agent in autonomous mode"
        );
    }

    let camp: Option<(Uuid, String, i64)> = sqlx::query_as(
        "SELECT c.audience_id, c.status, au.version
         FROM campaigns c
         JOIN audiences au ON au.workspace_id=c.workspace_id AND au.id=c.audience_id
         WHERE c.workspace_id=$1 AND c.id=$2",
    )
    .bind(w)
    .bind(campaign_id)
    .fetch_optional(&mut *t)
    .await?;
    let Some((audience_id, campaign_status, current_audience_version)) = camp else {
        bail!(sqlx::Error::RowNotFound);
    };
    ensure!(
        !matches!(campaign_status.as_str(), "completed" | "cancelled"),
        "Campaign is already {campaign_status}"
    );
    ensure!(
        current_audience_version == audience_version,
        "Audience version changed. Refresh and retry."
    );

    validate_sender_for_grant(t, w, sender_id, channel).await?;

    let grant_id: Uuid = sqlx::query_scalar(
        "INSERT INTO campaign_grants(
             workspace_id, agent_id, granted_by, campaign_id, scope, audience_id, audience_version,
             sender_id, channel, expires_at, outreach_cutoff_at,
             max_new_contacts_per_day, max_touches, total_budget
         ) VALUES($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
         RETURNING id",
    )
    .bind(w)
    .bind(agent_id)
    .bind(a.id)
    .bind(campaign_id)
    .bind(scope)
    .bind(audience_id)
    .bind(audience_version)
    .bind(sender_id)
    .bind(channel)
    .bind(expires_at)
    .bind(outreach_cutoff_at)
    .bind(max_new_contacts_per_day)
    .bind(max_touches)
    .bind(total_budget)
    .fetch_one(&mut *t)
    .await?;

    let frozen = freeze_audience_recipients(t, w, grant_id, 1, audience_id, channel).await?;
    ensure!(
        frozen > 0,
        "Audience has no eligible recipients for channel {channel}"
    );

    let out = grant_value(t, w, grant_id, now).await?;
    remember_grant(t, a, grant_id, 1, &out).await?;
    event(
        t,
        a,
        "grant.saved",
        None,
        json!({
            "id": grant_id,
            "version": 1,
            "action": "created",
            "agent_id": agent_id,
            "campaign_id": campaign_id,
            "scope": scope,
            "audience_id": audience_id,
            "audience_version": audience_version,
            "sender_id": sender_id,
            "channel": channel,
            "expires_at": expires_at,
            "outreach_cutoff_at": outreach_cutoff_at,
            "max_new_contacts_per_day": max_new_contacts_per_day,
            "max_touches": max_touches,
            "total_budget": total_budget,
            "frozen_contacts": frozen,
            "invalidated_plans": 0
        }),
    )
    .await?;
    Ok(out)
}

async fn revoke(t: &mut PgConnection, a: &Actor, v: &Value) -> Result<Value> {
    ensure!(a.human, "Human authority required");
    check_keys(v, &["id", "version", "reason"])?;

    let w = a.workspace_id;
    let grant_id = id(v, "id")?;
    let expected_version = if v.get("version").is_some() {
        Some(version(v)?)
    } else {
        None
    };
    let reason = optional(v, "reason", 500)?.filter(|s| !s.is_empty());
    let now = db_now(t).await?;

    let old: GrantRow = sqlx::query_as(
        "SELECT id, agent_id, granted_by, campaign_id, scope, audience_id, audience_version,
                sender_id, channel, expires_at, outreach_cutoff_at,
                max_new_contacts_per_day, max_touches, total_budget,
                revoked_at, version, created_at
         FROM campaign_grants
         WHERE workspace_id=$1 AND id=$2
         FOR UPDATE",
    )
    .bind(w)
    .bind(grant_id)
    .fetch_one(&mut *t)
    .await?;

    ensure!(old.revoked_at.is_none(), "Grant is already revoked");
    if let Some(seen) = expected_version {
        ensure!(old.version == seen, sqlx::Error::RowNotFound);
    }

    let next_version = old.version + 1;
    sqlx::query(
        "UPDATE campaign_grants
         SET revoked_at=now(), revoked_by=$3, revoked_reason=$4, version=$5, updated_at=now()
         WHERE workspace_id=$1 AND id=$2",
    )
    .bind(w)
    .bind(grant_id)
    .bind(a.id)
    .bind(reason)
    .bind(next_version)
    .execute(&mut *t)
    .await?;

    copy_frozen_recipients(
        t,
        w,
        grant_id,
        old.version,
        next_version,
        old.audience_id,
        old.audience_version,
    )
    .await?;

    let invalidated =
        invalidate_stale_grant_decisions(t, a, grant_id, now, Some("grant revoked")).await?;

    let out = grant_value(t, w, grant_id, now).await?;
    remember_grant(t, a, grant_id, next_version, &out).await?;
    event(
        t,
        a,
        "grant.revoked",
        None,
        json!({
            "id": grant_id,
            "version": next_version,
            "agent_id": old.agent_id,
            "campaign_id": old.campaign_id,
            "scope": old.scope,
            "sender_id": old.sender_id,
            "channel": old.channel,
            "reason": reason,
            "invalidated_plans": invalidated
        }),
    )
    .await?;
    Ok(out)
}

async fn list(t: &mut PgConnection, a: &Actor, v: &Value) -> Result<Value> {
    check_keys(
        v,
        &[
            "agent_id",
            "campaign_id",
            "sender_id",
            "scope",
            "active_only",
            "after_id",
            "limit",
        ],
    )?;
    let w = a.workspace_id;
    let limit = v["limit"].as_i64().unwrap_or(25).clamp(1, 100);
    let requested_agent = optional_id(v, "agent_id")?;
    let agent_filter = if a.human {
        requested_agent
    } else {
        ensure!(
            requested_agent.is_none_or(|x| x == a.id),
            "Agents can only list their own grants"
        );
        Some(a.id)
    };
    let campaign_filter = optional_id(v, "campaign_id")?;
    let sender_filter = optional_id(v, "sender_id")?;
    let scope_filter = parse_optional_grant_scope(v)?;
    let active_only = v
        .get("active_only")
        .map(|_| flag(v, "active_only"))
        .transpose()?
        .unwrap_or(false);
    let after = optional_id(v, "after_id")?;
    let now = db_now(t).await?;

    let rows: Vec<Value> = sqlx::query_scalar(
        r#"SELECT jsonb_build_object(
               'id', g.id,
               'version', g.version,
               'agent_id', g.agent_id,
               'sender_enabled', sender.enabled,
               'campaign_status', anchor.status,
               'agent', a.name,
               'granted_by', g.granted_by,
               'campaign_id', g.campaign_id,
               'scope', g.scope,
               'audience_id', g.audience_id,
               'audience_version', g.audience_version,
               'sender_id', g.sender_id,
               'channel', g.channel,
               'expires_at', g.expires_at,
               'outreach_cutoff_at', g.outreach_cutoff_at,
               'max_new_contacts_per_day', g.max_new_contacts_per_day,
               'max_touches', g.max_touches,
               'total_budget', g.total_budget,
               'frozen_contacts', (
                   SELECT count(*) FROM campaign_grant_recipients gr
                   WHERE gr.workspace_id=g.workspace_id AND gr.grant_id=g.id AND gr.grant_version=g.version
               ),
               'active_frozen_contacts', (
                   SELECT count(*) FROM campaign_grant_recipients gr
                   WHERE gr.workspace_id=g.workspace_id AND gr.grant_id=g.id AND gr.grant_version=g.version
                     AND gr.revoked_at IS NULL
               ),
               'usage', jsonb_build_object(
                   'total_used', u.total_used,
                   'remaining_total_budget', greatest(g.total_budget - u.total_used, 0),
                   'new_contacts_24h', c24.new_24h,
                   'remaining_new_contacts_today', greatest(g.max_new_contacts_per_day - c24.new_24h, 0),
                   'contacts_reached', c24.total_contacts
               ),
               'status', CASE
                   WHEN g.revoked_at IS NOT NULL THEN 'revoked'
                   WHEN g.expires_at <= $7 THEN 'expired'
                   WHEN g.outreach_cutoff_at IS NOT NULL AND g.outreach_cutoff_at <= $7 THEN 'cutoff'
                   ELSE 'active'
               END,
               'active', (
                   g.revoked_at IS NULL
                   AND g.expires_at > $7
                   AND (g.outreach_cutoff_at IS NULL OR g.outreach_cutoff_at > $7)
               ),
               'revoked_at', g.revoked_at,
               'revoked_by', g.revoked_by,
               'revoked_reason', g.revoked_reason,
               'created_at', g.created_at,
               'updated_at', g.updated_at
           )
           FROM campaign_grants g
           JOIN actors a ON a.workspace_id=g.workspace_id AND a.id=g.agent_id
           JOIN campaigns anchor ON anchor.workspace_id=g.workspace_id AND anchor.id=g.campaign_id
           JOIN sender_accounts sender ON sender.workspace_id=g.workspace_id AND sender.id=g.sender_id
           CROSS JOIN LATERAL (
               SELECT count(*)::int AS total_used
               FROM campaign_grant_usage x
               WHERE x.workspace_id=g.workspace_id AND x.grant_id=g.id
           ) u
           CROSS JOIN LATERAL (
               SELECT count(*)::int AS total_contacts,
                      count(*) FILTER(WHERE x.first_claimed_at > $7 - interval '1 day')::int AS new_24h
               FROM campaign_grant_contacts x
               WHERE x.workspace_id=g.workspace_id AND x.grant_id=g.id
           ) c24
           WHERE g.workspace_id=$1
             AND ($2::uuid IS NULL OR g.agent_id=$2)
             AND ($3::uuid IS NULL OR g.campaign_id=$3)
             AND ($4::uuid IS NULL OR g.sender_id=$4)
             AND (NOT $5 OR (
                 g.revoked_at IS NULL
                 AND g.expires_at > $7
                 AND (g.outreach_cutoff_at IS NULL OR g.outreach_cutoff_at > $7)
             ))
             AND ($6::uuid IS NULL OR g.id>$6)
             AND ($9::text IS NULL OR g.scope=$9)
           ORDER BY g.id
           LIMIT $8"#,
    )
    .bind(w)
    .bind(agent_filter)
    .bind(campaign_filter)
    .bind(sender_filter)
    .bind(active_only)
    .bind(after)
    .bind(now)
    .bind(limit)
    .bind(scope_filter)
    .fetch_all(t)
    .await?;

    Ok(json!({
        "after_id": rows.last().map(|x| &x["id"]),
        "autonomous_outreach_enabled": autonomous_outreach_enabled(),
        "grants": rows
    }))
}

/// Mark frozen grant recipients revoked when an audience edit removes contacts, so later
/// re-addition cannot restore eligibility under the old grant snapshot.
pub(super) async fn revoke_removed_audience_members(
    t: &mut PgConnection,
    w: Uuid,
    audience_id: Uuid,
    removed: &[Uuid],
) -> Result<()> {
    if removed.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "UPDATE campaign_grant_recipients gr
         SET revoked_at=now()
         FROM campaign_grants g
         WHERE gr.workspace_id=$1
           AND gr.revoked_at IS NULL
           AND gr.contact_id=ANY($3)
           AND g.workspace_id=gr.workspace_id
           AND g.id=gr.grant_id
           AND g.audience_id=$2",
    )
    .bind(w)
    .bind(audience_id)
    .bind(removed)
    .execute(t)
    .await?;
    Ok(())
}

/// Verify that `plan_id` (at `plan_version`) is completely in scope of `grant_id` for `a` and
/// record a grant-backed approval decision plus audit event. Refuses any out-of-scope plan or
/// permission escalation.
pub(super) async fn authorize_plan(
    t: &mut PgConnection,
    a: &Actor,
    grant_id: Uuid,
    plan_id: Uuid,
    plan_version: i64,
    contact_id: Uuid,
) -> Result<()> {
    ensure!(
        !a.human,
        "Grants authorize agents, not owners. Use plan_decide."
    );
    ensure!(
        autonomous_outreach_enabled(),
        "Autonomous outreach is disabled"
    );
    ensure!(
        a.can_write && a.send_mode == "allow",
        "Autonomous grants require send_mode allow"
    );

    let w = a.workspace_id;
    let Some(auth) = load_actor_authority(t, w, a.id).await? else {
        bail!(sqlx::Error::RowNotFound);
    };
    ensure!(
        auth.enabled && !auth.human && auth.can_write && auth.send_mode == "allow",
        "Autonomous grants require send_mode allow"
    );
    ensure!(
        mode_allows_campaign_grants(&auth.autonomy_mode),
        "Review mode agents cannot use autonomous grants"
    );
    let now = db_now(t).await?;

    let grant: GrantRow = sqlx::query_as(
        "SELECT id, agent_id, granted_by, campaign_id, scope, audience_id, audience_version,
                sender_id, channel, expires_at, outreach_cutoff_at,
                max_new_contacts_per_day, max_touches, total_budget,
                revoked_at, version, created_at
         FROM campaign_grants
         WHERE workspace_id=$1 AND id=$2
         FOR UPDATE",
    )
    .bind(w)
    .bind(grant_id)
    .fetch_one(&mut *t)
    .await?;

    ensure!(
        grant.agent_id == a.id,
        "Grant does not belong to this agent"
    );
    ensure!(
        verify_grant_owner(t, w, grant.granted_by).await?,
        "Grant owner approval is no longer valid"
    );
    if grant.scope == "standing" {
        ensure!(
            mode_allows_standing_grants(&auth.autonomy_mode),
            "Standing grants require autonomous mode"
        );
    }
    ensure!(grant.revoked_at.is_none(), "Grant has been revoked");
    ensure!(grant.expires_at > now, "Grant has expired");
    if let Some(cutoff) = grant.outreach_cutoff_at {
        ensure!(cutoff > now, "Grant outreach cutoff has passed");
    }

    let plan_row = sqlx::query(
        "SELECT p.campaign_id, p.audience_id, p.contact_id, p.contact_version, p.status,
                c.status AS campaign_status, ct.version AS live_contact_version,
                ct.suppressed, am.active AS audience_active,
                CASE
                    WHEN $4='email' THEN ct.email
                    ELSE (
                        SELECT ca.address FROM contact_addresses ca
                        WHERE ca.workspace_id=ct.workspace_id
                          AND ca.contact_id=ct.id
                          AND ca.channel=$4
                    )
                END AS live_recipient
         FROM outreach_plans p
         JOIN campaigns c ON c.workspace_id=p.workspace_id AND c.id=p.campaign_id
         JOIN contacts ct ON ct.workspace_id=p.workspace_id AND ct.id=p.contact_id
         JOIN audience_members am
           ON am.workspace_id=p.workspace_id
          AND am.audience_id=p.audience_id
          AND am.contact_id=p.contact_id
         WHERE p.workspace_id=$1 AND p.id=$2 AND p.version=$3",
    )
    .bind(w)
    .bind(plan_id)
    .bind(plan_version)
    .bind(&grant.channel)
    .fetch_one(&mut *t)
    .await?;

    let plan_campaign_id: Uuid = plan_row.get("campaign_id");
    let plan_audience_id: Uuid = plan_row.get("audience_id");
    let plan_contact_id: Uuid = plan_row.get("contact_id");
    let plan_contact_version: i64 = plan_row.get("contact_version");
    let plan_status: String = plan_row.get("status");
    let campaign_status: String = plan_row.get("campaign_status");
    let live_contact_version: i64 = plan_row.get("live_contact_version");
    let suppressed: bool = plan_row.get("suppressed");
    let audience_active: bool = plan_row.get("audience_active");
    let live_recipient: Option<String> = plan_row.get("live_recipient");

    ensure!(plan_contact_id == contact_id, "Plan contact mismatch");
    ensure!(
        plan_audience_id == grant.audience_id
            && (grant.scope == "standing" || plan_campaign_id == grant.campaign_id),
        if grant.scope == "standing" {
            "Plan audience is outside grant scope"
        } else {
            "Plan campaign is outside grant scope"
        }
    );
    ensure!(
        !matches!(campaign_status.as_str(), "completed" | "cancelled"),
        "Campaign is already {campaign_status}"
    );
    ensure!(
        matches!(plan_status.as_str(), "active" | "paused"),
        "Plan state {plan_status} cannot be authorized under a grant"
    );
    ensure!(
        !suppressed && audience_active,
        "Contact is suppressed or outside the audience"
    );

    // An owner's explicit rejection of this plan after the grant was created outranks the grant.
    let owner_rejected: bool = sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT 1 FROM plan_decisions d
             JOIN actors o ON o.workspace_id=d.workspace_id AND o.id=d.actor_id AND o.human
             WHERE d.workspace_id=$1 AND d.plan_id=$2 AND NOT d.approved AND d.created_at>=$3
         )",
    )
    .bind(w)
    .bind(plan_id)
    .bind(grant.created_at)
    .fetch_one(&mut *t)
    .await?;
    ensure!(
        !owner_rejected,
        "An owner rejected this plan. Owner approval is required."
    );

    let opted_out: bool = sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT 1 FROM subscriptions s
             WHERE s.workspace_id=$1 AND s.contact_id=$2 AND NOT s.subscribed
               AND coalesce((
                   SELECT x.detail->'subscribed'='false' FROM events x
                   WHERE x.workspace_id=s.workspace_id
                     AND x.contact_id=s.contact_id
                     AND x.kind='subscription.changed'
                     AND x.detail->>'topic'=s.topic
                   ORDER BY x.id DESC LIMIT 1
               ), true)
         )",
    )
    .bind(w)
    .bind(contact_id)
    .fetch_one(&mut *t)
    .await?;
    ensure!(!opted_out, "Contact opted out");

    // Verify frozen audience snapshot (membership, contact version and recipient).
    let frozen: Option<(i64, String, Option<DateTime<Utc>>)> = sqlx::query_as(
        "SELECT contact_version, recipient, revoked_at
         FROM campaign_grant_recipients
         WHERE workspace_id=$1 AND grant_id=$2 AND grant_version=$3 AND contact_id=$4",
    )
    .bind(w)
    .bind(grant.id)
    .bind(grant.version)
    .bind(contact_id)
    .fetch_optional(&mut *t)
    .await?;
    let Some((frozen_contact_version, frozen_recipient, frozen_revoked_at)) = frozen else {
        bail!("Contact is not in the grant's frozen audience snapshot");
    };
    ensure!(
        frozen_revoked_at.is_none(),
        "Contact was removed from the audience after the grant was created"
    );
    let removed_later: bool = sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT 1 FROM audience_versions av
             WHERE av.workspace_id=$1 AND av.id=$2 AND av.version>$3
               AND NOT coalesce(av.snapshot->'contact_ids' @> to_jsonb($4::text), false)
         )",
    )
    .bind(w)
    .bind(grant.audience_id)
    .bind(grant.audience_version)
    .bind(contact_id.to_string())
    .fetch_one(&mut *t)
    .await?;
    ensure!(
        !removed_later,
        "Contact was removed from the audience after the grant was created"
    );
    ensure!(
        plan_contact_version == frozen_contact_version
            && live_contact_version == frozen_contact_version,
        "Contact version changed since the grant froze this audience"
    );
    ensure!(
        live_recipient.as_deref() == Some(frozen_recipient.as_str()),
        "Contact recipient changed since the grant froze this audience"
    );

    // Check sender state and live authorization.
    let (sender_provider, sender_enabled): (String, bool) = sqlx::query_as(
        "SELECT provider, enabled FROM sender_accounts
         WHERE workspace_id=$1 AND id=$2 AND channel=$3",
    )
    .bind(w)
    .bind(grant.sender_id)
    .bind(&grant.channel)
    .fetch_one(&mut *t)
    .await?;
    ensure!(sender_enabled, "Grant sender is disabled");
    if sender_provider == "unipile" {
        ensure!(
            grant.channel != "linkedin",
            "LinkedIn delivery requires an individual owner decision"
        );
        ensure!(crate::live::enabled(), "Live Unipile delivery is disabled");
        ensure!(
            crate::live::allowed(w, grant.sender_id, &grant.channel, &frozen_recipient),
            "Recipient is not authorized for live delivery under COMET_UNIPILE_TEST_ROUTES"
        );
    }

    // Check every touch against grant sender, channel, recipient, expiry/cutoff and ceilings.
    let total_touches: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM plan_touches WHERE workspace_id=$1 AND plan_id=$2",
    )
    .bind(w)
    .bind(plan_id)
    .fetch_one(&mut *t)
    .await?;
    ensure!(
        total_touches <= i64::from(grant.max_touches),
        "Plan exceeds grant max_touches ({})",
        grant.max_touches
    );

    #[derive(sqlx::FromRow)]
    struct UndeliveredTouch {
        channel: String,
        sender_id: Uuid,
        recipient: String,
        due_at: DateTime<Utc>,
    }
    let undelivered: Vec<UndeliveredTouch> = sqlx::query_as(
        "SELECT t.channel, t.sender_id, t.recipient, t.due_at
         FROM plan_touches t
         WHERE t.workspace_id=$1 AND t.plan_id=$2
           AND NOT EXISTS(
               SELECT 1 FROM actions m
               WHERE m.workspace_id=t.workspace_id AND m.touch_id=t.id
           )",
    )
    .bind(w)
    .bind(plan_id)
    .fetch_all(&mut *t)
    .await?;
    ensure!(
        !undelivered.is_empty(),
        "Grant authorization requires at least one undelivered touch"
    );
    for touch in &undelivered {
        ensure!(
            touch.sender_id == grant.sender_id,
            "Touch sender is outside grant scope"
        );
        ensure!(
            touch.channel == grant.channel,
            "Touch channel is outside grant scope"
        );
        ensure!(
            touch.recipient == frozen_recipient,
            "Touch recipient does not match grant frozen recipient"
        );
        ensure!(
            touch.due_at <= grant.expires_at,
            "Touch due_at exceeds grant expiry"
        );
        if let Some(cutoff) = grant.outreach_cutoff_at {
            ensure!(
                touch.due_at <= cutoff,
                "Touch due_at exceeds grant outreach cutoff"
            );
        }
    }

    let (used_total, used_for_contact): (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER(WHERE contact_id=$3)
         FROM campaign_grant_usage
         WHERE workspace_id=$1 AND grant_id=$2",
    )
    .bind(w)
    .bind(grant.id)
    .bind(contact_id)
    .fetch_one(&mut *t)
    .await?;
    let planned_undelivered = undelivered.len() as i64;
    ensure!(
        used_for_contact + planned_undelivered <= i64::from(grant.max_touches),
        "Plan exceeds grant max_touches ({})",
        grant.max_touches
    );
    ensure!(
        used_total + planned_undelivered <= i64::from(grant.total_budget),
        "Plan exceeds remaining grant total_budget"
    );

    sqlx::query(
        "INSERT INTO plan_decisions(workspace_id, plan_id, plan_version, actor_id, approved, grant_id, grant_version)
         VALUES($1, $2, $3, $4, true, $5, $6)",
    )
    .bind(w)
    .bind(plan_id)
    .bind(plan_version)
    .bind(a.id)
    .bind(grant.id)
    .bind(grant.version)
    .execute(&mut *t)
    .await?;

    event(
        t,
        a,
        "plan.auto_authorized",
        Some(contact_id),
        json!({
            "id": plan_id,
            "campaign_id": plan_campaign_id,
            "version": plan_version,
            "grant_id": grant.id,
            "grant_version": grant.version,
            "grant_scope": grant.scope,
            "granted_by": grant.granted_by
        }),
    )
    .await?;

    Ok(())
}

/// Recheck a grant-backed approval when resuming a paused plan (`status: "active"`).
/// Refuses resuming while `COMET_AUTONOMOUS_OUTREACH` is off and permanently invalidates any
/// stale grant approval so it can never be revived later. Ordinary owner approvals stay intact.
pub(super) async fn recheck_on_plan_resume(
    t: &mut PgConnection,
    a: &Actor,
    plan_id: Uuid,
) -> Result<()> {
    let w = a.workspace_id;
    type Decision = (i64, Option<Uuid>, bool, Option<DateTime<Utc>>);
    let latest: Option<Decision> = sqlx::query_as(
        "SELECT id, grant_id, approved, invalidated_at
         FROM plan_decisions
         WHERE workspace_id=$1 AND plan_id=$2
         ORDER BY id DESC LIMIT 1",
    )
    .bind(w)
    .bind(plan_id)
    .fetch_optional(&mut *t)
    .await?;
    let Some((decision_id, Some(grant_id), true, None)) = latest else {
        return Ok(());
    };
    ensure!(
        autonomous_outreach_enabled(),
        "Autonomous outreach is disabled"
    );
    let (approval, contact_id, plan_version): (String, Uuid, i64) = sqlx::query_as(
        "SELECT p.approval, p.contact_id, d.plan_version
         FROM plan_details p
         JOIN plan_decisions d ON d.workspace_id=p.workspace_id AND d.id=$3
         WHERE p.workspace_id=$1 AND p.id=$2",
    )
    .bind(w)
    .bind(plan_id)
    .bind(decision_id)
    .fetch_one(&mut *t)
    .await?;
    if approval != "approved" {
        sqlx::query(
            "UPDATE plan_decisions
             SET invalidated_at=now(), invalidated_reason='grant invalidated'
             WHERE workspace_id=$1 AND id=$2 AND invalidated_at IS NULL",
        )
        .bind(w)
        .bind(decision_id)
        .execute(&mut *t)
        .await?;
        event(
            t,
            a,
            "plan.approval_invalidated",
            Some(contact_id),
            json!({
                "id": plan_id,
                "version": plan_version,
                "grant_id": grant_id,
                "reason": "grant invalidated"
            }),
        )
        .await?;
    }
    Ok(())
}

/// Summary of grant quotas attached to `plan_preview` when `grant_id` is supplied.
pub(super) async fn preview_summary(
    t: &mut PgConnection,
    w: Uuid,
    grant_id: Uuid,
    contact_id: Uuid,
    planned_undelivered: usize,
) -> Result<Value> {
    let now = db_now(t).await?;
    let row = sqlx::query(
        r#"SELECT g.id, g.version, g.scope, g.expires_at, g.outreach_cutoff_at,
                  g.max_new_contacts_per_day, g.max_touches, g.total_budget,
                  (SELECT count(*)::int FROM campaign_grant_usage u
                   WHERE u.workspace_id=g.workspace_id AND u.grant_id=g.id) AS total_used,
                  (SELECT count(*)::int FROM campaign_grant_contacts c
                   WHERE c.workspace_id=g.workspace_id AND c.grant_id=g.id
                     AND c.first_claimed_at > $4 - interval '1 day') AS new_contacts_24h,
                  EXISTS(SELECT 1 FROM campaign_grant_contacts c
                         WHERE c.workspace_id=g.workspace_id AND c.grant_id=g.id
                           AND c.contact_id=$3) AS contact_already_counted
           FROM campaign_grants g
           WHERE g.workspace_id=$1 AND g.id=$2"#,
    )
    .bind(w)
    .bind(grant_id)
    .bind(contact_id)
    .bind(now)
    .fetch_one(t)
    .await?;

    let max_daily: i32 = row.get("max_new_contacts_per_day");
    let max_touches: i32 = row.get("max_touches");
    let total_budget: i32 = row.get("total_budget");
    let total_used: i32 = row.get("total_used");
    let new_24h: i32 = row.get("new_contacts_24h");
    let already_counted: bool = row.get("contact_already_counted");
    let remaining_daily = (max_daily - new_24h).max(0);
    let remaining_budget = (total_budget - total_used).max(0);
    let mut warnings: Vec<&str> = vec![];
    if !already_counted && remaining_daily == 0 {
        warnings.push("grant daily new contacts limit currently reached");
    }

    Ok(json!({
        "id": row.get::<Uuid, _>("id"),
        "version": row.get::<i64, _>("version"),
        "scope": row.get::<String, _>("scope"),
        "auto_authorized": true,
        "expires_at": row.get::<DateTime<Utc>, _>("expires_at"),
        "outreach_cutoff_at": row.get::<Option<DateTime<Utc>>, _>("outreach_cutoff_at"),
        "max_new_contacts_per_day": max_daily,
        "max_touches": max_touches,
        "total_budget": total_budget,
        "planned_undelivered_touches": planned_undelivered,
        "total_used": total_used,
        "remaining_total_budget": remaining_budget,
        "new_contacts_24h": new_24h,
        "remaining_new_contacts_today": remaining_daily,
        "contact_already_counted": already_counted,
        "warnings": warnings
    }))
}

/// Execution-time enforcement hook wired by the delivery worker at claim/dispatch.
///
/// - Ordinary owner-approved touches (`plan_decisions.grant_id IS NULL`) return `Ok(None)` without
///   touching grant state.
/// - Grant-authorized touches lock the grant row `FOR UPDATE`, verify `COMET_AUTONOMOUS_OUTREACH`,
///   `live::allowed` (for `unipile` senders), grant expiry/revocation, outreach cutoffs, current
///   agent permission (`enabled && send_mode == 'allow'`), frozen membership/contact_version/recipient,
///   suppression/opt-out, and atomically check & reserve `total_budget`, `max_touches` and rolling
///   24h `max_new_contacts_per_day`.
/// - Idempotent per `touch_id` (retries of an already-reserved touch re-check all live constraints
///   and budgets without double-counting). Transaction rollback automatically releases any
///   uncommitted quota reservation.
#[allow(dead_code)] // Wired by coordinator in delivery.rs at claim/dispatch.
pub(crate) async fn hold(t: &mut PgConnection, w: Uuid, touch: Uuid) -> Result<Option<String>> {
    let now = db_now(t).await?;
    hold_at(t, now, w, touch).await
}

async fn hold_at(
    t: &mut PgConnection,
    now: DateTime<Utc>,
    w: Uuid,
    touch: Uuid,
) -> Result<Option<String>> {
    #[derive(sqlx::FromRow)]
    struct TouchContext {
        plan_id: Uuid,
        campaign_id: Uuid,
        audience_id: Uuid,
        contact_id: Uuid,
        plan_actor_id: Uuid,
        plan_contact_version: i64,
        plan_content_version: i64,
        plan_status: String,
        plan_stop_at: Option<DateTime<Utc>>,
        campaign_status: String,
        channel: String,
        sender_id: Uuid,
        touch_recipient: String,
        due_at: DateTime<Utc>,
        sender_provider: String,
        sender_enabled: bool,
        actor_enabled: bool,
        actor_human: bool,
        actor_can_write: bool,
        actor_send_mode: String,
        actor_autonomy_mode: String,
        contact_version: i64,
        contact_suppressed: bool,
        audience_active: bool,
        live_recipient: Option<String>,
        decision_approved: Option<bool>,
        decision_plan_version: Option<i64>,
        decision_invalidated_at: Option<DateTime<Utc>>,
        grant_id: Option<Uuid>,
    }

    let Some(ctx): Option<TouchContext> = sqlx::query_as(
        r#"SELECT p.id AS plan_id, p.campaign_id, p.audience_id, p.contact_id,
                  p.actor_id AS plan_actor_id, p.contact_version AS plan_contact_version,
                  p.content_version AS plan_content_version, p.status AS plan_status,
                  p.stop_at AS plan_stop_at, c.status AS campaign_status,
                  t.channel, t.sender_id, t.recipient AS touch_recipient, t.due_at,
                  s.provider AS sender_provider, s.enabled AS sender_enabled,
                  a.enabled AS actor_enabled, a.human AS actor_human,
                  a.can_write AS actor_can_write, a.send_mode AS actor_send_mode,
                  coalesce(a.autonomy_mode, 'review') AS actor_autonomy_mode,
                  ct.version AS contact_version, ct.suppressed AS contact_suppressed,
                  am.active AS audience_active,
                  CASE
                      WHEN t.channel='email' THEN ct.email
                      ELSE (
                          SELECT ca.address FROM contact_addresses ca
                          WHERE ca.workspace_id=ct.workspace_id
                            AND ca.contact_id=ct.id
                            AND ca.channel=t.channel
                      )
                  END AS live_recipient,
                  d.approved AS decision_approved,
                  d.plan_version AS decision_plan_version,
                  d.invalidated_at AS decision_invalidated_at,
                  d.grant_id
           FROM plan_touches t
           JOIN outreach_plans p ON p.workspace_id=t.workspace_id AND p.id=t.plan_id
           JOIN campaigns c ON c.workspace_id=p.workspace_id AND c.id=p.campaign_id
           JOIN sender_accounts s ON s.workspace_id=t.workspace_id AND s.id=t.sender_id
           JOIN actors a ON a.workspace_id=p.workspace_id AND a.id=p.actor_id
           JOIN contacts ct ON ct.workspace_id=p.workspace_id AND ct.id=p.contact_id
           JOIN audience_members am
             ON am.workspace_id=p.workspace_id
            AND am.audience_id=p.audience_id
            AND am.contact_id=p.contact_id
           LEFT JOIN LATERAL (
               SELECT approved, plan_version, invalidated_at, grant_id
               FROM plan_decisions x
               WHERE x.workspace_id=p.workspace_id AND x.plan_id=p.id
               ORDER BY x.id DESC LIMIT 1
           ) d ON true
           WHERE t.workspace_id=$1 AND t.id=$2"#,
    )
    .bind(w)
    .bind(touch)
    .fetch_optional(&mut *t)
    .await?
    else {
        return Ok(None);
    };

    // Ordinary owner-approved (or undecided) plans are never blocked by grant rules.
    let Some(grant_id) = ctx.grant_id else {
        return Ok(None);
    };

    // Lock the grant row atomically to serialize all quota checks and reservations.
    let Some(grant): Option<GrantRow> = sqlx::query_as(
        "SELECT id, agent_id, granted_by, campaign_id, scope, audience_id, audience_version,
                sender_id, channel, expires_at, outreach_cutoff_at,
                max_new_contacts_per_day, max_touches, total_budget,
                revoked_at, version, created_at
         FROM campaign_grants
         WHERE workspace_id=$1 AND id=$2
         FOR UPDATE",
    )
    .bind(w)
    .bind(grant_id)
    .fetch_optional(&mut *t)
    .await?
    else {
        return Ok(Some("grant missing".into()));
    };

    // 1. Server-wide autonomous outreach feature flag.
    if !autonomous_outreach_enabled() {
        return Ok(Some("autonomous outreach disabled".into()));
    }

    // 2. Grant revocation, owner approval, decision validity, expiry and outreach cutoffs.
    if grant.revoked_at.is_some() {
        return Ok(Some("grant revoked".into()));
    }
    if !verify_grant_owner(t, w, grant.granted_by).await? {
        return Ok(Some("grant owner approval invalid".into()));
    }
    if ctx.decision_approved != Some(true)
        || ctx.decision_invalidated_at.is_some()
        || ctx.decision_plan_version.unwrap_or(0) < ctx.plan_content_version
    {
        return Ok(Some("approval invalidated".into()));
    }
    if now >= grant.expires_at || ctx.due_at > grant.expires_at {
        return Ok(Some("grant expired".into()));
    }
    if grant
        .outreach_cutoff_at
        .is_some_and(|cutoff| now >= cutoff || ctx.due_at > cutoff)
    {
        return Ok(Some("grant outreach cutoff".into()));
    }
    if ctx
        .plan_stop_at
        .is_some_and(|stop_at| now >= stop_at || ctx.due_at > stop_at)
    {
        return Ok(Some("outreach cutoff".into()));
    }

    // 3. Current agent permissions, autonomy mode, campaign/plan status and scope match.
    if ctx.plan_actor_id != grant.agent_id
        || !ctx.actor_enabled
        || ctx.actor_human
        || !ctx.actor_can_write
        || ctx.actor_send_mode != "allow"
        || !mode_allows_campaign_grants(&ctx.actor_autonomy_mode)
    {
        return Ok(Some("grant permission revoked".into()));
    }
    if grant.scope == "standing" && !mode_allows_standing_grants(&ctx.actor_autonomy_mode) {
        return Ok(Some("standing grant requires autonomous mode".into()));
    }
    if ctx.audience_id != grant.audience_id
        || (grant.scope != "standing" && ctx.campaign_id != grant.campaign_id)
        || ctx.sender_id != grant.sender_id
        || ctx.channel != grant.channel
    {
        return Ok(Some("grant scope mismatch".into()));
    }
    if ctx.campaign_status != "active" {
        return Ok(Some(format!("campaign {}", ctx.campaign_status)));
    }
    if ctx.plan_status != "active" {
        return Ok(Some(format!("plan {}", ctx.plan_status)));
    }
    if !ctx.sender_enabled {
        return Ok(Some("sender disabled".into()));
    }

    // 4. Frozen audience membership, contact version, recipient, suppression & opt-out.
    if ctx.contact_suppressed {
        return Ok(Some("contact suppressed".into()));
    }
    if !ctx.audience_active {
        return Ok(Some("recipient removed from audience".into()));
    }
    let frozen: Option<(i64, String, Option<DateTime<Utc>>)> = sqlx::query_as(
        "SELECT contact_version, recipient, revoked_at
         FROM campaign_grant_recipients
         WHERE workspace_id=$1 AND grant_id=$2 AND grant_version=$3 AND contact_id=$4",
    )
    .bind(w)
    .bind(grant.id)
    .bind(grant.version)
    .bind(ctx.contact_id)
    .fetch_optional(&mut *t)
    .await?;
    let Some((frozen_contact_version, frozen_recipient, frozen_revoked_at)) = frozen else {
        return Ok(Some("recipient outside grant audience".into()));
    };
    if frozen_revoked_at.is_some() {
        return Ok(Some("recipient removed from audience".into()));
    }
    let removed_later: bool = sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT 1 FROM audience_versions av
             WHERE av.workspace_id=$1 AND av.id=$2 AND av.version>$3
               AND NOT coalesce(av.snapshot->'contact_ids' @> to_jsonb($4::text), false)
         )",
    )
    .bind(w)
    .bind(grant.audience_id)
    .bind(grant.audience_version)
    .bind(ctx.contact_id.to_string())
    .fetch_one(&mut *t)
    .await?;
    if removed_later {
        return Ok(Some("recipient removed from audience".into()));
    }
    if ctx.contact_version != frozen_contact_version
        || ctx.plan_contact_version != frozen_contact_version
    {
        return Ok(Some("contact changed".into()));
    }
    if ctx.live_recipient.as_deref() != Some(frozen_recipient.as_str())
        || ctx.touch_recipient != frozen_recipient
    {
        return Ok(Some("recipient changed".into()));
    }
    let opted_out: bool = sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT 1 FROM subscriptions s
             WHERE s.workspace_id=$1 AND s.contact_id=$2 AND NOT s.subscribed
               AND coalesce((
                   SELECT x.detail->'subscribed'='false' FROM events x
                   WHERE x.workspace_id=s.workspace_id
                     AND x.contact_id=s.contact_id
                     AND x.kind='subscription.changed'
                     AND x.detail->>'topic'=s.topic
                   ORDER BY x.id DESC LIMIT 1
               ), true)
         )",
    )
    .bind(w)
    .bind(ctx.contact_id)
    .fetch_one(&mut *t)
    .await?;
    if opted_out {
        return Ok(Some("opted out".into()));
    }

    // 5. Existing LinkedIn and live::allowed gates remain mandatory for live providers.
    if ctx.sender_provider == "unipile" {
        if ctx.channel == "linkedin" {
            return Ok(Some("linkedin delivery requires owner approval".into()));
        }
        if !crate::live::enabled() {
            return Ok(Some("live delivery disabled".into()));
        }
        if !crate::live::allowed(w, ctx.sender_id, &ctx.channel, &frozen_recipient) {
            return Ok(Some("live route not authorized".into()));
        }
    }

    // 6. Enforce per-plan touch ceiling and atomic quotas.
    let plan_touches: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM plan_touches WHERE workspace_id=$1 AND plan_id=$2",
    )
    .bind(w)
    .bind(ctx.plan_id)
    .fetch_one(&mut *t)
    .await?;
    if plan_touches > i64::from(grant.max_touches) {
        return Ok(Some("grant max touches reached".into()));
    }

    let already_reserved: bool = sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT 1 FROM campaign_grant_usage
             WHERE workspace_id=$1 AND grant_id=$2 AND touch_id=$3
         )",
    )
    .bind(w)
    .bind(grant.id)
    .bind(touch)
    .fetch_one(&mut *t)
    .await?;

    let (used_total, used_for_contact): (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER(WHERE contact_id=$3)
         FROM campaign_grant_usage
         WHERE workspace_id=$1 AND grant_id=$2",
    )
    .bind(w)
    .bind(grant.id)
    .bind(ctx.contact_id)
    .fetch_one(&mut *t)
    .await?;

    if already_reserved {
        // Retry of an already-reserved touch: do not double-count, but still enforce lowered limits.
        if used_total > i64::from(grant.total_budget) {
            return Ok(Some("grant total budget exhausted".into()));
        }
        if used_for_contact > i64::from(grant.max_touches) {
            return Ok(Some("grant max touches reached".into()));
        }
        return Ok(None);
    }

    if used_total >= i64::from(grant.total_budget) {
        return Ok(Some("grant total budget exhausted".into()));
    }
    if used_for_contact >= i64::from(grant.max_touches) {
        return Ok(Some("grant max touches reached".into()));
    }

    let contact_already_counted: bool = sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT 1 FROM campaign_grant_contacts
             WHERE workspace_id=$1 AND grant_id=$2 AND contact_id=$3
         )",
    )
    .bind(w)
    .bind(grant.id)
    .bind(ctx.contact_id)
    .fetch_one(&mut *t)
    .await?;

    if !contact_already_counted {
        let new_contacts_24h: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM campaign_grant_contacts
             WHERE workspace_id=$1 AND grant_id=$2
               AND first_claimed_at > $3 - interval '1 day'",
        )
        .bind(w)
        .bind(grant.id)
        .bind(now)
        .fetch_one(&mut *t)
        .await?;
        if new_contacts_24h >= i64::from(grant.max_new_contacts_per_day) {
            return Ok(Some("grant daily new contacts limit".into()));
        }
        sqlx::query(
            "INSERT INTO campaign_grant_contacts(
                 workspace_id, grant_id, contact_id, first_touch_id, first_claimed_at
             ) VALUES($1, $2, $3, $4, $5)",
        )
        .bind(w)
        .bind(grant.id)
        .bind(ctx.contact_id)
        .bind(touch)
        .bind(now)
        .execute(&mut *t)
        .await?;
    }

    sqlx::query(
        "INSERT INTO campaign_grant_usage(workspace_id, grant_id, touch_id, contact_id, claimed_at)
         VALUES($1, $2, $3, $4, $5)",
    )
    .bind(w)
    .bind(grant.id)
    .bind(touch)
    .bind(ctx.contact_id)
    .bind(now)
    .execute(&mut *t)
    .await?;

    Ok(None)
}

#[cfg(test)]
#[path = "grants_test.rs"]
mod tests;
