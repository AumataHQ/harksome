//! Explicit multi-workspace delegation for external agency agents.
//!
//! Owners can link an enabled non-human, non-system agent in their current workspace
//! to another workspace in the same organization where the authenticated owner email
//! holds enabled owner membership in both workspaces. Each link issues a dedicated,
//! read-only, disabled-send target bot actor with a random nonusable credential hash
//! so permissions never expand across workspace boundaries.

use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

struct AuthenticatedOwner {
    org_id: Uuid,
    workspace_id: Uuid,
    workspace_name: String,
    actor_id: Uuid,
    email: String,
}

fn parse_uuid(input: &Value, key: &str) -> Result<Uuid> {
    let raw = input
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("Missing UUID: {key}"))?
        .trim();
    ensure!(
        !raw.is_empty() && raw.len() <= 36 && !raw.contains('\0'),
        "Invalid {key}"
    );
    let parsed: Uuid = raw
        .parse()
        .map_err(|_| anyhow::anyhow!("Invalid UUID: {key}"))?;
    ensure!(!parsed.is_nil(), "Invalid UUID: {key}");
    Ok(parsed)
}

fn truncate_chars(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

/// Clearly mark linked target bot actors in the target workspace actor list.
fn format_linked_target_name(
    source_agent_name: &str,
    source_workspace_name: &str,
    suffix: Option<&str>,
) -> String {
    let agent = truncate_chars(source_agent_name.trim(), 120);
    let ws = truncate_chars(source_workspace_name.trim(), 80);
    let base = if ws.is_empty() {
        format!("{agent} (linked)")
    } else {
        format!("{agent} (linked from {ws})")
    };
    match suffix {
        Some(tag) => format!("{base} [{tag}]"),
        None => base,
    }
}

/// Generate a random 40-byte nonusable credential hash.
/// Bearer auth computes a 32-byte SHA-256 digest, so a 40-byte hash can never match
/// any bearer token while remaining unique in `actors.key_hash`.
fn nonusable_key_hash() -> Vec<u8> {
    let mut out = Vec::with_capacity(40);
    out.extend_from_slice(b"nolinked");
    out.extend_from_slice(Uuid::new_v4().as_bytes());
    out.extend_from_slice(Uuid::new_v4().as_bytes());
    out
}

async fn fence_org(t: &mut PgConnection, org_id: Uuid) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::uuid::text, 23))")
        .bind(org_id)
        .execute(&mut *t)
        .await?;
    Ok(())
}

async fn require_owner(t: &mut PgConnection, a: &crate::Actor) -> Result<AuthenticatedOwner> {
    ensure!(a.human, "Owner access required");
    let row: Option<(Uuid, String, String)> = sqlx::query_as(
        r#"SELECT w.organization_id, w.name, lower(btrim(wm.email))
           FROM actors act
           JOIN workspaces w
             ON w.id = act.workspace_id
           JOIN workspace_members wm
             ON wm.workspace_id = act.workspace_id
            AND wm.actor_id = act.id
           WHERE act.workspace_id = $1
             AND act.id = $2
             AND act.human
             AND act.enabled
             AND act.id NOT IN (SELECT actor_id FROM system_actors)
             AND wm.role = 'owner'
             AND btrim(wm.email) <> ''
             AND w.organization_id IS NOT NULL"#,
    )
    .bind(a.workspace_id)
    .bind(a.id)
    .fetch_optional(&mut *t)
    .await?;
    let Some((org_id, workspace_name, email)) = row else {
        bail!("Enabled owner access required");
    };
    Ok(AuthenticatedOwner {
        org_id,
        workspace_id: a.workspace_id,
        workspace_name,
        actor_id: a.id,
        email,
    })
}

async fn owner_has_workspace_access(
    t: &mut PgConnection,
    org_id: Uuid,
    workspace_id: Uuid,
    owner_email: &str,
) -> Result<Option<String>> {
    let ws_name: Option<String> = sqlx::query_scalar(
        r#"SELECT w.name
           FROM workspaces w
           WHERE w.id = $1
             AND w.organization_id = $2
             AND EXISTS (
                 SELECT 1
                 FROM workspace_members wm
                 JOIN actors oa
                   ON oa.workspace_id = wm.workspace_id
                  AND oa.id = wm.actor_id
                 WHERE wm.workspace_id = w.id
                   AND lower(wm.email) = lower($3)
                   AND wm.role = 'owner'
                   AND oa.human
                   AND oa.enabled
                   AND oa.id NOT IN (SELECT actor_id FROM system_actors)
             )"#,
    )
    .bind(workspace_id)
    .bind(org_id)
    .bind(owner_email)
    .fetch_optional(&mut *t)
    .await?;
    Ok(ws_name)
}

async fn audit(
    t: &mut PgConnection,
    org_id: Uuid,
    workspace_id: Uuid,
    actor_id: Uuid,
    action: &str,
    detail: Value,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO tenant_audit(organization_id, workspace_id, actor_id, action, detail) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(org_id)
    .bind(workspace_id)
    .bind(actor_id)
    .bind(action)
    .bind(detail)
    .execute(&mut *t)
    .await?;
    Ok(())
}

/// Owner-only management of cross-workspace agency agent links:
/// - `agent_link` `{agent_id, workspace_id}`
/// - `agent_unlink` `{agent_id, workspace_id}`
/// - `agent_links` `{}` -> `{items: [{agent_id, workspace_id, target_id, name, workspace}]}`
pub(crate) async fn manage(
    db: &PgPool,
    a: &crate::Actor,
    action: &str,
    input: &Value,
) -> anyhow::Result<Value> {
    ensure!(a.human, "Owner access required");
    ensure!(
        input.is_object() || (action == "agent_links" && input.is_null()),
        "Arguments must be an object"
    );
    match action {
        "agent_link" => link(db, a, input).await,
        "agent_unlink" => unlink(db, a, input).await,
        "agent_links" => links(db, a).await,
        _ => bail!("Unsupported agency agent action"),
    }
}

async fn link(db: &PgPool, a: &crate::Actor, input: &Value) -> Result<Value> {
    let agent_id = parse_uuid(input, "agent_id")?;
    let target_workspace_id = parse_uuid(input, "workspace_id")?;
    ensure!(
        target_workspace_id != a.workspace_id,
        "Cannot link an agent to its own workspace"
    );

    let mut tx = db.begin().await?;
    let initial_owner = require_owner(&mut tx, a).await?;
    fence_org(&mut tx, initial_owner.org_id).await?;
    let owner = require_owner(&mut tx, a).await?;
    ensure!(
        owner.org_id == initial_owner.org_id,
        "Organization changed; retry request"
    );

    let target_workspace_name =
        owner_has_workspace_access(&mut tx, owner.org_id, target_workspace_id, &owner.email)
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!("Target workspace unavailable or owner access required")
            })?;

    let source_agent_name: Option<String> = sqlx::query_scalar(
        r#"SELECT name
           FROM actors
           WHERE workspace_id = $1
             AND id = $2
             AND enabled
             AND NOT human
             AND id NOT IN (SELECT actor_id FROM system_actors)
           FOR UPDATE"#,
    )
    .bind(owner.workspace_id)
    .bind(agent_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(source_agent_name) = source_agent_name else {
        bail!("Source agent must be an enabled non-human, non-system agent in this workspace");
    };

    let is_target: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM agency_agent_links WHERE target_actor_id = $1)",
    )
    .bind(agent_id)
    .fetch_one(&mut *tx)
    .await?;
    ensure!(
        !is_target,
        "Linked target agents cannot be linked to another workspace"
    );

    let already_linked: bool = sqlx::query_scalar(
        "SELECT EXISTS(\
            SELECT 1 FROM agency_agent_links \
            WHERE source_actor_id = $1 \
              AND target_workspace_id = $2 \
              AND revoked_at IS NULL\
         )",
    )
    .bind(agent_id)
    .bind(target_workspace_id)
    .fetch_one(&mut *tx)
    .await?;
    ensure!(!already_linked, "Agent is already linked to this workspace");

    let base_name = format_linked_target_name(&source_agent_name, &owner.workspace_name, None);
    let base_taken: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM actors WHERE workspace_id = $1 AND name = $2)",
    )
    .bind(target_workspace_id)
    .bind(&base_name)
    .fetch_one(&mut *tx)
    .await?;
    let target_name = if base_taken {
        let mut chosen = None;
        for _ in 0..8 {
            let tag = Uuid::new_v4().simple().to_string();
            let candidate = format_linked_target_name(
                &source_agent_name,
                &owner.workspace_name,
                Some(&tag[..8]),
            );
            let taken: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM actors WHERE workspace_id = $1 AND name = $2)",
            )
            .bind(target_workspace_id)
            .bind(&candidate)
            .fetch_one(&mut *tx)
            .await?;
            if !taken {
                chosen = Some(candidate);
                break;
            }
        }
        chosen.unwrap_or_else(|| {
            let tag = Uuid::new_v4().simple().to_string();
            format_linked_target_name(&source_agent_name, &owner.workspace_name, Some(&tag))
        })
    } else {
        base_name
    };

    let target_id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO actors(
               workspace_id, name, key_hash, human, enabled,
               can_write, can_publish, send_mode, autonomy_mode
           )
           VALUES ($1, $2, $3, false, true, false, false, 'deny', 'review')
           RETURNING id"#,
    )
    .bind(target_workspace_id)
    .bind(&target_name)
    .bind(nonusable_key_hash())
    .fetch_one(&mut *tx)
    .await?;

    sqlx::query(
        r#"INSERT INTO agency_agent_links(
               organization_id, source_workspace_id, source_actor_id,
               target_workspace_id, target_actor_id, owner_email
           )
           VALUES ($1, $2, $3, $4, $5, $6)"#,
    )
    .bind(owner.org_id)
    .bind(owner.workspace_id)
    .bind(agent_id)
    .bind(target_workspace_id)
    .bind(target_id)
    .bind(&owner.email)
    .execute(&mut *tx)
    .await?;

    audit(
        &mut tx,
        owner.org_id,
        owner.workspace_id,
        owner.actor_id,
        "agent_link",
        json!({
            "source_workspace_id": owner.workspace_id,
            "agent_id": agent_id,
            "workspace_id": target_workspace_id,
            "target_id": target_id,
            "target_name": target_name,
            "owner_email": owner.email,
        }),
    )
    .await?;

    tx.commit().await?;
    Ok(json!({
        "agent_id": agent_id,
        "workspace_id": target_workspace_id,
        "target_id": target_id,
        "name": source_agent_name,
        "target_name": target_name,
        "workspace": target_workspace_name,
        "enabled": true,
        "can_write": false,
        "can_publish": false,
        "send_mode": "deny",
    }))
}

async fn unlink(db: &PgPool, a: &crate::Actor, input: &Value) -> Result<Value> {
    let agent_id = parse_uuid(input, "agent_id")?;
    let target_workspace_id = parse_uuid(input, "workspace_id")?;

    let mut tx = db.begin().await?;
    let initial_owner = require_owner(&mut tx, a).await?;
    fence_org(&mut tx, initial_owner.org_id).await?;
    let owner = require_owner(&mut tx, a).await?;
    ensure!(
        owner.org_id == initial_owner.org_id,
        "Organization changed; retry request"
    );

    let link_row: Option<(Uuid, Uuid, Uuid)> = sqlx::query_as(
        r#"SELECT id, source_workspace_id, target_actor_id
           FROM agency_agent_links
           WHERE organization_id = $1
             AND source_actor_id = $2
             AND target_workspace_id = $3
             AND revoked_at IS NULL
             AND (source_workspace_id = $4 OR target_workspace_id = $4)
           FOR UPDATE"#,
    )
    .bind(owner.org_id)
    .bind(agent_id)
    .bind(target_workspace_id)
    .bind(owner.workspace_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((link_id, source_workspace_id, target_id)) = link_row else {
        bail!("Agent link not found");
    };

    ensure!(
        owner_has_workspace_access(&mut tx, owner.org_id, source_workspace_id, &owner.email)
            .await?
            .is_some()
            && owner_has_workspace_access(
                &mut tx,
                owner.org_id,
                target_workspace_id,
                &owner.email,
            )
            .await?
            .is_some(),
        "Enabled owner access to both workspaces required"
    );

    let revoked = sqlx::query(
        "UPDATE agency_agent_links \
         SET revoked_at = now(), revoked_by_actor_id = $2 \
         WHERE id = $1 AND revoked_at IS NULL",
    )
    .bind(link_id)
    .bind(owner.actor_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    ensure!(revoked == 1, "Agent link not found");

    sqlx::query(
        "UPDATE actors \
         SET enabled = false, can_write = false, can_publish = false, \
             send_mode = 'deny', autonomy_mode = 'review' \
         WHERE workspace_id = $1 AND id = $2",
    )
    .bind(target_workspace_id)
    .bind(target_id)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "UPDATE actions \
         SET status = 'cancelled', decided_at = now() \
         WHERE workspace_id = $1 AND actor_id = $2 AND status = 'pending'",
    )
    .bind(target_workspace_id)
    .bind(target_id)
    .execute(&mut *tx)
    .await?;

    audit(
        &mut tx,
        owner.org_id,
        owner.workspace_id,
        owner.actor_id,
        "agent_unlink",
        json!({
            "source_workspace_id": source_workspace_id,
            "agent_id": agent_id,
            "workspace_id": target_workspace_id,
            "target_id": target_id,
            "owner_email": owner.email,
        }),
    )
    .await?;

    tx.commit().await?;
    Ok(json!({
        "agent_id": agent_id,
        "workspace_id": target_workspace_id,
        "target_id": target_id,
        "revoked": true,
    }))
}

async fn links(db: &PgPool, a: &crate::Actor) -> Result<Value> {
    let mut tx = db.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    let owner = require_owner(&mut tx, a).await?;
    let rows: Vec<(Uuid, Uuid, Uuid, String, String)> = sqlx::query_as(
        r#"SELECT l.source_actor_id,
                  l.target_workspace_id,
                  l.target_actor_id,
                  sa.name,
                  tw.name
           FROM agency_agent_links l
           JOIN actors sa
             ON sa.workspace_id = l.source_workspace_id
            AND sa.id = l.source_actor_id
           JOIN workspaces tw
             ON tw.id = l.target_workspace_id
           WHERE l.organization_id = $1
             AND l.source_workspace_id = $2
             AND l.revoked_at IS NULL
             AND tw.organization_id = $1
             AND EXISTS (
                 SELECT 1
                 FROM workspace_members tm
                 JOIN actors to_actor
                   ON to_actor.workspace_id = tm.workspace_id
                  AND to_actor.id = tm.actor_id
                 WHERE tm.workspace_id = tw.id
                   AND lower(tm.email) = lower($3)
                   AND tm.role = 'owner'
                   AND to_actor.human
                   AND to_actor.enabled
                   AND to_actor.id NOT IN (SELECT actor_id FROM system_actors)
             )
           ORDER BY sa.name, tw.name, l.target_workspace_id, l.source_actor_id"#,
    )
    .bind(owner.org_id)
    .bind(owner.workspace_id)
    .bind(&owner.email)
    .fetch_all(&mut *tx)
    .await?;

    tx.commit().await?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|(agent_id, workspace_id, target_id, name, workspace)| {
            json!({
                "agent_id": agent_id,
                "workspace_id": workspace_id,
                "target_id": target_id,
                "name": name,
                "workspace": workspace,
            })
        })
        .collect();
    Ok(json!({ "items": items }))
}

/// List an external agent's own workspace plus all currently valid, linked, enabled workspaces.
pub(crate) async fn list(db: &PgPool, a: &crate::Actor) -> anyhow::Result<Value> {
    ensure!(!a.human, "Agent access required");
    let mut tx = db.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;

    let own: Option<(Uuid, String, Option<Uuid>)> = sqlx::query_as(
        r#"SELECT w.id, w.name, w.organization_id
           FROM actors act
           JOIN workspaces w
             ON w.id = act.workspace_id
           WHERE act.workspace_id = $1
             AND act.id = $2
             AND act.enabled
             AND NOT act.human
             AND act.id NOT IN (SELECT actor_id FROM system_actors)
             AND NOT EXISTS (
                 SELECT 1 FROM agency_agent_links rev
                 WHERE rev.target_actor_id = act.id
                   AND rev.revoked_at IS NOT NULL
             )"#,
    )
    .bind(a.workspace_id)
    .bind(a.id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((own_id, own_name, own_org_id)) = own else {
        bail!("Enabled non-human agent required");
    };

    let mut items = vec![json!({
        "id": own_id,
        "name": own_name,
        "actor_id": a.id,
    })];

    if let Some(org_id) = own_org_id {
        let linked: Vec<(Uuid, String, Uuid)> = sqlx::query_as(
            r#"SELECT tw.id, tw.name, ta.id
               FROM agency_agent_links l
               JOIN actors ta
                 ON ta.workspace_id = l.target_workspace_id
                AND ta.id = l.target_actor_id
               JOIN workspaces tw
                 ON tw.id = l.target_workspace_id
               WHERE l.organization_id = $1
                 AND l.source_workspace_id = $2
                 AND l.source_actor_id = $3
                 AND l.revoked_at IS NULL
                 AND NOT EXISTS (
                     SELECT 1 FROM agency_agent_links prev
                     WHERE prev.target_actor_id = l.source_actor_id
                 )
                 AND ta.enabled
                 AND NOT ta.human
                 AND ta.id NOT IN (SELECT actor_id FROM system_actors)
                 AND tw.organization_id = $1
                 AND EXISTS (
                     SELECT 1
                     FROM workspace_members sm
                     JOIN actors so
                       ON so.workspace_id = sm.workspace_id
                      AND so.id = sm.actor_id
                     WHERE sm.workspace_id = l.source_workspace_id
                       AND lower(sm.email) = lower(l.owner_email)
                       AND sm.role = 'owner'
                       AND so.human
                       AND so.enabled
                       AND so.id NOT IN (SELECT actor_id FROM system_actors)
                 )
                 AND EXISTS (
                     SELECT 1
                     FROM workspace_members tm
                     JOIN actors to_actor
                       ON to_actor.workspace_id = tm.workspace_id
                      AND to_actor.id = tm.actor_id
                     WHERE tm.workspace_id = l.target_workspace_id
                       AND lower(tm.email) = lower(l.owner_email)
                       AND tm.role = 'owner'
                       AND to_actor.human
                       AND to_actor.enabled
                       AND to_actor.id NOT IN (SELECT actor_id FROM system_actors)
                 )
               ORDER BY tw.name, tw.id"#,
        )
        .bind(org_id)
        .bind(a.workspace_id)
        .bind(a.id)
        .fetch_all(&mut *tx)
        .await?;

        for (id, name, actor_id) in linked {
            items.push(json!({
                "id": id,
                "name": name,
                "actor_id": actor_id,
            }));
        }
    }

    tx.commit().await?;
    Ok(json!({ "items": items }))
}

/// Resolve the effective actor for an external agent acting in its own workspace
/// or an explicitly linked target workspace, rechecking all actor, organization,
/// revocation, and owner membership invariants on every call.
pub(crate) async fn resolve(
    db: &PgPool,
    a: &crate::Actor,
    w: Uuid,
) -> anyhow::Result<crate::Actor> {
    ensure!(!a.human, "Agent access required");
    if w == a.workspace_id {
        let own: Option<crate::Actor> = sqlx::query_as(
            r#"SELECT id, workspace_id, name, human, can_write, can_publish, send_mode, autonomy_mode
               FROM actors
               WHERE workspace_id = $1
                 AND id = $2
                 AND enabled
                 AND NOT human
                 AND id NOT IN (SELECT actor_id FROM system_actors)
                 AND NOT EXISTS (
                     SELECT 1 FROM agency_agent_links rev
                     WHERE rev.target_actor_id = actors.id
                       AND rev.revoked_at IS NOT NULL
                 )"#,
        )
        .bind(a.workspace_id)
        .bind(a.id)
        .fetch_optional(db)
        .await?;
        return own.ok_or_else(|| anyhow::anyhow!("Agent is not authorized for this workspace"));
    }

    let target: Option<crate::Actor> = sqlx::query_as(
        r#"SELECT ta.id,
                  ta.workspace_id,
                  ta.name,
                  ta.human,
                  ta.can_write,
                  ta.can_publish,
                  ta.send_mode,
                  ta.autonomy_mode
           FROM agency_agent_links l
           JOIN actors sa
             ON sa.workspace_id = l.source_workspace_id
            AND sa.id = l.source_actor_id
           JOIN actors ta
             ON ta.workspace_id = l.target_workspace_id
            AND ta.id = l.target_actor_id
           JOIN workspaces sw
             ON sw.id = l.source_workspace_id
           JOIN workspaces tw
             ON tw.id = l.target_workspace_id
           WHERE l.source_workspace_id = $1
             AND l.source_actor_id = $2
             AND l.target_workspace_id = $3
             AND l.revoked_at IS NULL
             AND sa.enabled
             AND NOT sa.human
             AND sa.id NOT IN (SELECT actor_id FROM system_actors)
             AND NOT EXISTS (
                 SELECT 1 FROM agency_agent_links prev
                 WHERE prev.target_actor_id = sa.id
             )
             AND ta.enabled
             AND NOT ta.human
             AND ta.id NOT IN (SELECT actor_id FROM system_actors)
             AND sw.organization_id IS NOT NULL
             AND tw.organization_id IS NOT NULL
             AND sw.organization_id = tw.organization_id
             AND sw.organization_id = l.organization_id
             AND EXISTS (
                 SELECT 1
                 FROM workspace_members sm
                 JOIN actors so
                   ON so.workspace_id = sm.workspace_id
                  AND so.id = sm.actor_id
                 WHERE sm.workspace_id = l.source_workspace_id
                   AND lower(sm.email) = lower(l.owner_email)
                   AND sm.role = 'owner'
                   AND so.human
                   AND so.enabled
                   AND so.id NOT IN (SELECT actor_id FROM system_actors)
             )
             AND EXISTS (
                 SELECT 1
                 FROM workspace_members tm
                 JOIN actors to_actor
                   ON to_actor.workspace_id = tm.workspace_id
                  AND to_actor.id = tm.actor_id
                 WHERE tm.workspace_id = l.target_workspace_id
                   AND lower(tm.email) = lower(l.owner_email)
                   AND tm.role = 'owner'
                   AND to_actor.human
                   AND to_actor.enabled
                   AND to_actor.id NOT IN (SELECT actor_id FROM system_actors)
             )"#,
    )
    .bind(a.workspace_id)
    .bind(a.id)
    .bind(w)
    .fetch_optional(db)
    .await?;
    target.ok_or_else(|| anyhow::anyhow!("Agent is not authorized for this workspace"))
}

#[cfg(test)]
#[path = "agency_agents_test.rs"]
mod tests;
