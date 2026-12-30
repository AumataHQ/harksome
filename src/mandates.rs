//! Explicit owner-granted, expiring per-operation mandates for MCP agents.
//!
//! Security and isolation invariants:
//! - Only the enabled human current organization owner (`workspace_members.role = 'owner'` and
//!   `organizations.owner_email` matching the member's email) of the selected workspace may list,
//!   grant, or revoke mandates via `POST /api/mandates`.
//! - Granting and authorizing require an active organization subscription (`active` or unexpired
//!   `trialing`); revoking and listing remain available to the enabled owner as safety controls.
//! - Target agents must be non-human, non-system actors in the selected workspace, including
//!   actively linked agency target actors (`agency_agent_links.target_actor_id`), with full live
//!   link re-verification on grant, list, and authorize.
//! - No platform-admin override or cross-tenant impersonation is permitted; client-supplied
//!   tenant/grantor fields are rejected and platform-only operations are never grantable.
//! - Exact permission names are validated against `crate::parity::operations()`.
//! - `authorize` re-verifies every invariant live on every request, writes an append-only audit
//!   record (with grantor and agent IDs and zero secrets) for both allowed and denied attempts,
//!   and returns the original human grantor `crate::Actor`.
//! - Callers cannot edit mandates via MCP (`list_for` is read-only; no write MCP tools exist).

#[cfg(test)]
#[path = "mandates_test.rs"]
mod tests;

use anyhow::{Result, anyhow, bail, ensure};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Extension, State},
    response::Response,
    routing::post,
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use std::collections::{BTreeSet, HashMap};
use uuid::Uuid;

const MAX_REQUEST_BODY_BYTES: usize = 65_536;
const MAX_OPERATIONS_PER_REQUEST: usize = 256;
const MAX_OPERATION_BYTES: usize = 128;
const MAX_TIMESTAMP_BYTES: usize = 64;

const ALLOWED_REQUEST_KEYS: &[&str] = &["action", "agent_id", "operations", "expires_at"];

const OWNER_QUERY_READ: &str = r#"
SELECT o.id AS org_id,
       a.workspace_id,
       a.id AS actor_id,
       lower(btrim(m.email)) AS email,
       (o.status = 'active'
        OR (o.status = 'trialing' AND o.trial_ends_at > now())) IS TRUE AS active
FROM actors a
JOIN workspaces w ON w.id = a.workspace_id
JOIN organizations o ON o.id = w.organization_id
JOIN workspace_members m ON m.workspace_id = a.workspace_id AND m.actor_id = a.id
WHERE a.workspace_id = $1
  AND a.id = $2
  AND a.human
  AND a.enabled
  AND NOT EXISTS (SELECT 1 FROM system_actors sa WHERE sa.actor_id = a.id)
  AND m.role = 'owner'
  AND btrim(m.email) <> ''
  AND o.owner_email IS NOT NULL
  AND btrim(o.owner_email) <> ''
  AND lower(btrim(o.owner_email)) = lower(btrim(m.email))
"#;

const OWNER_QUERY_FOR_UPDATE: &str = r#"
SELECT o.id AS org_id,
       a.workspace_id,
       a.id AS actor_id,
       lower(btrim(m.email)) AS email,
       (o.status = 'active'
        OR (o.status = 'trialing' AND o.trial_ends_at > now())) IS TRUE AS active
FROM actors a
JOIN workspaces w ON w.id = a.workspace_id
JOIN organizations o ON o.id = w.organization_id
JOIN workspace_members m ON m.workspace_id = a.workspace_id AND m.actor_id = a.id
WHERE a.workspace_id = $1
  AND a.id = $2
  AND a.human
  AND a.enabled
  AND NOT EXISTS (SELECT 1 FROM system_actors sa WHERE sa.actor_id = a.id)
  AND m.role = 'owner'
  AND btrim(m.email) <> ''
  AND o.owner_email IS NOT NULL
  AND btrim(o.owner_email) <> ''
  AND lower(btrim(o.owner_email)) = lower(btrim(m.email))
FOR NO KEY UPDATE OF o
"#;

const TARGET_AGENT_QUERY: &str = r#"
SELECT a.id,
       a.name,
       a.enabled,
       a.human,
       EXISTS (SELECT 1 FROM system_actors sa WHERE sa.actor_id = a.id) AS is_system,
       (SELECT l.id FROM agency_agent_links l WHERE l.target_actor_id = a.id) AS link_id
FROM actors a
WHERE a.workspace_id = $1 AND a.id = $2
"#;

const TARGET_AGENT_QUERY_FOR_SHARE: &str = r#"
SELECT a.id,
       a.name,
       a.enabled,
       a.human,
       EXISTS (SELECT 1 FROM system_actors sa WHERE sa.actor_id = a.id) AS is_system,
       (SELECT l.id FROM agency_agent_links l WHERE l.target_actor_id = a.id) AS link_id
FROM actors a
WHERE a.workspace_id = $1 AND a.id = $2
FOR SHARE
"#;

/// Owner-only mandate routes mounted under `main::auth` (`POST /api/mandates`).
#[allow(dead_code)] // Wired by integrator in main.rs.
pub fn routes() -> Router<PgPool> {
    Router::new()
        .route("/api/mandates", post(handler))
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BODY_BYTES))
}

async fn handler(
    State(db): State<PgPool>,
    Extension(actor): Extension<crate::Actor>,
    Json(input): Json<Value>,
) -> Response {
    crate::reply(handle(&db, &actor, &input).await)
}

#[derive(sqlx::FromRow)]
struct VerifiedOwner {
    org_id: Uuid,
    workspace_id: Uuid,
    actor_id: Uuid,
    email: String,
    active: bool,
}

#[derive(sqlx::FromRow)]
struct TargetAgentRow {
    id: Uuid,
    name: String,
    enabled: bool,
    human: bool,
    is_system: bool,
    link_id: Option<Uuid>,
}

#[derive(sqlx::FromRow)]
struct WorkspaceOrgRow {
    organization_id: Option<Uuid>,
    org_active: bool,
}

#[derive(sqlx::FromRow)]
struct MandateCheckRow {
    id: Uuid,
    organization_id: Uuid,
    granted_by: Uuid,
    granted_by_email: String,
    revoked_at: Option<DateTime<Utc>>,
    expired: bool,
}

#[derive(sqlx::FromRow)]
struct InsertedMandateRow {
    id: Uuid,
    operation: String,
    expires_at: DateTime<Utc>,
    created_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct RevokedMandateRow {
    id: Uuid,
    operation: String,
}

#[derive(sqlx::FromRow)]
struct OwnerListAgentRow {
    id: Uuid,
    name: String,
    enabled: bool,
    link_id: Option<Uuid>,
}

#[derive(sqlx::FromRow)]
struct OwnerListMandateRow {
    id: Uuid,
    organization_id: Uuid,
    workspace_id: Uuid,
    agent_id: Uuid,
    agent_name: String,
    agent_enabled: bool,
    agent_link_id: Option<Uuid>,
    operation: String,
    granted_by: Uuid,
    granted_by_name: String,
    granted_by_email: String,
    expires_at: DateTime<Utc>,
    created_at: DateTime<Utc>,
    revoked_at: Option<DateTime<Utc>>,
    revoked_by: Option<Uuid>,
    expired: bool,
    grantor_valid: bool,
}

#[derive(sqlx::FromRow)]
struct AgentListMandateRow {
    id: Uuid,
    operation: String,
    granted_by: Uuid,
    granted_by_name: String,
    expires_at: DateTime<Utc>,
    created_at: DateTime<Utc>,
}

struct AuditEntry<'a> {
    organization_id: Option<Uuid>,
    workspace_id: Uuid,
    mandate_id: Option<Uuid>,
    grantor_id: Option<Uuid>,
    agent_id: Uuid,
    action: &'a str,
    operation: &'a str,
    outcome: &'a str,
    reason: Option<&'a str>,
}

pub(crate) fn parity_operations() -> Vec<&'static str> {
    let mut set = BTreeSet::new();
    for op in crate::parity::operations().into_iter().chain([
        "field_define",
        "field_update",
        "field_archive",
        "reachability_release_hold",
        "reachability_replace_email",
        "reachability_backfill_linkedin",
    ]) {
        if !op.is_empty()
            && op.len() <= MAX_OPERATION_BYTES
            && op.trim() == op
            && !op.chars().any(char::is_control)
            && op != "platform"
        {
            set.insert(op);
        }
    }
    set.into_iter().collect()
}

fn resolve_parity_operation(op: &str) -> Option<&'static str> {
    parity_operations()
        .into_iter()
        .find(|&allowed| allowed == op)
}

fn sanitize_audit_operation(op: &str) -> String {
    let mut out = String::new();
    for ch in op.chars() {
        if ch.is_control() {
            continue;
        }
        if out.len() + ch.len_utf8() > MAX_OPERATION_BYTES {
            break;
        }
        out.push(ch);
    }
    out
}

fn check_allowed_keys(input: &Value, allowed: &[&str]) -> Result<()> {
    let obj = input
        .as_object()
        .ok_or_else(|| anyhow!("Arguments must be an object"))?;
    ensure!(
        obj.keys().all(|k| allowed.contains(&k.as_str())),
        "Unknown argument"
    );
    Ok(())
}

fn parse_uuid_field(input: &Value, key: &str) -> Result<Uuid> {
    let raw = input
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Missing UUID: {key}"))?
        .trim();
    ensure!(
        !raw.is_empty() && raw.len() <= 36 && !raw.chars().any(char::is_control),
        "Invalid {key}"
    );
    let parsed: Uuid = raw.parse().map_err(|_| anyhow!("Invalid UUID: {key}"))?;
    ensure!(!parsed.is_nil(), "Invalid UUID: {key}");
    Ok(parsed)
}

fn parse_optional_uuid_field(input: &Value, key: &str) -> Result<Option<Uuid>> {
    match input.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(_) => Ok(Some(parse_uuid_field(input, key)?)),
    }
}

fn parse_expires_at(input: &Value) -> Result<DateTime<Utc>> {
    let raw = input
        .get("expires_at")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Missing RFC 3339 timestamp: expires_at"))?;
    ensure!(
        !raw.is_empty() && raw.len() <= MAX_TIMESTAMP_BYTES && !raw.chars().any(char::is_control),
        "expires_at must be a valid RFC 3339 timestamp"
    );
    let parsed = DateTime::parse_from_rfc3339(raw)
        .map_err(|_| anyhow!("expires_at must be a valid RFC 3339 timestamp"))?;
    Ok(parsed.with_timezone(&Utc))
}

fn parse_grant_operations(input: &Value) -> Result<Vec<&'static str>> {
    let arr = input
        .get("operations")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("operations must be a non-empty array of operation names"))?;
    ensure!(
        !arr.is_empty() && arr.len() <= MAX_OPERATIONS_PER_REQUEST,
        "operations must contain between 1 and {MAX_OPERATIONS_PER_REQUEST} entries"
    );
    let allowed = parity_operations();
    let mut selected = BTreeSet::new();
    for item in arr {
        let name = item
            .as_str()
            .ok_or_else(|| anyhow!("Each operation must be a string"))?;
        let Some(&exact) = allowed.iter().find(|&&op| op == name) else {
            bail!("Unsupported mandate operation");
        };
        selected.insert(exact);
    }
    Ok(selected.into_iter().collect())
}

fn parse_revoke_operations(input: &Value) -> Result<Option<Vec<String>>> {
    match input.get("operations") {
        None | Some(Value::Null) => Ok(None),
        Some(val) => {
            let arr = val
                .as_array()
                .ok_or_else(|| anyhow!("operations must be an array of operation names"))?;
            ensure!(
                !arr.is_empty() && arr.len() <= MAX_OPERATIONS_PER_REQUEST,
                "operations must contain between 1 and {MAX_OPERATIONS_PER_REQUEST} entries"
            );
            let mut selected = BTreeSet::new();
            for item in arr {
                let name = item
                    .as_str()
                    .ok_or_else(|| anyhow!("Each operation must be a string"))?;
                ensure!(
                    !name.is_empty()
                        && name.len() <= MAX_OPERATION_BYTES
                        && name.trim() == name
                        && !name.chars().any(char::is_control),
                    "Invalid operation name"
                );
                selected.insert(name.to_owned());
            }
            Ok(Some(selected.into_iter().collect()))
        }
    }
}

fn ensure_absent_or_null(input: &Value, key: &str, action: &str) -> Result<()> {
    ensure!(
        matches!(input.get(key), None | Some(Value::Null)),
        "{key} is not used for {action}"
    );
    Ok(())
}

async fn fence_org(t: &mut PgConnection, org_id: Uuid) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::uuid::text, 32))")
        .bind(org_id)
        .execute(&mut *t)
        .await?;
    Ok(())
}

async fn load_workspace_org(
    t: &mut PgConnection,
    workspace_id: Uuid,
) -> Result<Option<WorkspaceOrgRow>> {
    let row: Option<WorkspaceOrgRow> = sqlx::query_as(
        r#"SELECT w.organization_id,
                  (o.id IS NOT NULL
                   AND (o.status = 'active'
                        OR (o.status = 'trialing'
                            AND o.trial_ends_at > now()))) IS TRUE AS org_active
           FROM workspaces w
           LEFT JOIN organizations o ON o.id = w.organization_id
           WHERE w.id = $1"#,
    )
    .bind(workspace_id)
    .fetch_optional(&mut *t)
    .await?;
    Ok(row)
}

async fn fetch_actor_row(
    t: &mut PgConnection,
    workspace_id: Uuid,
    actor_id: Uuid,
    for_share: bool,
) -> Result<Option<TargetAgentRow>> {
    let sql = if for_share {
        TARGET_AGENT_QUERY_FOR_SHARE
    } else {
        TARGET_AGENT_QUERY
    };
    let row: Option<TargetAgentRow> = sqlx::query_as(sql)
        .bind(workspace_id)
        .bind(actor_id)
        .fetch_optional(&mut *t)
        .await?;
    Ok(row)
}

async fn require_org_owner(
    t: &mut PgConnection,
    actor: &crate::Actor,
    for_update: bool,
) -> Result<VerifiedOwner> {
    ensure!(actor.human, "Organization owner access required");
    let sql = if for_update {
        OWNER_QUERY_FOR_UPDATE
    } else {
        OWNER_QUERY_READ
    };
    let owner: Option<VerifiedOwner> = sqlx::query_as(sql)
        .bind(actor.workspace_id)
        .bind(actor.id)
        .fetch_optional(&mut *t)
        .await?;
    owner.ok_or_else(|| anyhow!("Active organization owner access required"))
}

async fn is_active_agent_link(
    t: &mut PgConnection,
    link_id: Uuid,
    target_workspace_id: Uuid,
    target_actor_id: Uuid,
    org_id: Uuid,
) -> Result<bool> {
    let valid: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (
               SELECT 1
               FROM agency_agent_links l
               JOIN actors sa
                 ON sa.workspace_id = l.source_workspace_id AND sa.id = l.source_actor_id
               JOIN workspaces sw ON sw.id = l.source_workspace_id
               JOIN workspaces tw ON tw.id = l.target_workspace_id
               WHERE l.id = $1
                 AND l.target_workspace_id = $2
                 AND l.target_actor_id = $3
                 AND l.organization_id = $4
                 AND l.revoked_at IS NULL
                 AND sa.enabled
                 AND NOT sa.human
                 AND NOT EXISTS (SELECT 1 FROM system_actors ssa WHERE ssa.actor_id = sa.id)
                 AND NOT EXISTS (
                     SELECT 1 FROM agency_agent_links prev WHERE prev.target_actor_id = sa.id
                 )
                 AND sw.organization_id = $4
                 AND tw.organization_id = $4
                 AND EXISTS (
                     SELECT 1
                     FROM workspace_members sm
                     JOIN actors so
                       ON so.workspace_id = sm.workspace_id AND so.id = sm.actor_id
                     WHERE sm.workspace_id = l.source_workspace_id
                       AND lower(sm.email) = lower(l.owner_email)
                       AND sm.role = 'owner'
                       AND so.human
                       AND so.enabled
                       AND NOT EXISTS (
                           SELECT 1 FROM system_actors sso WHERE sso.actor_id = so.id
                       )
                 )
                 AND EXISTS (
                     SELECT 1
                     FROM workspace_members tm
                     JOIN actors to_actor
                       ON to_actor.workspace_id = tm.workspace_id AND to_actor.id = tm.actor_id
                     WHERE tm.workspace_id = l.target_workspace_id
                       AND lower(tm.email) = lower(l.owner_email)
                       AND tm.role = 'owner'
                       AND to_actor.human
                       AND to_actor.enabled
                       AND NOT EXISTS (
                           SELECT 1 FROM system_actors sto WHERE sto.actor_id = to_actor.id
                       )
                 )
           )"#,
    )
    .bind(link_id)
    .bind(target_workspace_id)
    .bind(target_actor_id)
    .bind(org_id)
    .fetch_one(&mut *t)
    .await?;
    Ok(valid)
}

async fn load_target_agent(
    t: &mut PgConnection,
    workspace_id: Uuid,
    org_id: Uuid,
    agent_id: Uuid,
    require_active: bool,
    for_share: bool,
) -> Result<TargetAgentRow> {
    let Some(target) = fetch_actor_row(t, workspace_id, agent_id, for_share).await? else {
        bail!("Target agent not found in selected workspace");
    };
    ensure!(
        !target.human && !target.is_system,
        "Target must be a non-human agent in the selected workspace"
    );
    if require_active {
        ensure!(target.enabled, "Target agent must be enabled");
        if let Some(link_id) = target.link_id {
            ensure!(
                is_active_agent_link(t, link_id, workspace_id, target.id, org_id).await?,
                "Linked agent is no longer active in this workspace"
            );
        }
    }
    Ok(target)
}

async fn record_audit(t: &mut PgConnection, entry: AuditEntry<'_>) -> Result<()> {
    sqlx::query(
        r#"INSERT INTO agent_mandate_audit(
               organization_id, workspace_id, mandate_id, grantor_id,
               agent_id, action, operation, outcome, reason
           )
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)"#,
    )
    .bind(entry.organization_id)
    .bind(entry.workspace_id)
    .bind(entry.mandate_id)
    .bind(entry.grantor_id)
    .bind(entry.agent_id)
    .bind(entry.action)
    .bind(entry.operation)
    .bind(entry.outcome)
    .bind(entry.reason)
    .execute(&mut *t)
    .await?;

    if let Some(org_id) = entry.organization_id {
        let tenant_action = match (entry.action, entry.outcome) {
            ("grant", _) => "mandate.grant",
            ("revoke", _) => "mandate.revoke",
            ("authorize", "allowed") => "mandate.authorized",
            _ => "mandate.denied",
        };
        let actor_id = if entry.action == "authorize" {
            entry.agent_id
        } else {
            entry.grantor_id.unwrap_or(entry.agent_id)
        };
        sqlx::query(
            r#"INSERT INTO tenant_audit(organization_id, workspace_id, actor_id, action, detail)
               VALUES ($1, $2, $3, $4, $5)"#,
        )
        .bind(org_id)
        .bind(entry.workspace_id)
        .bind(actor_id)
        .bind(tenant_action)
        .bind(json!({
            "mandate_id": entry.mandate_id,
            "grantor_id": entry.grantor_id,
            "agent_id": entry.agent_id,
            "operation": entry.operation,
            "outcome": entry.outcome,
            "reason": entry.reason,
        }))
        .execute(&mut *t)
        .await?;
    }

    Ok(())
}

async fn handle(db: &PgPool, actor: &crate::Actor, input: &Value) -> Result<Value> {
    check_allowed_keys(input, ALLOWED_REQUEST_KEYS)?;
    let action = input
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Missing mandate action"))?;
    match action {
        "list" => list_owner(db, actor, input).await,
        "grant" | "replace" => grant(db, actor, input).await,
        "revoke" => revoke(db, actor, input).await,
        _ => bail!("Unsupported mandate action"),
    }
}

async fn grant(db: &PgPool, actor: &crate::Actor, input: &Value) -> Result<Value> {
    let agent_id = parse_uuid_field(input, "agent_id")?;
    let operations = parse_grant_operations(input)?;
    let expires_at = parse_expires_at(input)?;

    let mut tx = db.begin().await?;
    let initial = require_org_owner(&mut tx, actor, false).await?;
    fence_org(&mut tx, initial.org_id).await?;
    let owner = require_org_owner(&mut tx, actor, true).await?;
    ensure!(
        owner.org_id == initial.org_id,
        "Organization changed; retry request"
    );
    ensure!(
        owner.active,
        "Subscription inactive. Ask the organization owner to review billing."
    );

    let db_now: DateTime<Utc> = sqlx::query_scalar("SELECT now()")
        .fetch_one(&mut *tx)
        .await?;
    ensure!(expires_at > db_now, "expires_at must be in the future");

    let target = load_target_agent(
        &mut tx,
        owner.workspace_id,
        owner.org_id,
        agent_id,
        true,
        true,
    )
    .await?;
    ensure!(
        target.id != owner.actor_id,
        "Cannot grant a mandate to yourself"
    );

    let op_strings: Vec<String> = operations.iter().map(|&op| op.to_owned()).collect();
    let mut superseded: Vec<RevokedMandateRow> = sqlx::query_as(
        r#"UPDATE agent_mandates
           SET revoked_at = now(), revoked_by = $3, updated_at = now()
           WHERE workspace_id = $1
             AND agent_id = $2
             AND ($5 OR operation = ANY($4))
             AND revoked_at IS NULL
           RETURNING id, operation"#,
    )
    .bind(owner.workspace_id)
    .bind(target.id)
    .bind(owner.actor_id)
    .bind(&op_strings)
    .bind(input["action"] == "replace")
    .fetch_all(&mut *tx)
    .await?;

    superseded.sort_by(|a, b| a.operation.cmp(&b.operation).then_with(|| a.id.cmp(&b.id)));
    for old in &superseded {
        record_audit(
            &mut tx,
            AuditEntry {
                organization_id: Some(owner.org_id),
                workspace_id: owner.workspace_id,
                mandate_id: Some(old.id),
                grantor_id: Some(owner.actor_id),
                agent_id: target.id,
                action: "revoke",
                operation: &old.operation,
                outcome: "allowed",
                reason: None,
            },
        )
        .await?;
    }

    let mut items = Vec::with_capacity(operations.len());
    for op in &operations {
        let row: InsertedMandateRow = sqlx::query_as(
            r#"INSERT INTO agent_mandates(
                   organization_id, workspace_id, agent_id, operation,
                   granted_by, granted_by_email, expires_at
               )
               VALUES ($1, $2, $3, $4, $5, $6, $7)
               RETURNING id, operation, expires_at, created_at"#,
        )
        .bind(owner.org_id)
        .bind(owner.workspace_id)
        .bind(target.id)
        .bind(*op)
        .bind(owner.actor_id)
        .bind(&owner.email)
        .bind(expires_at)
        .fetch_one(&mut *tx)
        .await?;

        record_audit(
            &mut tx,
            AuditEntry {
                organization_id: Some(owner.org_id),
                workspace_id: owner.workspace_id,
                mandate_id: Some(row.id),
                grantor_id: Some(owner.actor_id),
                agent_id: target.id,
                action: "grant",
                operation: &row.operation,
                outcome: "allowed",
                reason: None,
            },
        )
        .await?;

        items.push(json!({
            "id": row.id,
            "agent_id": target.id,
            "operation": row.operation,
            "granted_by": owner.actor_id,
            "expires_at": row.expires_at,
            "created_at": row.created_at,
            "status": "active",
            "active": true,
        }));
    }

    tx.commit().await?;
    Ok(json!({
        "workspace_id": owner.workspace_id,
        "organization_id": owner.org_id,
        "agent_id": target.id,
        "agent_name": target.name,
        "agent_linked": target.link_id.is_some(),
        "granted_by": owner.actor_id,
        "expires_at": expires_at,
        "operations": operations,
        "superseded": superseded.len(),
        "items": items,
    }))
}

async fn revoke(db: &PgPool, actor: &crate::Actor, input: &Value) -> Result<Value> {
    let agent_id = parse_uuid_field(input, "agent_id")?;
    let operations = parse_revoke_operations(input)?;
    ensure_absent_or_null(input, "expires_at", "revoke")?;

    let mut tx = db.begin().await?;
    let initial = require_org_owner(&mut tx, actor, false).await?;
    fence_org(&mut tx, initial.org_id).await?;
    let owner = require_org_owner(&mut tx, actor, true).await?;
    ensure!(
        owner.org_id == initial.org_id,
        "Organization changed; retry request"
    );

    let target = load_target_agent(
        &mut tx,
        owner.workspace_id,
        owner.org_id,
        agent_id,
        false,
        true,
    )
    .await?;

    let mut revoked_rows: Vec<RevokedMandateRow> = if let Some(ref ops) = operations {
        sqlx::query_as(
            r#"UPDATE agent_mandates
               SET revoked_at = now(), revoked_by = $4, updated_at = now()
               WHERE organization_id = $1
                 AND workspace_id = $2
                 AND agent_id = $3
                 AND operation = ANY($5)
                 AND revoked_at IS NULL
               RETURNING id, operation"#,
        )
        .bind(owner.org_id)
        .bind(owner.workspace_id)
        .bind(target.id)
        .bind(owner.actor_id)
        .bind(ops)
        .fetch_all(&mut *tx)
        .await?
    } else {
        sqlx::query_as(
            r#"UPDATE agent_mandates
               SET revoked_at = now(), revoked_by = $4, updated_at = now()
               WHERE organization_id = $1
                 AND workspace_id = $2
                 AND agent_id = $3
                 AND revoked_at IS NULL
               RETURNING id, operation"#,
        )
        .bind(owner.org_id)
        .bind(owner.workspace_id)
        .bind(target.id)
        .bind(owner.actor_id)
        .fetch_all(&mut *tx)
        .await?
    };

    revoked_rows.sort_by(|a, b| a.operation.cmp(&b.operation).then_with(|| a.id.cmp(&b.id)));
    for row in &revoked_rows {
        record_audit(
            &mut tx,
            AuditEntry {
                organization_id: Some(owner.org_id),
                workspace_id: owner.workspace_id,
                mandate_id: Some(row.id),
                grantor_id: Some(owner.actor_id),
                agent_id: target.id,
                action: "revoke",
                operation: &row.operation,
                outcome: "allowed",
                reason: None,
            },
        )
        .await?;
    }

    tx.commit().await?;
    let revoked_ops: Vec<&str> = revoked_rows.iter().map(|r| r.operation.as_str()).collect();
    let mandate_ids: Vec<Uuid> = revoked_rows.iter().map(|r| r.id).collect();
    Ok(json!({
        "workspace_id": owner.workspace_id,
        "organization_id": owner.org_id,
        "agent_id": target.id,
        "revoked_by": owner.actor_id,
        "revoked": revoked_rows.len(),
        "operations": revoked_ops,
        "mandate_ids": mandate_ids,
    }))
}

async fn list_owner(db: &PgPool, actor: &crate::Actor, input: &Value) -> Result<Value> {
    let agent_filter = parse_optional_uuid_field(input, "agent_id")?;
    ensure_absent_or_null(input, "operations", "list")?;
    ensure_absent_or_null(input, "expires_at", "list")?;

    let mut tx = db.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    let owner = require_org_owner(&mut tx, actor, false).await?;

    if let Some(agent_id) = agent_filter {
        load_target_agent(
            &mut tx,
            owner.workspace_id,
            owner.org_id,
            agent_id,
            false,
            false,
        )
        .await?;
    }

    let agent_rows: Vec<OwnerListAgentRow> = sqlx::query_as(
        r#"SELECT a.id,
                  a.name,
                  a.enabled,
                  (SELECT l.id FROM agency_agent_links l WHERE l.target_actor_id = a.id) AS link_id
           FROM actors a
           WHERE a.workspace_id = $1
             AND NOT a.human
             AND NOT EXISTS (SELECT 1 FROM system_actors sa WHERE sa.actor_id = a.id)
             AND ($2::uuid IS NULL OR a.id = $2)
           ORDER BY a.name, a.id"#,
    )
    .bind(owner.workspace_id)
    .bind(agent_filter)
    .fetch_all(&mut *tx)
    .await?;

    let mut agents = Vec::with_capacity(agent_rows.len());
    let mut link_active_map = HashMap::new();
    for a in agent_rows {
        let link_active = match a.link_id {
            Some(link_id) => {
                let valid =
                    is_active_agent_link(&mut tx, link_id, owner.workspace_id, a.id, owner.org_id)
                        .await?;
                link_active_map.insert(a.id, valid);
                Some(valid)
            }
            None => None,
        };
        agents.push(json!({
            "id": a.id,
            "name": a.name,
            "enabled": a.enabled,
            "linked": a.link_id.is_some(),
            "link_active": link_active,
        }));
    }

    let rows: Vec<OwnerListMandateRow> = sqlx::query_as(
        r#"SELECT m.id,
                  m.organization_id,
                  m.workspace_id,
                  m.agent_id,
                  a.name AS agent_name,
                  a.enabled AS agent_enabled,
                  (SELECT l.id FROM agency_agent_links l WHERE l.target_actor_id = a.id)
                      AS agent_link_id,
                  m.operation,
                  m.granted_by,
                  g.name AS granted_by_name,
                  m.granted_by_email,
                  m.expires_at,
                  m.created_at,
                  m.revoked_at,
                  m.revoked_by,
                  (m.expires_at <= now()) IS TRUE AS expired,
                  (
                      g.human
                      AND g.enabled
                      AND g.id <> m.agent_id
                      AND NOT EXISTS (SELECT 1 FROM system_actors sg WHERE sg.actor_id = g.id)
                      AND gm.role = 'owner'
                      AND lower(btrim(gm.email)) = lower(btrim(m.granted_by_email))
                      AND o.owner_email IS NOT NULL
                      AND btrim(o.owner_email) <> ''
                      AND lower(btrim(o.owner_email)) = lower(btrim(gm.email))
                  ) IS TRUE AS grantor_valid
           FROM agent_mandates m
           JOIN actors a ON a.workspace_id = m.workspace_id AND a.id = m.agent_id
           JOIN actors g ON g.workspace_id = m.workspace_id AND g.id = m.granted_by
           JOIN organizations o ON o.id = m.organization_id
           LEFT JOIN workspace_members gm
             ON gm.workspace_id = g.workspace_id AND gm.actor_id = g.id
           WHERE m.organization_id = $1
             AND m.workspace_id = $2
             AND ($3::uuid IS NULL OR m.agent_id = $3)
           ORDER BY (m.revoked_at IS NULL AND m.expires_at > now()) DESC,
                    a.name ASC,
                    m.operation ASC,
                    m.created_at DESC,
                    m.id DESC"#,
    )
    .bind(owner.org_id)
    .bind(owner.workspace_id)
    .bind(agent_filter)
    .fetch_all(&mut *tx)
    .await?;

    tx.commit().await?;

    let available_operations = parity_operations();
    let metadata: serde_json::Map<String, Value> = crate::parity::tools()
        .into_iter()
        .chain(crate::fields::tools())
        .chain(crate::reachability::tools())
        .filter(|t| available_operations.contains(&t.name.as_ref()))
        .map(|t| {
            (
                t.name.to_string(),
                json!({"description":t.description,"read_only":crate::parity::readable(&t.name)}),
            )
        })
        .collect();
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let agent_valid = row.agent_enabled
            && match row.agent_link_id {
                Some(_) => link_active_map.get(&row.agent_id).copied().unwrap_or(false),
                None => true,
            };
        let op_supported = available_operations.iter().any(|&op| op == row.operation);
        let status = if row.revoked_at.is_some() {
            "revoked"
        } else if row.expired {
            "expired"
        } else if !owner.active {
            "inactive_org"
        } else if !agent_valid {
            "inactive_agent"
        } else if !row.grantor_valid {
            "grantor_invalid"
        } else if !op_supported {
            "unsupported_operation"
        } else {
            "active"
        };
        items.push(json!({
            "id": row.id,
            "workspace_id": row.workspace_id,
            "organization_id": row.organization_id,
            "agent_id": row.agent_id,
            "agent_name": row.agent_name,
            "agent_enabled": row.agent_enabled,
            "agent_linked": row.agent_link_id.is_some(),
            "operation": row.operation,
            "granted_by": row.granted_by,
            "granted_by_name": row.granted_by_name,
            "granted_by_email": row.granted_by_email,
            "expires_at": row.expires_at,
            "created_at": row.created_at,
            "revoked_at": row.revoked_at,
            "revoked_by": row.revoked_by,
            "status": status,
            "active": status == "active",
        }));
    }

    Ok(json!({
        "workspace_id": owner.workspace_id,
        "organization_id": owner.org_id,
        "organization_active": owner.active,
        "available_operations": available_operations,"metadata":metadata,
        "agents": agents,
        "items": items,
    }))
}

async fn deny_authorize(
    mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
    org_id: Option<Uuid>,
    agent: &crate::Actor,
    mandate: Option<(Uuid, Uuid)>,
    operation: &str,
    reason: &str,
    message: &str,
) -> Result<crate::Actor> {
    record_audit(
        &mut tx,
        AuditEntry {
            organization_id: org_id,
            workspace_id: agent.workspace_id,
            mandate_id: mandate.map(|(id, _)| id),
            grantor_id: mandate.map(|(_, grantor)| grantor),
            agent_id: agent.id,
            action: "authorize",
            operation,
            outcome: "denied",
            reason: Some(reason),
        },
    )
    .await?;
    tx.commit().await?;
    bail!("{message}");
}

async fn latest_mandate_for_audit(
    t: &mut PgConnection,
    workspace_id: Uuid,
    agent_id: Uuid,
    op: &str,
) -> Result<Option<MandateCheckRow>> {
    let row: Option<MandateCheckRow> = sqlx::query_as(
        r#"SELECT m.id,
                  m.organization_id,
                  m.granted_by,
                  m.granted_by_email,
                  m.revoked_at,
                  (m.expires_at <= now()) IS TRUE AS expired
           FROM agent_mandates m
           WHERE m.workspace_id = $1 AND m.agent_id = $2 AND m.operation = $3
           ORDER BY (m.revoked_at IS NULL) DESC, m.created_at DESC, m.id DESC
           LIMIT 1
           FOR SHARE OF m"#,
    )
    .bind(workspace_id)
    .bind(agent_id)
    .bind(op)
    .fetch_optional(&mut *t)
    .await?;
    Ok(row)
}

/// Authorize one MCP agent request for exact parity operation `op`, re-verifying tenant,
/// subscription, agent/link, mandate revocation/expiry, and original human owner status live.
/// Records an append-only audit entry for every request (allowed or denied) and returns the
/// original human grantor `crate::Actor`.
#[allow(dead_code)] // Wired by integrator in parity / mcp layer.
pub async fn authorize(db: &PgPool, agent: &crate::Actor, op: &str) -> Result<crate::Actor> {
    let audit_op = sanitize_audit_operation(op);
    let mut tx = db.begin().await?;

    let ws_org = load_workspace_org(&mut tx, agent.workspace_id).await?;
    let org_id = ws_org.as_ref().and_then(|row| row.organization_id);
    let org_active = ws_org.as_ref().is_some_and(|row| row.org_active);

    let Some(exact_op) = resolve_parity_operation(op) else {
        return deny_authorize(
            tx,
            org_id,
            agent,
            None,
            &audit_op,
            "invalid_operation",
            "Operation is not permitted for mandates",
        )
        .await;
    };

    if agent.human {
        return deny_authorize(
            tx,
            org_id,
            agent,
            None,
            exact_op,
            "human_caller",
            "Mandate authorization requires a non-human agent",
        )
        .await;
    }

    let target = fetch_actor_row(&mut tx, agent.workspace_id, agent.id, true).await?;
    let mandate = latest_mandate_for_audit(&mut tx, agent.workspace_id, agent.id, exact_op).await?;
    let mandate_ref = mandate.as_ref().map(|m| (m.id, m.granted_by));

    let Some(target) = target else {
        return deny_authorize(
            tx,
            org_id,
            agent,
            mandate_ref,
            exact_op,
            "agent_invalid",
            "Enabled non-human agent required",
        )
        .await;
    };

    if target.human || target.is_system || !target.enabled {
        return deny_authorize(
            tx,
            org_id,
            agent,
            mandate_ref,
            exact_op,
            "agent_invalid",
            "Enabled non-human agent required",
        )
        .await;
    }

    let Some(mandate) = mandate else {
        return deny_authorize(
            tx,
            org_id,
            agent,
            None,
            exact_op,
            "missing_mandate",
            "No active mandate for this operation",
        )
        .await;
    };
    let mandate_pair = Some((mandate.id, mandate.granted_by));

    let Some(current_org_id) = org_id.filter(|&id| id == mandate.organization_id) else {
        return deny_authorize(
            tx,
            org_id,
            agent,
            mandate_pair,
            exact_op,
            "tenant_mismatch",
            "Mandate does not match current organization",
        )
        .await;
    };

    if !org_active {
        return deny_authorize(
            tx,
            Some(current_org_id),
            agent,
            mandate_pair,
            exact_op,
            "inactive_organization",
            "Subscription inactive. Ask the organization owner to review billing.",
        )
        .await;
    }

    if let Some(link_id) = target.link_id
        && !is_active_agent_link(
            &mut tx,
            link_id,
            agent.workspace_id,
            agent.id,
            current_org_id,
        )
        .await?
    {
        return deny_authorize(
            tx,
            Some(current_org_id),
            agent,
            mandate_pair,
            exact_op,
            "link_invalid",
            "Linked agent is no longer active in this workspace",
        )
        .await;
    }

    if mandate.revoked_at.is_some() {
        return deny_authorize(
            tx,
            Some(current_org_id),
            agent,
            mandate_pair,
            exact_op,
            "revoked",
            "Mandate has been revoked",
        )
        .await;
    }

    if mandate.expired {
        return deny_authorize(
            tx,
            Some(current_org_id),
            agent,
            mandate_pair,
            exact_op,
            "expired",
            "Mandate has expired",
        )
        .await;
    }

    let grantor: Option<crate::Actor> = sqlx::query_as(
        r#"SELECT g.id,
                  g.workspace_id,
                  g.name,
                  g.human,
                  g.can_write,
                  g.can_publish,
                  g.send_mode,
                  g.autonomy_mode
           FROM actors g
           JOIN workspace_members gm
             ON gm.workspace_id = g.workspace_id AND gm.actor_id = g.id
           JOIN workspaces w ON w.id = g.workspace_id
           JOIN organizations o ON o.id = w.organization_id
           WHERE g.workspace_id = $1
             AND g.id = $2
             AND g.id <> $3
             AND g.human
             AND g.enabled
             AND NOT EXISTS (SELECT 1 FROM system_actors sg WHERE sg.actor_id = g.id)
             AND w.organization_id = $4
             AND gm.role = 'owner'
             AND lower(btrim(gm.email)) = lower(btrim($5))
             AND o.owner_email IS NOT NULL
             AND btrim(o.owner_email) <> ''
             AND lower(btrim(o.owner_email)) = lower(btrim(gm.email))
             AND (o.status = 'active'
                  OR (o.status = 'trialing' AND o.trial_ends_at > now())) IS TRUE
           FOR SHARE OF g"#,
    )
    .bind(agent.workspace_id)
    .bind(mandate.granted_by)
    .bind(agent.id)
    .bind(current_org_id)
    .bind(&mandate.granted_by_email)
    .fetch_optional(&mut *tx)
    .await?;

    let Some(grantor) = grantor else {
        return deny_authorize(
            tx,
            Some(current_org_id),
            agent,
            mandate_pair,
            exact_op,
            "grantor_invalid",
            "Original grantor is no longer an active organization owner",
        )
        .await;
    };

    record_audit(
        &mut tx,
        AuditEntry {
            organization_id: Some(current_org_id),
            workspace_id: agent.workspace_id,
            mandate_id: Some(mandate.id),
            grantor_id: Some(grantor.id),
            agent_id: agent.id,
            action: "authorize",
            operation: exact_op,
            outcome: "allowed",
            reason: None,
        },
    )
    .await?;

    tx.commit().await?;
    Ok(grantor)
}

/// Read-only list of currently active, usable mandates granted to `agent` in its workspace.
#[allow(dead_code)] // Wired by integrator in parity / mcp layer.
pub async fn list_for(db: &PgPool, agent: &crate::Actor) -> Result<Value> {
    ensure!(!agent.human, "Agent access required");

    let mut tx = db.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;

    let ws_org = load_workspace_org(&mut tx, agent.workspace_id).await?;
    let Some(target) = fetch_actor_row(&mut tx, agent.workspace_id, agent.id, false).await? else {
        bail!("Enabled non-human agent required");
    };
    ensure!(
        !target.human && !target.is_system && target.enabled,
        "Enabled non-human agent required"
    );

    let Some(ws_org) = ws_org else {
        bail!("Enabled non-human agent required");
    };
    let Some(org_id) = ws_org.organization_id else {
        if target.link_id.is_some() {
            bail!("Linked agent is no longer active in this workspace");
        }
        tx.commit().await?;
        return Ok(json!({
            "workspace_id": agent.workspace_id,
            "agent_id": agent.id,
            "operations": [],
            "items": [],
        }));
    };

    if let Some(link_id) = target.link_id {
        ensure!(
            is_active_agent_link(&mut tx, link_id, agent.workspace_id, agent.id, org_id).await?,
            "Linked agent is no longer active in this workspace"
        );
    }

    if !ws_org.org_active {
        tx.commit().await?;
        return Ok(json!({
            "workspace_id": agent.workspace_id,
            "agent_id": agent.id,
            "operations": [],
            "items": [],
        }));
    }

    let rows: Vec<AgentListMandateRow> = sqlx::query_as(
        r#"SELECT m.id,
                  m.operation,
                  m.granted_by,
                  g.name AS granted_by_name,
                  m.expires_at,
                  m.created_at
           FROM agent_mandates m
           JOIN actors g ON g.workspace_id = m.workspace_id AND g.id = m.granted_by
           JOIN workspace_members gm
             ON gm.workspace_id = g.workspace_id AND gm.actor_id = g.id
           JOIN organizations o ON o.id = m.organization_id
           WHERE m.organization_id = $1
             AND m.workspace_id = $2
             AND m.agent_id = $3
             AND m.revoked_at IS NULL
             AND m.expires_at > now()
             AND g.id <> m.agent_id
             AND g.human
             AND g.enabled
             AND NOT EXISTS (SELECT 1 FROM system_actors sg WHERE sg.actor_id = g.id)
             AND gm.role = 'owner'
             AND lower(btrim(gm.email)) = lower(btrim(m.granted_by_email))
             AND o.owner_email IS NOT NULL
             AND btrim(o.owner_email) <> ''
             AND lower(btrim(o.owner_email)) = lower(btrim(gm.email))
             AND (o.status = 'active'
                  OR (o.status = 'trialing' AND o.trial_ends_at > now())) IS TRUE
           ORDER BY m.operation ASC, m.created_at DESC, m.id DESC"#,
    )
    .bind(org_id)
    .bind(agent.workspace_id)
    .bind(agent.id)
    .fetch_all(&mut *tx)
    .await?;

    tx.commit().await?;

    let allowed_ops = parity_operations();
    let mut operations = Vec::new();
    let mut items = Vec::new();
    for row in rows {
        if !allowed_ops.iter().any(|&op| op == row.operation) {
            continue;
        }
        operations.push(row.operation.clone());
        items.push(json!({
            "id": row.id,
            "operation": row.operation,
            "granted_by": row.granted_by,
            "granted_by_name": row.granted_by_name,
            "expires_at": row.expires_at,
            "created_at": row.created_at,
        }));
    }

    Ok(json!({
        "workspace_id": agent.workspace_id,
        "agent_id": agent.id,
        "operations": operations,
        "items": items,
    }))
}
