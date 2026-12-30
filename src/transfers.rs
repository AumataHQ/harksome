//! Two-party, locked, single-use expiring workspace transfers from an agency organization
//! to an enabled admin of a managed workspace, spinning the workspace out into a new
//! direct trial organization while preserving all CRM history and cutting off prior access,
//! sessions, grants, active dispatch, and live sender connections.

use anyhow::{Result, anyhow, bail, ensure};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

const TRANSFER_TTL_DAYS: i32 = 7;
const TRIAL_DAYS: i32 = 14;
const TRANSFER_REASON: &str = "workspace transferred";

/// Entry point for workspace transfer actions:
/// - `"transfer"` `{email}`: agency org owner offers the current managed workspace to an enabled
///   workspace admin whose email is distinct from the owner.
/// - `"transfers"` `{}`: lists pending non-expired transfer offers addressed to the active member
///   in the current workspace (`{items:[{id,workspace,email}]}`).
/// - `"accept_transfer"` `{id}`: recipient accepts a pending offer, spinning the current workspace
///   out into a new direct trial organization while preserving all CRM data and non-destructively
///   revoking prior org access, actors, keys, sessions, grants, active dispatch, and live senders.
#[allow(dead_code)] // Wired by orchestrator in main.rs / crm.rs.
pub(crate) async fn manage(
    db: &PgPool,
    a: &crate::Actor,
    action: &str,
    input: &Value,
) -> Result<Value> {
    match action {
        "transfer" => offer_transfer(db, a, input).await,
        "transfers" => list_transfers(db, a, input).await,
        "accept_transfer" => accept_transfer(db, a, input).await,
        _ => bail!("Unsupported transfer action"),
    }
}

#[derive(sqlx::FromRow)]
struct OrgRow {
    id: Uuid,
    kind: String,
    owner_email: Option<String>,
}

#[derive(sqlx::FromRow)]
struct NewOrgRow {
    id: Uuid,
    name: String,
    kind: String,
    owner_email: Option<String>,
    plan: String,
    status: String,
    trial_ends_at: Option<DateTime<Utc>>,
}

#[derive(sqlx::FromRow)]
struct WorkspaceRow {
    id: Uuid,
    name: String,
    organization_id: Option<Uuid>,
}

#[derive(sqlx::FromRow)]
struct MemberRow {
    actor_id: Uuid,
    email: String,
    role: String,
    human: bool,
    enabled: bool,
}

#[derive(sqlx::FromRow)]
struct CreatedTransferRow {
    id: Uuid,
    created_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct TransferOfferRow {
    id: Uuid,
    from_organization_id: Uuid,
    initiated_by_actor_id: Uuid,
    initiated_by_email: String,
    recipient_actor_id: Uuid,
    recipient_email: String,
    status: String,
    expires_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct PendingTransferItem {
    id: Uuid,
    workspace: String,
    email: String,
}

#[derive(sqlx::FromRow)]
struct GrantRevokeRow {
    id: Uuid,
    version: i64,
    agent_id: Uuid,
    campaign_id: Uuid,
    scope: String,
    sender_id: Uuid,
    channel: String,
}

#[derive(sqlx::FromRow)]
struct CancelledBroadcastRow {
    id: Uuid,
    topic: String,
}

#[derive(sqlx::FromRow)]
struct SuspendedAccountRow {
    id: Uuid,
    sender_id: Uuid,
    provider_account_id: String,
}

fn required_string<'a>(input: &'a Value, key: &str, max: usize) -> Result<&'a str> {
    ensure!(input.is_object(), "Arguments must be an object");
    let raw = input
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Missing string: {key}"))?
        .trim();
    ensure!(
        !raw.is_empty() && raw.len() <= max && !raw.contains('\0'),
        "Invalid {key} (1–{max} bytes)"
    );
    Ok(raw)
}

fn required_uuid(input: &Value, key: &str) -> Result<Uuid> {
    let raw = required_string(input, key, 36)?;
    let parsed: Uuid = raw.parse().map_err(|_| anyhow!("Invalid UUID for {key}"))?;
    ensure!(!parsed.is_nil(), "Invalid UUID for {key}");
    Ok(parsed)
}

fn normalize_email(raw: &str) -> Result<String> {
    ensure!(!raw.chars().any(char::is_control), "Invalid email");
    let trimmed = raw.trim();
    ensure!(
        trimmed.len() >= 3
            && trimmed.len() <= 320
            && !trimmed.chars().any(char::is_whitespace)
            && !trimmed.bytes().any(|b| b < 0x20 || b == 0x7f),
        "Enter one valid email address"
    );
    let mut parts = trimmed.split('@');
    let (Some(local), Some(domain), None) = (parts.next(), parts.next(), parts.next()) else {
        bail!("Enter one valid email address");
    };
    ensure!(
        !local.is_empty()
            && local.len() <= 64
            && !local.starts_with('.')
            && !local.ends_with('.')
            && !local.contains(".."),
        "Enter one valid email address"
    );
    ensure!(
        domain.len() <= 253
            && domain.contains('.')
            && !domain.starts_with('.')
            && !domain.ends_with('.')
            && !domain.contains("..")
            && domain.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    && !label.starts_with('-')
                    && !label.ends_with('-')
            }),
        "Enter one valid email address"
    );
    Ok(trimmed.to_ascii_lowercase())
}

fn rotated_key_hash(workspace_id: Uuid, actor_id: Uuid) -> Vec<u8> {
    let material = format!(
        "comet-transfer-revoked:{workspace_id}:{actor_id}:{}{}",
        Uuid::new_v4().simple(),
        Uuid::new_v4().simple(),
    );
    Sha256::digest(material.as_bytes()).to_vec()
}

/// Same workspace advisory lock key as `crm::fence` and `unipile::workspace_lock`.
async fn workspace_fence(t: &mut PgConnection, workspace_id: Uuid) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::uuid::text, 17))")
        .bind(workspace_id)
        .execute(&mut *t)
        .await?;
    Ok(())
}

/// Lock the owning organization first, then the workspace, re-checking organization_id after
/// acquiring both row locks to avoid race conditions and deadlocks.
async fn lock_org_and_workspace(
    t: &mut PgConnection,
    workspace_id: Uuid,
) -> Result<(OrgRow, WorkspaceRow)> {
    let org_id: Option<Uuid> =
        sqlx::query_scalar("SELECT organization_id FROM workspaces WHERE id = $1")
            .bind(workspace_id)
            .fetch_optional(&mut *t)
            .await?
            .flatten();
    let org_id = org_id.ok_or_else(|| anyhow!("Workspace does not belong to an organization"))?;

    let org: OrgRow = sqlx::query_as(
        "SELECT id, kind, owner_email
         FROM organizations
         WHERE id = $1
         FOR UPDATE",
    )
    .bind(org_id)
    .fetch_optional(&mut *t)
    .await?
    .ok_or_else(|| anyhow!("Organization not found"))?;

    let ws: WorkspaceRow = sqlx::query_as(
        "SELECT id, name, organization_id
         FROM workspaces
         WHERE id = $1
         FOR UPDATE",
    )
    .bind(workspace_id)
    .fetch_optional(&mut *t)
    .await?
    .ok_or_else(|| anyhow!("Workspace not found"))?;

    ensure!(
        ws.organization_id == Some(org.id),
        "Workspace organization changed concurrently; refresh and retry"
    );
    Ok((org, ws))
}

/// Reject transfers of an organization's sole remaining workspace or its original bootstrap
/// workspace (earliest workspace in the organization).
async fn ensure_workspace_transferable(
    t: &mut PgConnection,
    org_id: Uuid,
    workspace_id: Uuid,
) -> Result<()> {
    let org_workspaces: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id
         FROM workspaces
         WHERE organization_id = $1
         ORDER BY created_at ASC NULLS FIRST, id ASC",
    )
    .bind(org_id)
    .fetch_all(&mut *t)
    .await?;

    ensure!(
        org_workspaces.len() > 1,
        "Cannot transfer the sole remaining workspace of an organization"
    );
    ensure!(
        org_workspaces.first().copied() != Some(workspace_id),
        "Cannot transfer the organization's original bootstrap workspace"
    );
    Ok(())
}

async fn load_member_by_actor(
    t: &mut PgConnection,
    workspace_id: Uuid,
    actor_id: Uuid,
    for_update: bool,
) -> Result<Option<MemberRow>> {
    let sql = if for_update {
        "SELECT wm.actor_id, wm.email, wm.role, ac.human, ac.enabled
         FROM workspace_members wm
         JOIN actors ac ON ac.workspace_id = wm.workspace_id AND ac.id = wm.actor_id
         WHERE wm.workspace_id = $1 AND wm.actor_id = $2
           AND ac.id NOT IN (SELECT actor_id FROM system_actors)
         FOR UPDATE OF ac"
    } else {
        "SELECT wm.actor_id, wm.email, wm.role, ac.human, ac.enabled
         FROM workspace_members wm
         JOIN actors ac ON ac.workspace_id = wm.workspace_id AND ac.id = wm.actor_id
         WHERE wm.workspace_id = $1 AND wm.actor_id = $2
           AND ac.id NOT IN (SELECT actor_id FROM system_actors)"
    };
    Ok(sqlx::query_as(sql)
        .bind(workspace_id)
        .bind(actor_id)
        .fetch_optional(&mut *t)
        .await?)
}

async fn load_member_by_email_for_update(
    t: &mut PgConnection,
    workspace_id: Uuid,
    email: &str,
) -> Result<Option<MemberRow>> {
    Ok(sqlx::query_as(
        "SELECT wm.actor_id, wm.email, wm.role, ac.human, ac.enabled
         FROM workspace_members wm
         JOIN actors ac ON ac.workspace_id = wm.workspace_id AND ac.id = wm.actor_id
         WHERE wm.workspace_id = $1 AND lower(wm.email) = $2
           AND ac.id NOT IN (SELECT actor_id FROM system_actors)
         FOR UPDATE OF ac",
    )
    .bind(workspace_id)
    .bind(email)
    .fetch_optional(&mut *t)
    .await?)
}

async fn insert_tenant_audit(
    t: &mut PgConnection,
    organization_id: Uuid,
    workspace_id: Uuid,
    actor_id: Uuid,
    action: &str,
    detail: &Value,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO tenant_audit (organization_id, workspace_id, actor_id, action, detail)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(organization_id)
    .bind(workspace_id)
    .bind(actor_id)
    .bind(action)
    .bind(detail)
    .execute(&mut *t)
    .await?;
    Ok(())
}

async fn insert_workspace_event(
    t: &mut PgConnection,
    workspace_id: Uuid,
    actor_id: Uuid,
    kind: &str,
    detail: &Value,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO events (workspace_id, actor_id, kind, contact_id, detail)
         VALUES ($1, $2, $3, NULL, $4)",
    )
    .bind(workspace_id)
    .bind(actor_id)
    .bind(kind)
    .bind(detail)
    .execute(&mut *t)
    .await?;
    Ok(())
}

async fn offer_transfer(db: &PgPool, a: &crate::Actor, input: &Value) -> Result<Value> {
    ensure!(a.human, "Human owner access required");
    let target_email = normalize_email(required_string(input, "email", 320)?)?;
    let w = a.workspace_id;

    let mut tx = db.begin().await?;
    let t = &mut *tx;
    workspace_fence(t, w).await?;

    let (org, ws) = lock_org_and_workspace(t, w).await?;
    ensure!(
        org.kind == "agency",
        "Only agency organizations can transfer managed workspaces"
    );

    let caller = load_member_by_actor(t, w, a.id, true)
        .await?
        .ok_or_else(|| anyhow!("Active workspace owner membership required"))?;
    ensure!(
        caller.human && caller.enabled && caller.role == "owner",
        "Only an enabled agency organization owner can initiate a workspace transfer"
    );
    let caller_email = caller.email.trim().to_ascii_lowercase();
    if let Some(org_owner) = org
        .owner_email
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        ensure!(
            caller_email == org_owner.to_ascii_lowercase(),
            "Only the organization owner can initiate a workspace transfer"
        );
    }

    ensure_workspace_transferable(t, org.id, w).await?;

    ensure!(
        target_email != caller_email,
        "Transfer recipient email must be distinct from the owner"
    );
    if let Some(org_owner) = org
        .owner_email
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        ensure!(
            target_email != org_owner.to_ascii_lowercase(),
            "Transfer recipient email must be distinct from the owner"
        );
    }

    let recipient = load_member_by_email_for_update(t, w, &target_email)
        .await?
        .ok_or_else(|| anyhow!("Target email is not a member of this workspace"))?;
    ensure!(
        recipient.human && recipient.enabled,
        "Transfer recipient must be an enabled workspace member"
    );
    ensure!(
        recipient.role == "admin",
        "Transfer recipient must have the admin role in this workspace"
    );
    let recipient_email = recipient.email.trim().to_ascii_lowercase();
    ensure!(
        recipient.actor_id != a.id && recipient_email != caller_email,
        "Transfer recipient must be distinct from the owner"
    );

    // Expire overdue pending offers, then invalidate any still-active conflicting offers for this
    // workspace so at most one pending offer exists at any moment.
    let expired_ids: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE workspace_transfers
         SET status = 'expired',
             invalidated_at = now(),
             invalidated_reason = 'expired'
         WHERE workspace_id = $1
           AND status = 'pending'
           AND expires_at <= clock_timestamp()
         RETURNING id",
    )
    .bind(w)
    .fetch_all(&mut *t)
    .await?;

    let superseded_ids: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE workspace_transfers
         SET status = 'superseded',
             invalidated_at = now(),
             invalidated_reason = 'superseded by new transfer offer'
         WHERE workspace_id = $1
           AND status = 'pending'
         RETURNING id",
    )
    .bind(w)
    .fetch_all(&mut *t)
    .await?;

    let created: CreatedTransferRow = sqlx::query_as(
        "INSERT INTO workspace_transfers (
             workspace_id,
             from_organization_id,
             initiated_by_actor_id,
             initiated_by_email,
             recipient_actor_id,
             recipient_email,
             status,
             expires_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, 'pending', now() + make_interval(days => $7))
         RETURNING id, created_at, expires_at",
    )
    .bind(w)
    .bind(org.id)
    .bind(a.id)
    .bind(&caller_email)
    .bind(recipient.actor_id)
    .bind(&recipient_email)
    .bind(TRANSFER_TTL_DAYS)
    .fetch_one(&mut *t)
    .await?;

    let audit_detail = json!({
        "transfer_id": created.id,
        "workspace_id": ws.id,
        "workspace": ws.name,
        "from_organization_id": org.id,
        "initiated_by_actor_id": a.id,
        "initiated_by_email": caller_email,
        "recipient_actor_id": recipient.actor_id,
        "recipient_email": recipient_email,
        "expires_at": created.expires_at,
        "expired_transfer_ids": expired_ids,
        "superseded_transfer_ids": superseded_ids,
    });
    insert_tenant_audit(t, org.id, ws.id, a.id, "transfer.offered", &audit_detail).await?;
    insert_workspace_event(t, ws.id, a.id, "workspace.transfer_offered", &audit_detail).await?;

    tx.commit().await?;

    Ok(json!({
        "id": created.id,
        "workspace_id": ws.id,
        "workspace": ws.name,
        "from_organization_id": org.id,
        "email": recipient_email,
        "recipient_actor_id": recipient.actor_id,
        "initiated_by_actor_id": a.id,
        "status": "pending",
        "expires_at": created.expires_at,
        "created_at": created.created_at,
    }))
}

async fn list_transfers(db: &PgPool, a: &crate::Actor, input: &Value) -> Result<Value> {
    ensure!(a.human, "Human access required");
    ensure!(
        input.is_object() || input.is_null(),
        "Arguments must be an object"
    );
    let w = a.workspace_id;

    let mut conn = db.acquire().await?;
    let caller = load_member_by_actor(&mut conn, w, a.id, false)
        .await?
        .ok_or_else(|| anyhow!("Active workspace membership required"))?;
    ensure!(
        caller.human && caller.enabled,
        "Active workspace membership required"
    );

    if caller.role != "admin" {
        return Ok(json!({ "items": [] }));
    }

    let caller_email = caller.email.trim().to_ascii_lowercase();
    let rows: Vec<PendingTransferItem> = sqlx::query_as(
        "SELECT t.id, w.name AS workspace, t.recipient_email AS email
         FROM workspace_transfers t
         JOIN workspaces w ON w.id = t.workspace_id
         JOIN organizations o ON o.id = w.organization_id
         WHERE t.workspace_id = $1
           AND t.recipient_actor_id = $2
           AND t.recipient_email = $3
           AND t.status = 'pending'
           AND t.expires_at > clock_timestamp()
           AND w.organization_id = t.from_organization_id
           AND o.kind = 'agency'
         ORDER BY t.created_at DESC, t.id DESC",
    )
    .bind(w)
    .bind(a.id)
    .bind(&caller_email)
    .fetch_all(&mut *conn)
    .await?;

    let items: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            json!({
                "id": row.id,
                "workspace": row.workspace,
                "email": row.email,
            })
        })
        .collect();
    Ok(json!({ "items": items }))
}

async fn accept_transfer(db: &PgPool, a: &crate::Actor, input: &Value) -> Result<Value> {
    ensure!(a.human, "Human access required");
    let transfer_id = required_uuid(input, "id")?;
    let w = a.workspace_id;

    let mut tx = db.begin().await?;
    let t = &mut *tx;
    workspace_fence(t, w).await?;

    let (source_org, ws) = lock_org_and_workspace(t, w).await?;
    ensure!(
        source_org.kind == "agency",
        "Only agency organizations can transfer managed workspaces"
    );

    let caller = load_member_by_actor(t, w, a.id, true)
        .await?
        .ok_or_else(|| anyhow!("Active workspace membership required"))?;
    ensure!(
        caller.human && caller.enabled,
        "Active workspace membership required"
    );
    ensure!(
        caller.role == "admin",
        "Only an enabled workspace admin can accept a transfer"
    );
    let caller_email = caller.email.trim().to_ascii_lowercase();
    if let Some(org_owner) = source_org
        .owner_email
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        ensure!(
            caller_email != org_owner.to_ascii_lowercase(),
            "Transfer recipient email must be distinct from the agency owner"
        );
    }

    let offer: TransferOfferRow = sqlx::query_as(
        "SELECT id, from_organization_id, initiated_by_actor_id, initiated_by_email,
                recipient_actor_id, recipient_email, status, expires_at
         FROM workspace_transfers
         WHERE id = $1 AND workspace_id = $2
         FOR UPDATE",
    )
    .bind(transfer_id)
    .bind(w)
    .fetch_optional(&mut *t)
    .await?
    .ok_or_else(|| anyhow!("Transfer offer not found for this workspace"))?;

    // Strict two-party check: only the named recipient themselves may accept.
    ensure!(
        offer.recipient_actor_id == a.id
            && offer.recipient_email == caller_email
            && offer.initiated_by_actor_id != a.id
            && offer.initiated_by_email != caller_email,
        "Only the designated transfer recipient can accept this transfer"
    );

    ensure!(
        offer.status == "pending",
        "Transfer offer is no longer pending (status: {})",
        offer.status
    );
    ensure!(
        offer.from_organization_id == source_org.id,
        "Transfer offer no longer matches the workspace organization"
    );

    let now: DateTime<Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&mut *t)
        .await?;
    if offer.expires_at <= now {
        sqlx::query(
            "UPDATE workspace_transfers
             SET status = 'expired',
                 invalidated_at = now(),
                 invalidated_reason = 'expired'
             WHERE id = $1 AND workspace_id = $2 AND status = 'pending'",
        )
        .bind(offer.id)
        .bind(w)
        .execute(&mut *t)
        .await?;
        tx.commit().await?;
        bail!("Transfer offer has expired");
    }

    // Re-check org invariants under the locked organization row before spinning out.
    ensure_workspace_transferable(t, source_org.id, w).await?;

    // 1. Create the new direct trial organization owned by the recipient.
    let new_org: NewOrgRow = sqlx::query_as(
        "INSERT INTO organizations (name, kind, owner_email, plan, status, trial_ends_at, created_at)
         VALUES ($1, 'direct', $2, 'trial', 'trialing', now() + make_interval(days => $3), now())
         RETURNING id, name, kind, owner_email, plan, status, trial_ends_at",
    )
    .bind(&ws.name)
    .bind(&caller_email)
    .bind(TRIAL_DAYS)
    .fetch_one(&mut *t)
    .await?;

    // 2. Move the workspace into the new direct trial organization, preserving all CRM data in place.
    let moved = sqlx::query(
        "UPDATE workspaces
         SET organization_id = $2
         WHERE id = $1 AND organization_id = $3",
    )
    .bind(w)
    .bind(new_org.id)
    .bind(source_org.id)
    .execute(&mut *t)
    .await?
    .rows_affected();
    ensure!(moved == 1, "Failed to transfer workspace organization");

    // 3. Defensively invalidate any other pending offers and finalize this single-use offer.
    sqlx::query(
        "UPDATE workspace_transfers
         SET status = 'superseded',
             invalidated_at = now(),
             invalidated_reason = 'superseded by accepted transfer'
         WHERE workspace_id = $1 AND id <> $2 AND status = 'pending'",
    )
    .bind(w)
    .bind(offer.id)
    .execute(&mut *t)
    .await?;

    let finalized = sqlx::query(
        "UPDATE workspace_transfers
         SET status = 'accepted',
             accepted_at = now(),
             to_organization_id = $3
         WHERE id = $1 AND workspace_id = $2 AND status = 'pending'",
    )
    .bind(offer.id)
    .bind(w)
    .bind(new_org.id)
    .execute(&mut *t)
    .await?
    .rows_affected();
    ensure!(finalized == 1, "Transfer offer could not be finalized");

    // 4. Remove old org memberships first (before promoting recipient to owner) and clear
    //    delegated agent administration rows without deleting actor history.
    let removed_members = sqlx::query(
        "DELETE FROM workspace_members
         WHERE workspace_id = $1 AND actor_id <> $2",
    )
    .bind(w)
    .bind(a.id)
    .execute(&mut *t)
    .await?
    .rows_affected();

    let promoted = sqlx::query(
        "UPDATE workspace_members
         SET role = 'owner'
         WHERE workspace_id = $1 AND actor_id = $2",
    )
    .bind(w)
    .bind(a.id)
    .execute(&mut *t)
    .await?
    .rows_affected();
    ensure!(
        promoted == 1,
        "Failed to promote recipient to workspace owner"
    );

    sqlx::query(
        "UPDATE actors
         SET can_write = true
         WHERE workspace_id = $1 AND id = $2 AND human AND enabled",
    )
    .bind(w)
    .bind(a.id)
    .execute(&mut *t)
    .await?;

    let revoked_delegations = sqlx::query(
        "DELETE FROM agent_delegations
         WHERE workspace_id = $1",
    )
    .bind(w)
    .execute(&mut *t)
    .await?
    .rows_affected();

    // 5. Revoke all active campaign grants (preserving append-only version and recipient history)
    //    and invalidate all live plan approvals.
    let active_grants: Vec<GrantRevokeRow> = sqlx::query_as(
        "SELECT id, version, agent_id, campaign_id, scope, sender_id, channel
         FROM campaign_grants
         WHERE workspace_id = $1 AND revoked_at IS NULL
         FOR UPDATE",
    )
    .bind(w)
    .fetch_all(&mut *t)
    .await?;

    let revoked_grants = active_grants.len() as u64;
    for grant in active_grants {
        let next_version = grant.version + 1;
        let snapshot: Value = sqlx::query_scalar(
            "UPDATE campaign_grants
             SET revoked_at = now(),
                 revoked_by = $3,
                 revoked_reason = $4,
                 version = $5,
                 updated_at = now()
             WHERE workspace_id = $1 AND id = $2
             RETURNING to_jsonb(campaign_grants) - 'workspace_id'",
        )
        .bind(w)
        .bind(grant.id)
        .bind(a.id)
        .bind(TRANSFER_REASON)
        .bind(next_version)
        .fetch_one(&mut *t)
        .await?;

        sqlx::query(
            "INSERT INTO campaign_grant_recipients
                 (workspace_id, grant_id, grant_version, contact_id, contact_version, recipient, revoked_at)
             SELECT workspace_id, grant_id, $3, contact_id, contact_version, recipient, revoked_at
             FROM campaign_grant_recipients
             WHERE workspace_id = $1 AND grant_id = $2 AND grant_version = $4
             ON CONFLICT (workspace_id, grant_id, grant_version, contact_id) DO NOTHING",
        )
        .bind(w)
        .bind(grant.id)
        .bind(next_version)
        .bind(grant.version)
        .execute(&mut *t)
        .await?;

        sqlx::query(
            "INSERT INTO campaign_grant_versions
                 (workspace_id, id, version, actor_id, snapshot, created_at)
             VALUES ($1, $2, $3, $4, $5, clock_timestamp())",
        )
        .bind(w)
        .bind(grant.id)
        .bind(next_version)
        .bind(a.id)
        .bind(&snapshot)
        .execute(&mut *t)
        .await?;

        insert_workspace_event(
            t,
            w,
            a.id,
            "grant.revoked",
            &json!({
                "id": grant.id,
                "version": next_version,
                "agent_id": grant.agent_id,
                "campaign_id": grant.campaign_id,
                "scope": grant.scope,
                "sender_id": grant.sender_id,
                "channel": grant.channel,
                "reason": TRANSFER_REASON,
            }),
        )
        .await?;
    }

    let invalidated_decisions = sqlx::query(
        "WITH voided AS (
             UPDATE plan_decisions d
             SET invalidated_at = now(),
                 invalidated_reason = $3
             FROM outreach_plans p
             WHERE d.workspace_id = $1
               AND d.approved
               AND d.invalidated_at IS NULL
               AND p.workspace_id = d.workspace_id
               AND p.id = d.plan_id
             RETURNING d.plan_id, d.plan_version, p.contact_id, d.grant_id
         )
         INSERT INTO events (workspace_id, actor_id, kind, contact_id, detail)
         SELECT $1, $2, 'plan.approval_invalidated', contact_id,
                jsonb_build_object(
                    'id', plan_id,
                    'version', plan_version,
                    'grant_id', grant_id,
                    'reason', $3::text
                )
         FROM voided",
    )
    .bind(w)
    .bind(a.id)
    .bind(TRANSFER_REASON)
    .execute(&mut *t)
    .await?
    .rows_affected();

    // 6. Pause old dispatch without destroying history: active campaigns and outreach plans are
    //    paused with owner-hold version snapshots, pending one-off actions and open broadcasts
    //    are cancelled, unresolved delivery auto-resends are cleared, and wakeup leases released.
    let paused_campaigns = sqlx::query(
        "WITH paused AS (
             UPDATE campaigns
             SET status = 'paused',
                 version = version + 1,
                 updated_at = now()
             WHERE workspace_id = $1 AND status = 'active'
             RETURNING id, version,
                       (to_jsonb(campaigns) - 'workspace_id')
                       || jsonb_build_object('requested_status', 'paused') AS snapshot
         )
         INSERT INTO campaign_versions (workspace_id, id, version, actor_id, snapshot, created_at)
         SELECT $1, id, version, $2, snapshot, clock_timestamp()
         FROM paused",
    )
    .bind(w)
    .bind(a.id)
    .execute(&mut *t)
    .await?
    .rows_affected();

    let paused_plans = sqlx::query(
        "WITH paused AS (
             UPDATE outreach_plans
             SET status = 'paused',
                 version = version + 1,
                 updated_at = now()
             WHERE workspace_id = $1 AND status = 'active'
             RETURNING id, version,
                       (to_jsonb(outreach_plans) - 'workspace_id')
                       || jsonb_build_object('requested_status', 'paused') AS snapshot
         )
         INSERT INTO plan_versions (workspace_id, id, version, actor_id, snapshot, created_at)
         SELECT $1, id, version, $2, snapshot, clock_timestamp()
         FROM paused",
    )
    .bind(w)
    .bind(a.id)
    .execute(&mut *t)
    .await?
    .rows_affected();

    let cancelled_actions = sqlx::query(
        "WITH cancelled AS (
             UPDATE actions
             SET status = 'cancelled',
                 decided_at = now()
             WHERE workspace_id = $1 AND status = 'pending'
             RETURNING id, contact_id
         )
         INSERT INTO events (workspace_id, actor_id, kind, contact_id, detail)
         SELECT $1, $2, 'message.cancelled', contact_id,
                jsonb_build_object('id', id, 'reason', $3::text)
         FROM cancelled",
    )
    .bind(w)
    .bind(a.id)
    .bind(TRANSFER_REASON)
    .execute(&mut *t)
    .await?
    .rows_affected();

    let stopped_delivery_jobs = sqlx::query(
        "UPDATE delivery_jobs
         SET resend = false,
             retry_at = NULL,
             reason = coalesce(reason, $2)
         WHERE workspace_id = $1
           AND resolved_at IS NULL
           AND (resend OR retry_at IS NOT NULL)",
    )
    .bind(w)
    .bind(TRANSFER_REASON)
    .execute(&mut *t)
    .await?
    .rows_affected();

    let cancelled_broadcast_rows: Vec<CancelledBroadcastRow> = sqlx::query_as(
        "UPDATE broadcast_editions
         SET status = 'cancelled',
             cancelled_by = $2,
             cancelled_at = now(),
             cancel_reason = $3,
             updated_at = now()
         WHERE workspace_id = $1
           AND status IN ('pending_authorization', 'authorized', 'sending')
         RETURNING id, topic",
    )
    .bind(w)
    .bind(a.id)
    .bind(TRANSFER_REASON)
    .fetch_all(&mut *t)
    .await?;

    let cancelled_broadcasts = cancelled_broadcast_rows.len() as u64;
    if !cancelled_broadcast_rows.is_empty() {
        let edition_ids: Vec<Uuid> = cancelled_broadcast_rows.iter().map(|r| r.id).collect();
        sqlx::query(
            "UPDATE broadcast_deliveries
             SET status = 'cancelled',
                 reason = $3,
                 next_attempt_at = NULL,
                 updated_at = now()
             WHERE workspace_id = $1
               AND edition_id = ANY($2)
               AND status IN ('pending', 'queued')",
        )
        .bind(w)
        .bind(&edition_ids)
        .bind(TRANSFER_REASON)
        .execute(&mut *t)
        .await?;

        for edition in cancelled_broadcast_rows {
            insert_workspace_event(
                t,
                w,
                a.id,
                "broadcast.cancelled",
                &json!({
                    "id": edition.id,
                    "topic": edition.topic,
                    "status": "cancelled",
                    "reason": TRANSFER_REASON,
                }),
            )
            .await?;
        }
    }

    sqlx::query(
        "UPDATE wakeups
         SET lease_id = NULL,
             lease_until = NULL
         WHERE workspace_id = $1
           AND actor_id <> $2
           AND completed_at IS NULL
           AND (lease_id IS NOT NULL OR lease_until IS NOT NULL)",
    )
    .bind(w)
    .bind(a.id)
    .execute(&mut *t)
    .await?;

    // 7. Suspend any live sender connections and cancel open hosted-auth connect sessions without
    //    deleting sender accounts, provider bindings, or delivery history.
    let suspended_senders = sqlx::query(
        "WITH suspended AS (
             UPDATE sender_accounts
             SET enabled = false,
                 live_authorized = false,
                 version = version + 1,
                 updated_at = now()
             WHERE workspace_id = $1
               AND provider <> 'simulation'
               AND (enabled OR live_authorized)
             RETURNING id, version, to_jsonb(sender_accounts) - 'workspace_id' AS snapshot
         )
         INSERT INTO sender_versions (workspace_id, id, version, actor_id, snapshot, created_at)
         SELECT $1, id, version, $2, snapshot, clock_timestamp()
         FROM suspended",
    )
    .bind(w)
    .bind(a.id)
    .execute(&mut *t)
    .await?
    .rows_affected();

    let suspended_accounts: Vec<SuspendedAccountRow> = sqlx::query_as(
        "UPDATE unipile_accounts
         SET status = 'disconnected',
             disconnected_at = now(),
             last_error_code = 'workspace_transferred',
             last_error_detail = 'Suspended on workspace transfer',
             updated_at = now()
         WHERE workspace_id = $1
           AND disconnected_at IS NULL
         RETURNING id, sender_id, provider_account_id",
    )
    .bind(w)
    .fetch_all(&mut *t)
    .await?;

    let suspended_unipile_accounts = suspended_accounts.len() as u64;
    for acct in suspended_accounts {
        insert_workspace_event(
            t,
            w,
            a.id,
            "unipile.account_disconnected",
            &json!({
                "id": acct.id,
                "sender_id": acct.sender_id,
                "provider_account_id": acct.provider_account_id,
                "status": "disconnected",
                "remote_outcome": "suspended_on_transfer",
            }),
        )
        .await?;
    }

    let cancelled_connect_sessions = sqlx::query(
        "UPDATE unipile_connect_sessions
         SET cancelled_at = now()
         WHERE workspace_id = $1
           AND completed_at IS NULL
           AND cancelled_at IS NULL",
    )
    .bind(w)
    .execute(&mut *t)
    .await?
    .rows_affected();

    // 8. Disable all prior agents and human actors except the recipient, rotate their keys, and
    //    revoke all prior sign-in sessions and unredeemed sign-in links.
    let prior_actor_ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id
         FROM actors
         WHERE workspace_id = $1 AND id <> $2
         ORDER BY id
         FOR UPDATE",
    )
    .bind(w)
    .bind(a.id)
    .fetch_all(&mut *t)
    .await?;

    let disabled_actors = prior_actor_ids.len() as u64;
    for prior_id in prior_actor_ids {
        let fresh_hash = rotated_key_hash(w, prior_id);
        sqlx::query(
            "UPDATE actors
             SET enabled = false,
                 can_write = false,
                 can_publish = false,
                 send_mode = 'deny',
                 autonomy_mode = 'review',
                 key_hash = $3
             WHERE workspace_id = $1 AND id = $2",
        )
        .bind(w)
        .bind(prior_id)
        .bind(fresh_hash)
        .execute(&mut *t)
        .await?;
    }

    let revoked_sessions = sqlx::query(
        "UPDATE owner_sign_ins
         SET session_hash = NULL,
             redeemed_at = coalesce(redeemed_at, now())
         WHERE workspace_id = $1
           AND actor_id <> $2
           AND (session_hash IS NOT NULL OR redeemed_at IS NULL)",
    )
    .bind(w)
    .bind(a.id)
    .execute(&mut *t)
    .await?
    .rows_affected();

    // 9. Record tenant audit events for both the source agency organization and the new direct
    //    organization, plus a workspace timeline event.
    let common_detail = json!({
        "transfer_id": offer.id,
        "workspace_id": ws.id,
        "workspace": ws.name,
        "from_organization_id": source_org.id,
        "to_organization_id": new_org.id,
        "initiated_by_actor_id": offer.initiated_by_actor_id,
        "initiated_by_email": offer.initiated_by_email,
        "accepted_by_actor_id": a.id,
        "recipient_email": caller_email,
        "disabled_actors": disabled_actors,
        "removed_members": removed_members,
        "revoked_delegations": revoked_delegations,
        "revoked_sessions": revoked_sessions,
        "revoked_grants": revoked_grants,
        "invalidated_decisions": invalidated_decisions,
        "paused_campaigns": paused_campaigns,
        "paused_plans": paused_plans,
        "cancelled_actions": cancelled_actions,
        "stopped_delivery_jobs": stopped_delivery_jobs,
        "cancelled_broadcasts": cancelled_broadcasts,
        "suspended_senders": suspended_senders,
        "suspended_unipile_accounts": suspended_unipile_accounts,
        "cancelled_connect_sessions": cancelled_connect_sessions,
    });

    let mut source_detail = common_detail.clone();
    source_detail["party"] = json!("source");
    let mut target_detail = common_detail.clone();
    target_detail["party"] = json!("target");

    insert_tenant_audit(
        t,
        source_org.id,
        ws.id,
        a.id,
        "transfer.accepted_out",
        &source_detail,
    )
    .await?;
    insert_tenant_audit(
        t,
        new_org.id,
        ws.id,
        a.id,
        "transfer.accepted_in",
        &target_detail,
    )
    .await?;
    insert_workspace_event(t, ws.id, a.id, "workspace.transferred", &common_detail).await?;

    tx.commit().await?;

    Ok(json!({
        "id": offer.id,
        "status": "accepted",
        "workspace_id": ws.id,
        "workspace": ws.name,
        "from_organization_id": source_org.id,
        "organization_id": new_org.id,
        "organization": {
            "id": new_org.id,
            "name": new_org.name,
            "kind": new_org.kind,
            "owner_email": new_org.owner_email,
            "plan": new_org.plan,
            "status": new_org.status,
            "trial_ends_at": new_org.trial_ends_at,
        },
        "email": caller_email,
        "owner_actor_id": a.id,
        "disabled_actors": disabled_actors,
        "revoked_sessions": revoked_sessions,
        "revoked_grants": revoked_grants,
        "paused_campaigns": paused_campaigns,
        "paused_plans": paused_plans,
        "cancelled_actions": cancelled_actions,
        "cancelled_broadcasts": cancelled_broadcasts,
        "suspended_senders": suspended_senders,
        "suspended_unipile_accounts": suspended_unipile_accounts,
        "cancelled_connect_sessions": cancelled_connect_sessions,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Actor;

    fn hash_bytes(raw: &str) -> Vec<u8> {
        Sha256::digest(raw.as_bytes()).to_vec()
    }

    async fn create_org(
        db: &PgPool,
        name: &str,
        kind: &str,
        owner_email: Option<&str>,
        plan: &str,
    ) -> Uuid {
        sqlx::query_scalar(
            "INSERT INTO organizations (name, kind, owner_email, plan, created_at)
             VALUES ($1, $2, $3, $4, now())
             RETURNING id",
        )
        .bind(name)
        .bind(kind)
        .bind(owner_email)
        .bind(plan)
        .fetch_one(db)
        .await
        .unwrap()
    }

    async fn create_workspace(db: &PgPool, org_id: Uuid, name: &str, age_hours: i32) -> Uuid {
        sqlx::query_scalar(
            "INSERT INTO workspaces (name, organization_id, created_at)
             VALUES ($1, $2, now() - make_interval(hours => $3))
             RETURNING id",
        )
        .bind(name)
        .bind(org_id)
        .bind(age_hours)
        .fetch_one(db)
        .await
        .unwrap()
    }

    async fn create_member(
        db: &PgPool,
        workspace_id: Uuid,
        name: &str,
        email: &str,
        role: &str,
        enabled: bool,
        secret: &str,
    ) -> Actor {
        let actor: Actor = sqlx::query_as(
            "INSERT INTO actors (workspace_id, name, key_hash, human, enabled, can_write, send_mode)
             VALUES ($1, $2, $3, true, $4, true, 'deny')
             RETURNING *",
        )
        .bind(workspace_id)
        .bind(name)
        .bind(hash_bytes(secret))
        .bind(enabled)
        .fetch_one(db)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO workspace_members (workspace_id, actor_id, email, role, created_at)
             VALUES ($1, $2, $3, $4, now())",
        )
        .bind(workspace_id)
        .bind(actor.id)
        .bind(email.to_ascii_lowercase())
        .bind(role)
        .execute(db)
        .await
        .unwrap();

        actor
    }

    async fn create_agent(
        db: &PgPool,
        workspace_id: Uuid,
        name: &str,
        send_mode: &str,
        autonomy_mode: &str,
        secret: &str,
    ) -> Actor {
        sqlx::query_as(
            "INSERT INTO actors
                 (workspace_id, name, key_hash, human, enabled, can_write, can_publish, send_mode, autonomy_mode)
             VALUES ($1, $2, $3, false, true, true, true, $4, $5)
             RETURNING *",
        )
        .bind(workspace_id)
        .bind(name)
        .bind(hash_bytes(secret))
        .bind(send_mode)
        .bind(autonomy_mode)
        .fetch_one(db)
        .await
        .unwrap()
    }

    struct AgencyFixture {
        agency_org_id: Uuid,
        bootstrap_ws: Uuid,
        managed_ws: Uuid,
        bootstrap_owner: Actor,
        bootstrap_admin: Actor,
        owner: Actor,
        admin: Actor,
        second_admin: Actor,
        operator: Actor,
        disabled_admin: Actor,
        agent: Actor,
        sub_agent: Actor,
    }

    impl AgencyFixture {
        async fn setup(db: &PgPool) -> Self {
            let agency_org_id = create_org(
                db,
                "Fictional Agency",
                "agency",
                Some("owner@agency.example"),
                "agency",
            )
            .await;
            let bootstrap_ws = create_workspace(db, agency_org_id, "Agency HQ", 48).await;
            let managed_ws = create_workspace(db, agency_org_id, "Managed Client", 12).await;

            let bootstrap_owner = create_member(
                db,
                bootstrap_ws,
                "Agency Owner HQ",
                "owner@agency.example",
                "owner",
                true,
                "hq-owner-key",
            )
            .await;
            let bootstrap_admin = create_member(
                db,
                bootstrap_ws,
                "HQ Admin",
                "hq-admin@agency.example",
                "admin",
                true,
                "hq-admin-key",
            )
            .await;

            let owner = create_member(
                db,
                managed_ws,
                "Agency Owner",
                "owner@agency.example",
                "owner",
                true,
                "managed-owner-key",
            )
            .await;
            let admin = create_member(
                db,
                managed_ws,
                "Client Admin",
                "admin@client.example",
                "admin",
                true,
                "client-admin-key",
            )
            .await;
            let second_admin = create_member(
                db,
                managed_ws,
                "Second Admin",
                "second@client.example",
                "admin",
                true,
                "second-admin-key",
            )
            .await;
            let operator = create_member(
                db,
                managed_ws,
                "Agency Operator",
                "operator@agency.example",
                "operator",
                true,
                "operator-key",
            )
            .await;
            let disabled_admin = create_member(
                db,
                managed_ws,
                "Disabled Admin",
                "disabled@client.example",
                "admin",
                false,
                "disabled-admin-key",
            )
            .await;
            let agent = create_agent(
                db,
                managed_ws,
                "Outreach Bot",
                "allow",
                "autonomous",
                "agent-key-1",
            )
            .await;
            let sub_agent = create_agent(
                db,
                managed_ws,
                "Helper Bot",
                "review",
                "review",
                "agent-key-2",
            )
            .await;

            Self {
                agency_org_id,
                bootstrap_ws,
                managed_ws,
                bootstrap_owner,
                bootstrap_admin,
                owner,
                admin,
                second_admin,
                operator,
                disabled_admin,
                agent,
                sub_agent,
            }
        }
    }

    #[test]
    fn email_and_uuid_validation() {
        assert_eq!(
            normalize_email("  Alice.Smith+1@Client.Example  ").unwrap(),
            "alice.smith+1@client.example"
        );
        for bad in [
            "",
            "plain",
            "@example.com",
            "user@",
            "user@localhost",
            "user name@example.com",
            "user@bad..example.com",
            "user@-bad.example.com",
            ".leading@example.com",
            "a@b.c\n",
        ] {
            assert!(normalize_email(bad).is_err(), "should reject {bad:?}");
        }

        let valid = Uuid::new_v4();
        assert_eq!(
            required_uuid(&json!({ "id": valid.to_string() }), "id").unwrap(),
            valid
        );
        assert!(required_uuid(&json!({ "id": Uuid::nil().to_string() }), "id").is_err());
        assert!(required_uuid(&json!({ "id": "not-a-uuid" }), "id").is_err());
        assert!(required_uuid(&json!({}), "id").is_err());

        let w = Uuid::new_v4();
        let a = Uuid::new_v4();
        let h1 = rotated_key_hash(w, a);
        let h2 = rotated_key_hash(w, a);
        assert_eq!(h1.len(), 32);
        assert_eq!(h2.len(), 32);
        assert_ne!(h1, h2);
    }

    #[sqlx::test]
    async fn full_two_party_transfer_spins_out_workspace_and_preserves_history(db: PgPool) {
        let f = AgencyFixture::setup(&db).await;
        let w = f.managed_ws;

        // Seed CRM data that must survive intact across transfer.
        let contact_id: Uuid = sqlx::query_scalar(
            "INSERT INTO contacts (workspace_id, name, email, company, notes)
             VALUES ($1, 'Jordan Ellis', 'jordan@prospect.example', 'Northstar', 'Key account')
             RETURNING id",
        )
        .bind(w)
        .fetch_one(&db)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO contact_addresses (workspace_id, contact_id, channel, address)
             VALUES ($1, $2, 'linkedin', 'https://www.linkedin.com/in/jordan-ellis/')",
        )
        .bind(w)
        .bind(contact_id)
        .execute(&db)
        .await
        .unwrap();

        let record_id: Uuid = sqlx::query_scalar(
            "INSERT INTO records (workspace_id, kind, title, stage, notes)
             VALUES ($1, 'deal', 'Annual Renewal', 'proposal', 'Preserved across transfer')
             RETURNING id",
        )
        .bind(w)
        .fetch_one(&db)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO record_contacts (workspace_id, record_id, contact_id)
             VALUES ($1, $2, $3)",
        )
        .bind(w)
        .bind(record_id)
        .bind(contact_id)
        .execute(&db)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO subscriptions (workspace_id, contact_id, topic, subscribed, evidence)
             VALUES ($1, $2, 'product-news', true, 'signup form')",
        )
        .bind(w)
        .bind(contact_id)
        .execute(&db)
        .await
        .unwrap();

        let goal_id: Uuid = sqlx::query_scalar(
            "INSERT INTO goals (workspace_id, actor_id, title, notes)
             VALUES ($1, $2, 'Q3 Outreach', 'Keep history')
             RETURNING id",
        )
        .bind(w)
        .bind(f.agent.id)
        .fetch_one(&db)
        .await
        .unwrap();

        // Agent delegation to be revoked.
        sqlx::query(
            "INSERT INTO agent_delegations (workspace_id, admin_id, agent_id, granted_by, granted_after)
             VALUES ($1, $2, $3, $4, 0)",
        )
        .bind(w)
        .bind(f.agent.id)
        .bind(f.sub_agent.id)
        .bind(f.owner.id)
        .execute(&db)
        .await
        .unwrap();

        // Sessions: active + unredeemed for prior owner, active for operator, active for recipient.
        sqlx::query(
            "INSERT INTO owner_sign_ins
                 (link_hash, workspace_id, actor_id, binding, actor_key_hash, redeemed_at, session_hash)
             VALUES
                 ($1, $2, $3, $4, $5, now(), $6),
                 ($7, $2, $3, $4, $5, NULL, NULL),
                 ($8, $2, $9, $4, $10, now(), $11),
                 ($12, $2, $13, $4, $14, now(), $15)",
        )
        .bind(hash_bytes("owner-link-1"))
        .bind(w)
        .bind(f.owner.id)
        .bind(hash_bytes("binding"))
        .bind(hash_bytes("managed-owner-key"))
        .bind(hash_bytes("owner-session-1"))
        .bind(hash_bytes("owner-link-unredeemed"))
        .bind(hash_bytes("op-link-1"))
        .bind(f.operator.id)
        .bind(hash_bytes("operator-key"))
        .bind(hash_bytes("op-session-1"))
        .bind(hash_bytes("admin-link-1"))
        .bind(f.admin.id)
        .bind(hash_bytes("client-admin-key"))
        .bind(hash_bytes("admin-session-1"))
        .execute(&db)
        .await
        .unwrap();

        // Live Unipile sender + active Unipile account + open connect session + historical delivery.
        let live_sender_id: Uuid = sqlx::query_scalar(
            "INSERT INTO sender_accounts
                 (workspace_id, name, channel, address, provider, credential_ref, enabled, live_authorized)
             VALUES ($1, 'Client Live Mail', 'email', 'outreach@client.example', 'unipile', 'env:UNIPILE_CLIENT_MAIL', true, true)
             RETURNING id",
        )
        .bind(w)
        .fetch_one(&db)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO sender_versions (workspace_id, id, version, actor_id, snapshot)
             SELECT workspace_id, id, version, $2, to_jsonb(sender_accounts) - 'workspace_id'
             FROM sender_accounts WHERE workspace_id = $1 AND id = $3",
        )
        .bind(w)
        .bind(f.owner.id)
        .bind(live_sender_id)
        .execute(&db)
        .await
        .unwrap();

        let unipile_acct_id: Uuid = sqlx::query_scalar(
            "INSERT INTO unipile_accounts
                 (workspace_id, sender_id, provider_account_id, provider_type, status)
             VALUES ($1, $2, 'acc_live_transfer_1', 'GOOGLE_OAUTH', 'ok')
             RETURNING id",
        )
        .bind(w)
        .bind(live_sender_id)
        .fetch_one(&db)
        .await
        .unwrap();

        let connect_session_id: Uuid = sqlx::query_scalar(
            "INSERT INTO unipile_connect_sessions
                 (workspace_id, sender_id, actor_id, flow_type, state_hash, expires_at)
             VALUES ($1, $2, $3, 'create', $4, now() + interval '1 hour')
             RETURNING id",
        )
        .bind(w)
        .bind(live_sender_id)
        .bind(f.owner.id)
        .bind(hash_bytes("connect-state-1"))
        .fetch_one(&db)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO unipile_deliveries
                 (workspace_id, correlation_id, sender_id, unipile_account_id, provider_account_id,
                  channel, operation, recipient, subject, body_sha256, status, provider_message_id)
             VALUES ($1, 'corr_hist_1', $2, $3, 'acc_live_transfer_1',
                     'email', 'email_send', 'jordan@prospect.example', 'Hello', $4, 'sent', 'msg_hist_1')",
        )
        .bind(w)
        .bind(live_sender_id)
        .bind(unipile_acct_id)
        .bind(hash_bytes("historical-body"))
        .execute(&db)
        .await
        .unwrap();

        // Simulation sender for campaign grant + outreach plan + delivery job.
        let sim_sender_id: Uuid = sqlx::query_scalar(
            "INSERT INTO sender_accounts (workspace_id, name, channel, address, provider, enabled)
             VALUES ($1, 'Sim Mail', 'email', 'sim@client.example', 'simulation', true)
             RETURNING id",
        )
        .bind(w)
        .fetch_one(&db)
        .await
        .unwrap();

        let audience_id: Uuid = sqlx::query_scalar(
            "INSERT INTO audiences (workspace_id, name) VALUES ($1, 'Prospects') RETURNING id",
        )
        .bind(w)
        .fetch_one(&db)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO audience_members (workspace_id, audience_id, contact_id, active)
             VALUES ($1, $2, $3, true)",
        )
        .bind(w)
        .bind(audience_id)
        .bind(contact_id)
        .execute(&db)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO audience_versions (workspace_id, id, version, actor_id, snapshot)
             VALUES ($1, $2, 1, $3, $4)",
        )
        .bind(w)
        .bind(audience_id)
        .bind(f.owner.id)
        .bind(json!({"id": audience_id, "name": "Prospects", "version": 1, "contact_ids": [contact_id]}))
        .execute(&db)
        .await
        .unwrap();

        let campaign_id: Uuid = sqlx::query_scalar(
            "INSERT INTO campaigns (workspace_id, audience_id, name, status)
             VALUES ($1, $2, 'Spring Campaign', 'active')
             RETURNING id",
        )
        .bind(w)
        .bind(audience_id)
        .fetch_one(&db)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO campaign_versions (workspace_id, id, version, actor_id, snapshot)
             SELECT workspace_id, id, version, $2,
                    (to_jsonb(campaigns) - 'workspace_id') || jsonb_build_object('requested_status', 'active')
             FROM campaigns WHERE workspace_id = $1 AND id = $3",
        )
        .bind(w)
        .bind(f.owner.id)
        .bind(campaign_id)
        .execute(&db)
        .await
        .unwrap();

        // Active campaign grant.
        let grant_id: Uuid = sqlx::query_scalar(
            "INSERT INTO campaign_grants
                 (workspace_id, agent_id, granted_by, campaign_id, audience_id, audience_version,
                  sender_id, channel, expires_at, max_touches, total_budget, scope)
             VALUES ($1, $2, $3, $4, $5, 1, $6, 'email', now() + interval '7 days', 3, 100, 'standing')
             RETURNING id",
        )
        .bind(w)
        .bind(f.agent.id)
        .bind(f.owner.id)
        .bind(campaign_id)
        .bind(audience_id)
        .bind(sim_sender_id)
        .fetch_one(&db)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO campaign_grant_versions (workspace_id, id, version, actor_id, snapshot)
             SELECT workspace_id, id, version, $2, to_jsonb(campaign_grants) - 'workspace_id'
             FROM campaign_grants WHERE workspace_id = $1 AND id = $3",
        )
        .bind(w)
        .bind(f.owner.id)
        .bind(grant_id)
        .execute(&db)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO campaign_grant_recipients
                 (workspace_id, grant_id, grant_version, contact_id, contact_version, recipient)
             VALUES ($1, $2, 1, $3, 1, 'jordan@prospect.example')",
        )
        .bind(w)
        .bind(grant_id)
        .bind(contact_id)
        .execute(&db)
        .await
        .unwrap();

        // Active outreach plan + touch + approved decision + retryable delivery job.
        let plan_id: Uuid = sqlx::query_scalar(
            "INSERT INTO outreach_plans
                 (workspace_id, campaign_id, audience_id, contact_id, actor_id, contact_version, status)
             VALUES ($1, $2, $3, $4, $5, 1, 'active')
             RETURNING id",
        )
        .bind(w)
        .bind(campaign_id)
        .bind(audience_id)
        .bind(contact_id)
        .bind(f.agent.id)
        .fetch_one(&db)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO plan_versions (workspace_id, id, version, actor_id, snapshot)
             SELECT workspace_id, id, version, $2,
                    (to_jsonb(outreach_plans) - 'workspace_id') || jsonb_build_object('requested_status', 'active')
             FROM outreach_plans WHERE workspace_id = $1 AND id = $3",
        )
        .bind(w)
        .bind(f.agent.id)
        .bind(plan_id)
        .execute(&db)
        .await
        .unwrap();

        let touch_id: Uuid = sqlx::query_scalar(
            "INSERT INTO plan_touches
                 (workspace_id, plan_id, contact_id, channel, sender_id, recipient, subject, body, due_at)
             VALUES ($1, $2, $3, 'email', $4, 'jordan@prospect.example', 'Touch 1', 'Hello', now() + interval '1 hour')
             RETURNING id",
        )
        .bind(w)
        .bind(plan_id)
        .bind(contact_id)
        .bind(sim_sender_id)
        .fetch_one(&db)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO plan_decisions
                 (workspace_id, plan_id, plan_version, actor_id, approved, grant_id, grant_version)
             VALUES ($1, $2, 1, $3, true, $4, 1)",
        )
        .bind(w)
        .bind(plan_id)
        .bind(f.agent.id)
        .bind(grant_id)
        .execute(&db)
        .await
        .unwrap();

        let failed_touch_action: Uuid = sqlx::query_scalar(
            "INSERT INTO actions
                 (workspace_id, actor_id, contact_id, contact_version, recipient, subject, body,
                  status, channel, sender_id, plan_id, plan_version, touch_id)
             VALUES ($1, $2, $3, 1, 'jordan@prospect.example', 'Touch 1', 'Hello',
                     'failed', 'email', $4, $5, 1, $6)
             RETURNING id",
        )
        .bind(w)
        .bind(f.agent.id)
        .bind(contact_id)
        .bind(sim_sender_id)
        .bind(plan_id)
        .bind(touch_id)
        .fetch_one(&db)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO delivery_jobs
                 (workspace_id, action_id, provider, last_attempt_at, resend, retry_at)
             VALUES ($1, $2, 'simulation', now(), true, now() + interval '5 minutes')",
        )
        .bind(w)
        .bind(failed_touch_action)
        .execute(&db)
        .await
        .unwrap();

        // One pending action (must be cancelled) and one simulated action (history preserved).
        let pending_action: Uuid = sqlx::query_scalar(
            "INSERT INTO actions
                 (workspace_id, actor_id, contact_id, contact_version, recipient, subject, body, status)
             VALUES ($1, $2, $3, 1, 'jordan@prospect.example', 'Pending Note', 'Body', 'pending')
             RETURNING id",
        )
        .bind(w)
        .bind(f.agent.id)
        .bind(contact_id)
        .fetch_one(&db)
        .await
        .unwrap();

        let historical_action: Uuid = sqlx::query_scalar(
            "INSERT INTO actions
                 (workspace_id, actor_id, contact_id, contact_version, recipient, subject, body, status)
             VALUES ($1, $2, $3, 1, 'jordan@prospect.example', 'Sent Earlier', 'Body', 'simulated')
             RETURNING id",
        )
        .bind(w)
        .bind(f.agent.id)
        .bind(contact_id)
        .fetch_one(&db)
        .await
        .unwrap();

        // Authorized newsletter broadcast with one queued delivery (must cancel) and one delivered
        // historical row (must remain delivered).
        let content_hash = hex::encode(hash_bytes("edition-content"));
        let broadcast_id: Uuid = sqlx::query_scalar(
            "INSERT INTO broadcast_editions
                 (workspace_id, actor_id, topic, subject, body_text, scheduled_at,
                  max_recipients, recipient_count, content_sha256, status,
                  authorized_by, authorized_at, authorized_content_sha256)
             VALUES ($1, $2, 'product-news', 'Monthly Update', 'Hello subscribers', now() + interval '2 hours',
                     100, 1, $3, 'authorized', $4, now(), $3)
             RETURNING id",
        )
        .bind(w)
        .bind(f.agent.id)
        .bind(&content_hash)
        .bind(f.owner.id)
        .fetch_one(&db)
        .await
        .unwrap();

        let queued_delivery_id: Uuid = sqlx::query_scalar(
            "INSERT INTO broadcast_deliveries
                 (workspace_id, contact_id, edition_id, contact_version, subscription_updated_at,
                  recipient, topic, status, next_attempt_at)
             VALUES ($1, $2, $3, 1, now(), 'jordan@prospect.example', 'product-news', 'queued', now() + interval '2 hours')
             RETURNING id",
        )
        .bind(w)
        .bind(contact_id)
        .bind(broadcast_id)
        .fetch_one(&db)
        .await
        .unwrap();

        // Leased wakeup for prior agent.
        let wakeup_id: Uuid = sqlx::query_scalar(
            "INSERT INTO wakeups (workspace_id, actor_id, contact_id, reason, due_at, lease_id, lease_until)
             VALUES ($1, $2, $3, 'follow up', now(), gen_random_uuid(), now() + interval '10 minutes')
             RETURNING id",
        )
        .bind(w)
        .bind(f.agent.id)
        .bind(contact_id)
        .fetch_one(&db)
        .await
        .unwrap();

        // Step 1: Agency owner offers transfer to enabled admin (case-insensitive email).
        let offer = manage(
            &db,
            &f.owner,
            "transfer",
            &json!({ "email": "  Admin@Client.Example " }),
        )
        .await
        .unwrap();
        let offer_id: Uuid = offer["id"].as_str().unwrap().parse().unwrap();
        assert_eq!(offer["status"], "pending");
        assert_eq!(offer["workspace"], "Managed Client");
        assert_eq!(offer["email"], "admin@client.example");

        // Step 2: Only the designated active admin sees the offer in `transfers`.
        let recipient_offers = manage(&db, &f.admin, "transfers", &json!({}))
            .await
            .unwrap();
        assert_eq!(
            recipient_offers,
            json!({
                "items": [{
                    "id": offer_id,
                    "workspace": "Managed Client",
                    "email": "admin@client.example",
                }]
            })
        );
        assert_eq!(
            manage(&db, &f.owner, "transfers", &json!({}))
                .await
                .unwrap(),
            json!({ "items": [] })
        );
        assert_eq!(
            manage(&db, &f.second_admin, "transfers", &json!({}))
                .await
                .unwrap(),
            json!({ "items": [] })
        );

        // Step 3: Recipient accepts transfer.
        let accepted = manage(&db, &f.admin, "accept_transfer", &json!({ "id": offer_id }))
            .await
            .unwrap();
        let new_org_id: Uuid = accepted["organization_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert_ne!(new_org_id, f.agency_org_id);
        assert_eq!(accepted["status"], "accepted");
        assert_eq!(accepted["organization"]["kind"], "direct");
        assert_eq!(accepted["organization"]["plan"], "trial");
        assert_eq!(accepted["organization"]["status"], "trialing");
        assert_eq!(
            accepted["organization"]["owner_email"],
            "admin@client.example"
        );
        assert!(accepted["organization"]["trial_ends_at"].is_string());

        // Step 4: Verify organization & workspace tenancy.
        let ws_org: Uuid =
            sqlx::query_scalar("SELECT organization_id FROM workspaces WHERE id = $1")
                .bind(w)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(ws_org, new_org_id);

        let bootstrap_org: Uuid =
            sqlx::query_scalar("SELECT organization_id FROM workspaces WHERE id = $1")
                .bind(f.bootstrap_ws)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(bootstrap_org, f.agency_org_id);

        let (org_kind, org_plan, org_status, org_owner): (String, String, String, Option<String>) =
            sqlx::query_as(
                "SELECT kind, plan, status, owner_email FROM organizations WHERE id = $1",
            )
            .bind(new_org_id)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(org_kind, "direct");
        assert_eq!(org_plan, "trial");
        assert_eq!(org_status, "trialing");
        assert_eq!(org_owner.as_deref(), Some("admin@client.example"));

        // Step 5: Verify memberships, disabled actors, and rotated keys.
        let members: Vec<(Uuid, String, String)> = sqlx::query_as(
            "SELECT actor_id, email, role FROM workspace_members WHERE workspace_id = $1",
        )
        .bind(w)
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(
            members,
            vec![(
                f.admin.id,
                "admin@client.example".to_owned(),
                "owner".to_owned()
            )]
        );

        let recipient_state: (bool, bool, Vec<u8>) = sqlx::query_as(
            "SELECT enabled, can_write, key_hash FROM actors WHERE workspace_id = $1 AND id = $2",
        )
        .bind(w)
        .bind(f.admin.id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert!(recipient_state.0);
        assert!(recipient_state.1);
        assert_eq!(recipient_state.2, hash_bytes("client-admin-key"));

        for (prior_id, old_secret) in [
            (f.owner.id, "managed-owner-key"),
            (f.second_admin.id, "second-admin-key"),
            (f.operator.id, "operator-key"),
            (f.disabled_admin.id, "disabled-admin-key"),
            (f.agent.id, "agent-key-1"),
            (f.sub_agent.id, "agent-key-2"),
        ] {
            let (enabled, can_write, can_publish, send_mode, autonomy_mode, key_hash): (
                bool,
                bool,
                bool,
                String,
                String,
                Vec<u8>,
            ) = sqlx::query_as(
                "SELECT enabled, can_write, can_publish, send_mode, autonomy_mode, key_hash
                 FROM actors WHERE workspace_id = $1 AND id = $2",
            )
            .bind(w)
            .bind(prior_id)
            .fetch_one(&db)
            .await
            .unwrap();
            assert!(!enabled);
            assert!(!can_write);
            assert!(!can_publish);
            assert_eq!(send_mode, "deny");
            assert_eq!(autonomy_mode, "review");
            assert_ne!(key_hash, hash_bytes(old_secret));
            assert_eq!(key_hash.len(), 32);
        }

        // Delegations removed.
        let delegation_count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM agent_delegations WHERE workspace_id = $1")
                .bind(w)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(delegation_count, 0);

        // Prior sessions and unredeemed links revoked; recipient's own session preserved.
        let prior_live_sessions: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM owner_sign_ins
             WHERE workspace_id = $1 AND actor_id <> $2
               AND (session_hash IS NOT NULL OR redeemed_at IS NULL)",
        )
        .bind(w)
        .bind(f.admin.id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(prior_live_sessions, 0);

        let recipient_live_sessions: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM owner_sign_ins
             WHERE workspace_id = $1 AND actor_id = $2 AND session_hash IS NOT NULL",
        )
        .bind(w)
        .bind(f.admin.id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(recipient_live_sessions, 1);

        // Grants revoked and version history appended; plan decisions invalidated.
        let (grant_revoked_by, grant_version): (Option<Uuid>, i64) = sqlx::query_as(
            "SELECT revoked_by, version FROM campaign_grants WHERE workspace_id = $1 AND id = $2",
        )
        .bind(w)
        .bind(grant_id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(grant_revoked_by, Some(f.admin.id));
        assert_eq!(grant_version, 2);

        let grant_versions_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM campaign_grant_versions WHERE workspace_id = $1 AND id = $2",
        )
        .bind(w)
        .bind(grant_id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(grant_versions_count, 2);

        let plan_approval: String = sqlx::query_scalar(
            "SELECT approval FROM plan_details WHERE workspace_id = $1 AND id = $2",
        )
        .bind(w)
        .bind(plan_id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(plan_approval, "invalidated");

        // Dispatch paused (campaigns, plans, pending actions, delivery_jobs, broadcasts, wakeups).
        let (camp_status, camp_ver): (String, i64) = sqlx::query_as(
            "SELECT status, version FROM campaigns WHERE workspace_id = $1 AND id = $2",
        )
        .bind(w)
        .bind(campaign_id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(camp_status, "paused");
        assert_eq!(camp_ver, 2);

        let (plan_status, plan_ver): (String, i64) = sqlx::query_as(
            "SELECT status, version FROM outreach_plans WHERE workspace_id = $1 AND id = $2",
        )
        .bind(w)
        .bind(plan_id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(plan_status, "paused");
        assert_eq!(plan_ver, 2);

        let pending_status: String =
            sqlx::query_scalar("SELECT status FROM actions WHERE workspace_id = $1 AND id = $2")
                .bind(w)
                .bind(pending_action)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(pending_status, "cancelled");

        let hist_status: String =
            sqlx::query_scalar("SELECT status FROM actions WHERE workspace_id = $1 AND id = $2")
                .bind(w)
                .bind(historical_action)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(hist_status, "simulated");

        let (job_resend, job_retry): (bool, Option<DateTime<Utc>>) = sqlx::query_as(
            "SELECT resend, retry_at FROM delivery_jobs WHERE workspace_id = $1 AND action_id = $2",
        )
        .bind(w)
        .bind(failed_touch_action)
        .fetch_one(&db)
        .await
        .unwrap();
        assert!(!job_resend);
        assert!(job_retry.is_none());

        let broadcast_status: String = sqlx::query_scalar(
            "SELECT status FROM broadcast_editions WHERE workspace_id = $1 AND id = $2",
        )
        .bind(w)
        .bind(broadcast_id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(broadcast_status, "cancelled");

        let delivery_status: String = sqlx::query_scalar(
            "SELECT status FROM broadcast_deliveries WHERE workspace_id = $1 AND id = $2",
        )
        .bind(w)
        .bind(queued_delivery_id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(delivery_status, "cancelled");

        let wake_lease: Option<Uuid> =
            sqlx::query_scalar("SELECT lease_id FROM wakeups WHERE workspace_id = $1 AND id = $2")
                .bind(w)
                .bind(wakeup_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert!(wake_lease.is_none());

        // Live sender suspended and Unipile connection disconnected without losing history.
        let (sender_enabled, sender_live, sender_ver): (bool, bool, i64) = sqlx::query_as(
            "SELECT enabled, live_authorized, version FROM sender_accounts WHERE workspace_id = $1 AND id = $2",
        )
        .bind(w)
        .bind(live_sender_id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert!(!sender_enabled);
        assert!(!sender_live);
        assert_eq!(sender_ver, 2);

        let (acct_status, acct_disconnected): (String, Option<DateTime<Utc>>) = sqlx::query_as(
            "SELECT status, disconnected_at FROM unipile_accounts WHERE workspace_id = $1 AND id = $2",
        )
        .bind(w)
        .bind(unipile_acct_id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(acct_status, "disconnected");
        assert!(acct_disconnected.is_some());

        let session_cancelled: Option<DateTime<Utc>> = sqlx::query_scalar(
            "SELECT cancelled_at FROM unipile_connect_sessions WHERE workspace_id = $1 AND id = $2",
        )
        .bind(w)
        .bind(connect_session_id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert!(session_cancelled.is_some());

        // All CRM data and delivery history preserved intact.
        let preserved_counts: (i64, i64, i64, i64, i64) = sqlx::query_as(
            "SELECT
                (SELECT count(*) FROM contacts WHERE workspace_id = $1 AND id = $2),
                (SELECT count(*) FROM records WHERE workspace_id = $1 AND id = $3),
                (SELECT count(*) FROM subscriptions WHERE workspace_id = $1 AND contact_id = $2),
                (SELECT count(*) FROM goals WHERE workspace_id = $1 AND id = $4),
                (SELECT count(*) FROM unipile_deliveries WHERE workspace_id = $1)",
        )
        .bind(w)
        .bind(contact_id)
        .bind(record_id)
        .bind(goal_id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(preserved_counts, (1, 1, 1, 1, 1));

        // Tenant audit events recorded for BOTH source agency org and new direct org.
        let source_actions: Vec<String> = sqlx::query_scalar(
            "SELECT action FROM tenant_audit
             WHERE organization_id = $1 AND workspace_id = $2
             ORDER BY action",
        )
        .bind(f.agency_org_id)
        .bind(w)
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(
            source_actions,
            vec!["transfer.accepted_out", "transfer.offered"]
        );

        let target_actions: Vec<String> = sqlx::query_scalar(
            "SELECT action FROM tenant_audit
             WHERE organization_id = $1 AND workspace_id = $2",
        )
        .bind(new_org_id)
        .bind(w)
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(target_actions, vec!["transfer.accepted_in"]);

        // Single-use finality: replay fails, list is empty, DB trigger blocks deletion/mutation.
        assert!(
            manage(&db, &f.admin, "accept_transfer", &json!({ "id": offer_id }))
                .await
                .is_err()
        );
        assert_eq!(
            manage(&db, &f.admin, "transfers", &json!({}))
                .await
                .unwrap(),
            json!({ "items": [] })
        );
        assert!(
            manage(
                &db,
                &f.owner,
                "transfer",
                &json!({ "email": "admin@client.example" })
            )
            .await
            .is_err()
        );
        assert!(
            sqlx::query("DELETE FROM workspace_transfers WHERE id = $1")
                .bind(offer_id)
                .execute(&db)
                .await
                .is_err()
        );
        assert!(
            sqlx::query("UPDATE workspace_transfers SET status = 'pending', accepted_at = NULL, to_organization_id = NULL WHERE id = $1")
                .bind(offer_id)
                .execute(&db)
                .await
                .is_err()
        );
    }

    #[sqlx::test]
    async fn rejects_unauthorized_callers_direct_orgs_and_ineligible_recipients(db: PgPool) {
        let f = AgencyFixture::setup(&db).await;

        // Non-owners and agents cannot initiate transfer.
        assert!(
            manage(
                &db,
                &f.admin,
                "transfer",
                &json!({ "email": "second@client.example" })
            )
            .await
            .is_err()
        );
        assert!(
            manage(
                &db,
                &f.operator,
                "transfer",
                &json!({ "email": "admin@client.example" })
            )
            .await
            .is_err()
        );
        assert!(
            manage(
                &db,
                &f.agent,
                "transfer",
                &json!({ "email": "admin@client.example" })
            )
            .await
            .is_err()
        );

        // Owner cannot transfer to themselves, non-admin, disabled admin, or outsider.
        for bad_email in [
            "owner@agency.example",
            "OWNER@AGENCY.EXAMPLE",
            "operator@agency.example",
            "disabled@client.example",
            "hq-admin@agency.example",
            "nobody@client.example",
        ] {
            assert!(
                manage(&db, &f.owner, "transfer", &json!({ "email": bad_email }))
                    .await
                    .is_err(),
                "expected rejection for {bad_email}"
            );
        }

        // Disabled member and non-human agent cannot list transfers.
        assert!(
            manage(&db, &f.disabled_admin, "transfers", &json!({}))
                .await
                .is_err()
        );
        assert!(
            manage(&db, &f.agent, "transfers", &json!({}))
                .await
                .is_err()
        );

        // Unsupported action fails cleanly.
        assert!(
            manage(&db, &f.owner, "cancel_transfer", &json!({}))
                .await
                .is_err()
        );

        // Direct org (even with 2 workspaces) cannot transfer managed workspaces.
        let direct_org = create_org(
            &db,
            "Direct Co",
            "direct",
            Some("founder@direct.example"),
            "starter",
        )
        .await;
        let _w1 = create_workspace(&db, direct_org, "Direct One", 24).await;
        let w2 = create_workspace(&db, direct_org, "Direct Two", 1).await;
        let direct_owner = create_member(
            &db,
            w2,
            "Founder",
            "founder@direct.example",
            "owner",
            true,
            "direct-owner-key",
        )
        .await;
        let _direct_admin = create_member(
            &db,
            w2,
            "Admin",
            "admin@direct.example",
            "admin",
            true,
            "direct-admin-key",
        )
        .await;
        assert!(
            manage(
                &db,
                &direct_owner,
                "transfer",
                &json!({ "email": "admin@direct.example" })
            )
            .await
            .is_err()
        );
    }

    #[sqlx::test]
    async fn blocks_bootstrap_and_sole_remaining_workspace_transfers(db: PgPool) {
        // 1. Sole remaining workspace cannot be transferred.
        let solo_org = create_org(
            &db,
            "Solo Agency",
            "agency",
            Some("solo@agency.example"),
            "agency",
        )
        .await;
        let solo_ws = create_workspace(&db, solo_org, "Only Workspace", 10).await;
        let solo_owner = create_member(
            &db,
            solo_ws,
            "Solo Owner",
            "solo@agency.example",
            "owner",
            true,
            "solo-owner-key",
        )
        .await;
        let _solo_admin = create_member(
            &db,
            solo_ws,
            "Solo Admin",
            "admin@solo.example",
            "admin",
            true,
            "solo-admin-key",
        )
        .await;
        let err = manage(
            &db,
            &solo_owner,
            "transfer",
            &json!({ "email": "admin@solo.example" }),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("sole remaining"), "{err}");

        // 2. Org's earliest (bootstrap) workspace cannot be transferred even when multiple
        //    workspaces exist.
        let f = AgencyFixture::setup(&db).await;
        let err = manage(
            &db,
            &f.bootstrap_owner,
            "transfer",
            &json!({ "email": "hq-admin@agency.example" }),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("bootstrap"), "{err}");

        // 3. Re-check at acceptance time: if the bootstrap workspace were moved elsewhere leaving
        //    only the managed workspace, accepting an already-issued offer is still blocked.
        let offer = manage(
            &db,
            &f.owner,
            "transfer",
            &json!({ "email": "admin@client.example" }),
        )
        .await
        .unwrap();
        let offer_id: Uuid = offer["id"].as_str().unwrap().parse().unwrap();

        let other_org = create_org(&db, "Parking Org", "agency", None, "agency").await;
        sqlx::query("UPDATE workspaces SET organization_id = $2 WHERE id = $1")
            .bind(f.bootstrap_ws)
            .bind(other_org)
            .execute(&db)
            .await
            .unwrap();

        let accept_err = manage(&db, &f.admin, "accept_transfer", &json!({ "id": offer_id }))
            .await
            .unwrap_err()
            .to_string();
        assert!(accept_err.contains("sole remaining"), "{accept_err}");
    }

    #[sqlx::test]
    async fn invalidates_conflicting_offers_enforces_two_party_expiry_and_concurrency(db: PgPool) {
        let f = AgencyFixture::setup(&db).await;

        // Offer 1 to admin -> superseded by Offer 2 to second_admin.
        let offer1 = manage(
            &db,
            &f.owner,
            "transfer",
            &json!({ "email": "admin@client.example" }),
        )
        .await
        .unwrap();
        let offer1_id: Uuid = offer1["id"].as_str().unwrap().parse().unwrap();

        let offer2 = manage(
            &db,
            &f.owner,
            "transfer",
            &json!({ "email": "second@client.example" }),
        )
        .await
        .unwrap();
        let offer2_id: Uuid = offer2["id"].as_str().unwrap().parse().unwrap();
        assert_ne!(offer1_id, offer2_id);

        let offer1_status: String =
            sqlx::query_scalar("SELECT status FROM workspace_transfers WHERE id = $1")
                .bind(offer1_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(offer1_status, "superseded");

        assert_eq!(
            manage(&db, &f.admin, "transfers", &json!({}))
                .await
                .unwrap(),
            json!({ "items": [] })
        );
        assert!(
            manage(
                &db,
                &f.admin,
                "accept_transfer",
                &json!({ "id": offer1_id })
            )
            .await
            .is_err()
        );

        // Two-party enforcement: neither owner, other admin, nor another workspace's admin may
        // accept offer2.
        for wrong_actor in [&f.owner, &f.admin, &f.bootstrap_admin] {
            assert!(
                manage(
                    &db,
                    wrong_actor,
                    "accept_transfer",
                    &json!({ "id": offer2_id })
                )
                .await
                .is_err()
            );
        }

        // Demoting recipient out of admin hides and blocks acceptance until restored.
        sqlx::query(
            "UPDATE workspace_members SET role = 'viewer' WHERE workspace_id = $1 AND actor_id = $2",
        )
        .bind(f.managed_ws)
        .bind(f.second_admin.id)
        .execute(&db)
        .await
        .unwrap();
        assert_eq!(
            manage(&db, &f.second_admin, "transfers", &json!({}))
                .await
                .unwrap(),
            json!({ "items": [] })
        );
        assert!(
            manage(
                &db,
                &f.second_admin,
                "accept_transfer",
                &json!({ "id": offer2_id })
            )
            .await
            .is_err()
        );
        sqlx::query(
            "UPDATE workspace_members SET role = 'admin' WHERE workspace_id = $1 AND actor_id = $2",
        )
        .bind(f.managed_ws)
        .bind(f.second_admin.id)
        .execute(&db)
        .await
        .unwrap();

        // Expiring offer2 hides it from `transfers` and persists status='expired' on accept.
        sqlx::query(
            "UPDATE workspace_transfers SET expires_at = now() - interval '1 minute' WHERE id = $1",
        )
        .bind(offer2_id)
        .execute(&db)
        .await
        .unwrap();
        assert_eq!(
            manage(&db, &f.second_admin, "transfers", &json!({}))
                .await
                .unwrap(),
            json!({ "items": [] })
        );
        let expired_err = manage(
            &db,
            &f.second_admin,
            "accept_transfer",
            &json!({ "id": offer2_id }),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(expired_err.contains("expired"), "{expired_err}");

        let offer2_status: String =
            sqlx::query_scalar("SELECT status FROM workspace_transfers WHERE id = $1")
                .bind(offer2_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(offer2_status, "expired");

        // Concurrent double-accept race: exactly one succeeds and creates one direct org.
        let offer3 = manage(
            &db,
            &f.owner,
            "transfer",
            &json!({ "email": "admin@client.example" }),
        )
        .await
        .unwrap();
        let offer3_id: Uuid = offer3["id"].as_str().unwrap().parse().unwrap();

        let input0 = json!({ "id": offer3_id });
        let input1 = json!({ "id": offer3_id });
        let (r1, r2) = tokio::join!(
            manage(&db, &f.admin, "accept_transfer", &input0),
            manage(&db, &f.admin, "accept_transfer", &input1),
        );
        assert_eq!(usize::from(r1.is_ok()) + usize::from(r2.is_ok()), 1);

        let direct_orgs: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM organizations WHERE kind = 'direct' AND owner_email = 'admin@client.example'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(direct_orgs, 1);
    }
}
