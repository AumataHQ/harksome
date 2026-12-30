//! Workspace member access control, branding, and scoped MCP agent provisioning.
//!
//! Every mutating operation runs inside a transaction serialized on the workspace's
//! `organizations` row (`FOR UPDATE`), independently re-verifying that the caller is an enabled
//! human `owner` or `admin` of the exact workspace before applying changes and writing a
//! `tenant_audit` record. No outbound email, billing, or external network I/O occurs here.

use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::Actor;

const MAX_NAME_BYTES: usize = 120;

#[derive(sqlx::FromRow)]
struct OrgContext {
    id: Uuid,
    plan: String,
    owner_email: Option<String>,
}

#[derive(sqlx::FromRow)]
struct CallerAuth {
    role: String,
    email: String,
}

#[derive(sqlx::FromRow)]
struct MemberRow {
    actor_id: Uuid,
    role: String,
    enabled: bool,
    human: bool,
    name: String,
}

pub(crate) async fn manage(db: &PgPool, a: &Actor, action: &str, input: &Value) -> Result<Value> {
    ensure!(a.human, "Workspace administrator access required");
    ensure!(input.is_object(), "Arguments must be an object");
    match action {
        "invite" => invite(db, a, input).await,
        "revoke" => revoke(db, a, input).await,
        "brand" => brand(db, a, input).await,
        "agent_create" => agent_create(db, a, input).await,
        _ => bail!("Unknown access action"),
    }
}

fn required_str<'a>(input: &'a Value, key: &str) -> Result<&'a str> {
    input
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("Missing string: {key}"))
}

fn validate_email(input: &Value) -> Result<String> {
    let raw = required_str(input, "email")?;
    crate::resend::validate_bare_email("email", raw).map_err(anyhow::Error::msg)
}

fn validate_invite_role(input: &Value) -> Result<&'static str> {
    match required_str(input, "role")? {
        "admin" => Ok("admin"),
        "operator" => Ok("operator"),
        "approver" => Ok("approver"),
        "viewer" => Ok("viewer"),
        _ => bail!("Role must be admin, operator, approver, or viewer"),
    }
}

fn validate_name(label: &str, raw: &str) -> Result<String> {
    ensure!(
        !raw.chars().any(char::is_control),
        "Invalid {label}: control characters are not allowed"
    );
    let trimmed = raw.trim();
    ensure!(
        !trimmed.is_empty() && trimmed.len() <= MAX_NAME_BYTES,
        "Invalid {label} (1–{MAX_NAME_BYTES} bytes)"
    );
    Ok(trimmed.to_owned())
}

fn optional_name(input: &Value, key: &str) -> Result<Option<String>> {
    let Some(val) = input.get(key) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let raw = val
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Expected string for {key}"))?;
    Ok(Some(validate_name(key, raw)?))
}

fn validate_hex_color(raw: &str) -> Result<String> {
    let bytes = raw.as_bytes();
    ensure!(
        bytes.len() == 7 && bytes[0] == b'#' && bytes[1..].iter().all(u8::is_ascii_hexdigit),
        "Color must be a 6-digit hex color like #1a2b3c"
    );
    Ok(raw.to_ascii_lowercase())
}

fn random_unreadable_key_hash() -> Vec<u8> {
    let mut hasher = Sha256::new();
    hasher.update(b"comet-unreadable-human-key:");
    hasher.update(Uuid::new_v4().as_bytes());
    hasher.update(Uuid::new_v4().as_bytes());
    hasher.update(Uuid::new_v4().as_bytes());
    hasher.finalize().to_vec()
}

fn generate_agent_token() -> String {
    format!("cmt_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

fn check_not_org_owner(org: &OrgContext, email: &str) -> Result<()> {
    ensure!(
        !org.owner_email
            .as_deref()
            .is_some_and(|oe| oe.eq_ignore_ascii_case(email)),
        "Cannot modify organization owner membership"
    );
    Ok(())
}

/// Lock the owning organization row and independently re-verify that `a` is an enabled human
/// `owner` or `admin` of `a.workspace_id` inside the active transaction.
async fn authorize_in_tx(t: &mut PgConnection, a: &Actor) -> Result<(OrgContext, CallerAuth)> {
    ensure!(a.human, "Workspace administrator access required");
    let org = sqlx::query_as::<_, OrgContext>(
        r#"SELECT o.id, coalesce(o.plan, 'trial') AS plan, o.owner_email
           FROM workspaces w
           JOIN organizations o ON o.id = w.organization_id
           WHERE w.id = $1
           FOR UPDATE OF o"#,
    )
    .bind(a.workspace_id)
    .fetch_optional(&mut *t)
    .await?
    .ok_or_else(|| anyhow::anyhow!("Workspace organization not found"))?;

    let caller = sqlx::query_as::<_, CallerAuth>(
        r#"SELECT m.role, m.email
           FROM actors a
           JOIN workspace_members m
             ON m.workspace_id = a.workspace_id
            AND m.actor_id = a.id
           WHERE a.id = $1
             AND a.workspace_id = $2
             AND a.human
             AND a.enabled
             AND m.role IN ('owner', 'admin')
             AND NOT EXISTS (
                 SELECT 1
                 FROM system_actors sa
                 WHERE sa.workspace_id = a.workspace_id
                   AND sa.actor_id = a.id
             )
           FOR SHARE OF a, m"#,
    )
    .bind(a.id)
    .bind(a.workspace_id)
    .fetch_optional(&mut *t)
    .await?
    .ok_or_else(|| anyhow::anyhow!("Workspace administrator access required"))?;

    Ok((org, caller))
}

async fn ensure_seat_available(t: &mut PgConnection, org: &OrgContext, email: &str) -> Result<()> {
    let already_active: bool = sqlx::query_scalar(
        r#"SELECT EXISTS(
               SELECT 1
               FROM workspace_members m
               JOIN workspaces w ON w.id = m.workspace_id
               JOIN actors a
                 ON a.workspace_id = m.workspace_id
                AND a.id = m.actor_id
               WHERE w.organization_id = $1
                 AND lower(m.email) = $2
                 AND a.human
                 AND a.enabled
           )"#,
    )
    .bind(org.id)
    .bind(email)
    .fetch_one(&mut *t)
    .await?;
    if already_active {
        return Ok(());
    }

    let active_seats: i64 = sqlx::query_scalar(
        r#"SELECT count(DISTINCT lower(m.email))
           FROM workspace_members m
           JOIN workspaces w ON w.id = m.workspace_id
           JOIN actors a
             ON a.workspace_id = m.workspace_id
            AND a.id = m.actor_id
           WHERE w.organization_id = $1
             AND a.human
             AND a.enabled"#,
    )
    .bind(org.id)
    .fetch_one(&mut *t)
    .await?;

    let (_max_workspaces, max_seats, _max_contacts) = crate::tenants::limits_for(&org.plan);
    ensure!(
        active_seats < max_seats,
        "Organization seat limit reached ({max_seats})"
    );
    Ok(())
}

async fn revoke_actor_sessions(
    t: &mut PgConnection,
    workspace_id: Uuid,
    actor_id: Uuid,
) -> Result<u64> {
    let res = sqlx::query(
        r#"UPDATE owner_sign_ins
           SET session_hash = NULL,
               redeemed_at = coalesce(redeemed_at, now())
           WHERE workspace_id = $1
             AND actor_id = $2
             AND (session_hash IS NOT NULL OR redeemed_at IS NULL)"#,
    )
    .bind(workspace_id)
    .bind(actor_id)
    .execute(&mut *t)
    .await?;
    Ok(res.rows_affected())
}

async fn audit(
    t: &mut PgConnection,
    org_id: Uuid,
    a: &Actor,
    action: &str,
    detail: Value,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO tenant_audit(organization_id, workspace_id, actor_id, action, detail) \
         VALUES($1, $2, $3, $4, $5)",
    )
    .bind(org_id)
    .bind(a.workspace_id)
    .bind(a.id)
    .bind(action)
    .bind(detail)
    .execute(&mut *t)
    .await?;
    Ok(())
}

async fn pick_new_human_actor_name(
    t: &mut PgConnection,
    workspace_id: Uuid,
    email: &str,
    explicit_name: Option<&str>,
) -> Result<String> {
    if let Some(name) = explicit_name {
        let taken: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM actors WHERE workspace_id = $1 AND name = $2)",
        )
        .bind(workspace_id)
        .bind(name)
        .fetch_one(&mut *t)
        .await?;
        ensure!(
            !taken,
            "An actor with that name already exists in this workspace"
        );
        return Ok(name.to_owned());
    }

    let email_taken: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM actors WHERE workspace_id = $1 AND name = $2)",
    )
    .bind(workspace_id)
    .bind(email)
    .fetch_one(&mut *t)
    .await?;
    if !email_taken {
        return Ok(email.to_owned());
    }

    for _ in 0..8 {
        let suffix = Uuid::new_v4().simple().to_string();
        let candidate = format!("{email} ({})", &suffix[..8]);
        let taken: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM actors WHERE workspace_id = $1 AND name = $2)",
        )
        .bind(workspace_id)
        .bind(&candidate)
        .fetch_one(&mut *t)
        .await?;
        if !taken {
            return Ok(candidate);
        }
    }
    bail!("Could not allocate a unique actor name in this workspace")
}

async fn invite(db: &PgPool, a: &Actor, input: &Value) -> Result<Value> {
    ensure!(a.human, "Workspace administrator access required");
    ensure!(input.is_object(), "Arguments must be an object");
    let email = validate_email(input)?;
    let role = validate_invite_role(input)?;
    let requested_name = optional_name(input, "name")?;

    let mut tx = db.begin().await?;
    let (org, caller) = authorize_in_tx(&mut tx, a).await?;
    ensure!(
        !caller.email.eq_ignore_ascii_case(&email),
        "Cannot invite or edit your own membership"
    );
    check_not_org_owner(&org, &email)?;
    ensure!(
        caller.role != "admin" || role != "admin",
        "Only the workspace owner can invite or promote admins"
    );

    let existing = sqlx::query_as::<_, MemberRow>(
        r#"SELECT m.actor_id, m.role, a.enabled, a.human, a.name
           FROM workspace_members m
           JOIN actors a
             ON a.workspace_id = m.workspace_id
            AND a.id = m.actor_id
           WHERE m.workspace_id = $1
             AND lower(m.email) = $2
           FOR UPDATE OF m, a"#,
    )
    .bind(a.workspace_id)
    .bind(&email)
    .fetch_optional(&mut *tx)
    .await?;

    if input["new_member_only"] == true {
        ensure!(
            existing.is_none(),
            "Member already exists. An owner must change roles."
        );
    }
    let can_write = role != "viewer";
    let (target_actor_id, reinvited, previous_role) = if let Some(member) = existing {
        ensure!(
            member.actor_id != a.id,
            "Cannot invite or edit your own membership"
        );
        ensure!(member.human, "Target membership is not a human actor");
        ensure!(
            member.role != "owner",
            "Cannot modify workspace owner membership"
        );
        ensure!(
            caller.role != "admin" || member.role != "admin",
            "Only the workspace owner can manage admins"
        );

        let reinvited = !member.enabled;
        if reinvited {
            ensure_seat_available(&mut tx, &org, &email).await?;
        }

        let next_name = match requested_name {
            Some(new_name) if new_name != member.name => {
                let taken: bool = sqlx::query_scalar(
                    "SELECT EXISTS(\
                         SELECT 1 FROM actors \
                         WHERE workspace_id = $1 AND name = $2 AND id <> $3\
                     )",
                )
                .bind(a.workspace_id)
                .bind(&new_name)
                .bind(member.actor_id)
                .fetch_one(&mut *tx)
                .await?;
                ensure!(
                    !taken,
                    "An actor with that name already exists in this workspace"
                );
                new_name
            }
            _ => member.name,
        };

        if reinvited {
            let rotated = random_unreadable_key_hash();
            let updated = sqlx::query(
                r#"UPDATE actors
                   SET enabled = true,
                       key_hash = $3,
                       name = $4,
                       can_write = $5,
                       can_publish = false,
                       send_mode = 'deny',
                       autonomy_mode = 'review'
                   WHERE workspace_id = $1
                     AND id = $2
                     AND human"#,
            )
            .bind(a.workspace_id)
            .bind(member.actor_id)
            .bind(rotated)
            .bind(&next_name)
            .bind(can_write)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            ensure!(updated == 1, "Target actor not found");
            revoke_actor_sessions(&mut tx, a.workspace_id, member.actor_id).await?;
        } else {
            let updated = sqlx::query(
                r#"UPDATE actors
                   SET name = $3,
                       can_write = $4,
                       can_publish = false,
                       send_mode = 'deny',
                       autonomy_mode = 'review'
                   WHERE workspace_id = $1
                     AND id = $2
                     AND human"#,
            )
            .bind(a.workspace_id)
            .bind(member.actor_id)
            .bind(&next_name)
            .bind(can_write)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            ensure!(updated == 1, "Target actor not found");
        }

        let updated_member = sqlx::query(
            "UPDATE workspace_members SET role = $3 WHERE workspace_id = $1 AND actor_id = $2",
        )
        .bind(a.workspace_id)
        .bind(member.actor_id)
        .bind(role)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        ensure!(updated_member == 1, "Workspace member not found");

        (member.actor_id, reinvited, Some(member.role))
    } else {
        ensure_seat_available(&mut tx, &org, &email).await?;
        let actor_name =
            pick_new_human_actor_name(&mut tx, a.workspace_id, &email, requested_name.as_deref())
                .await?;
        let key_hash = random_unreadable_key_hash();
        let actor_id: Uuid = sqlx::query_scalar(
            r#"INSERT INTO actors(
                   workspace_id,
                   name,
                   key_hash,
                   human,
                   enabled,
                   can_write,
                   can_publish,
                   send_mode,
                   autonomy_mode
               )
               VALUES($1, $2, $3, true, true, $4, false, 'deny', 'review')
               RETURNING id"#,
        )
        .bind(a.workspace_id)
        .bind(&actor_name)
        .bind(key_hash)
        .bind(can_write)
        .fetch_one(&mut *tx)
        .await?;

        sqlx::query(
            "INSERT INTO workspace_members(workspace_id, actor_id, email, role) \
             VALUES($1, $2, $3, $4)",
        )
        .bind(a.workspace_id)
        .bind(actor_id)
        .bind(&email)
        .bind(role)
        .execute(&mut *tx)
        .await?;

        (actor_id, false, None)
    };

    audit(
        &mut tx,
        org.id,
        a,
        "invite",
        json!({
            "email": email,
            "role": role,
            "target_actor_id": target_actor_id,
            "reinvited": reinvited,
            "previous_role": previous_role,
        }),
    )
    .await?;

    tx.commit().await?;
    Ok(json!({
        "actor_id": target_actor_id,
        "workspace_id": a.workspace_id,
        "email": email,
        "role": role,
        "enabled": true,
        "reinvited": reinvited,
    }))
}

async fn revoke(db: &PgPool, a: &Actor, input: &Value) -> Result<Value> {
    ensure!(a.human, "Workspace administrator access required");
    ensure!(input.is_object(), "Arguments must be an object");
    let email = validate_email(input)?;

    let mut tx = db.begin().await?;
    let (org, caller) = authorize_in_tx(&mut tx, a).await?;
    ensure!(
        !caller.email.eq_ignore_ascii_case(&email),
        "Cannot revoke your own membership"
    );
    check_not_org_owner(&org, &email)?;

    let member = sqlx::query_as::<_, MemberRow>(
        r#"SELECT m.actor_id, m.role, a.enabled, a.human, a.name
           FROM workspace_members m
           JOIN actors a
             ON a.workspace_id = m.workspace_id
            AND a.id = m.actor_id
           WHERE m.workspace_id = $1
             AND lower(m.email) = $2
           FOR UPDATE OF m, a"#,
    )
    .bind(a.workspace_id)
    .bind(&email)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| anyhow::anyhow!("Workspace member not found"))?;

    ensure!(member.actor_id != a.id, "Cannot revoke your own membership");
    ensure!(member.human, "Target membership is not a human actor");
    ensure!(member.role != "owner", "Cannot revoke workspace owner");
    ensure!(
        caller.role != "admin" || member.role != "admin",
        "Only the workspace owner can manage admins"
    );

    let rotated = random_unreadable_key_hash();
    let updated = sqlx::query(
        r#"UPDATE actors
           SET enabled = false,
               key_hash = $3
           WHERE workspace_id = $1
             AND id = $2
             AND human"#,
    )
    .bind(a.workspace_id)
    .bind(member.actor_id)
    .bind(rotated)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    ensure!(updated == 1, "Target actor not found");

    let revoked_sessions = revoke_actor_sessions(&mut tx, a.workspace_id, member.actor_id).await?;

    audit(
        &mut tx,
        org.id,
        a,
        "revoke",
        json!({
            "email": email,
            "target_actor_id": member.actor_id,
            "role": member.role,
            "was_enabled": member.enabled,
            "revoked_sessions": revoked_sessions,
        }),
    )
    .await?;

    tx.commit().await?;
    Ok(json!({
        "actor_id": member.actor_id,
        "workspace_id": a.workspace_id,
        "email": email,
        "role": member.role,
        "enabled": false,
        "revoked_sessions": revoked_sessions,
    }))
}

async fn brand(db: &PgPool, a: &Actor, input: &Value) -> Result<Value> {
    ensure!(a.human, "Workspace administrator access required");
    ensure!(input.is_object(), "Arguments must be an object");
    let display_name = validate_name("display_name", required_str(input, "display_name")?)?;
    let color = validate_hex_color(required_str(input, "color")?)?;

    let mut tx = db.begin().await?;
    let (org, _caller) = authorize_in_tx(&mut tx, a).await?;

    let updated_brand: Value = sqlx::query_scalar(
        r#"UPDATE workspaces
           SET brand = CASE
                   WHEN jsonb_typeof(brand) = 'object' THEN brand
                   ELSE '{}'::jsonb
               END || jsonb_build_object('display_name', $2::text, 'color', $3::text)
           WHERE id = $1
             AND organization_id = $4
           RETURNING brand"#,
    )
    .bind(a.workspace_id)
    .bind(&display_name)
    .bind(&color)
    .bind(org.id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| anyhow::anyhow!("Workspace not found"))?;

    audit(
        &mut tx,
        org.id,
        a,
        "brand",
        json!({
            "display_name": display_name,
            "color": color,
        }),
    )
    .await?;

    tx.commit().await?;
    Ok(json!({
        "workspace_id": a.workspace_id,
        "brand": updated_brand,
    }))
}

async fn agent_create(db: &PgPool, a: &Actor, input: &Value) -> Result<Value> {
    ensure!(a.human, "Workspace administrator access required");
    ensure!(input.is_object(), "Arguments must be an object");
    let name = validate_name("name", required_str(input, "name")?)?;

    let mut tx = db.begin().await?;
    let (org, _caller) = authorize_in_tx(&mut tx, a).await?;

    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM actors WHERE workspace_id = $1 AND name = $2)",
    )
    .bind(a.workspace_id)
    .bind(&name)
    .fetch_one(&mut *tx)
    .await?;
    ensure!(
        !exists,
        "An actor with that name already exists in this workspace"
    );

    let token = generate_agent_token();
    let key_hash = Sha256::digest(token.as_bytes()).to_vec();

    let agent_id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO actors(
               workspace_id,
               name,
               key_hash,
               human,
               enabled,
               can_write,
               can_publish,
               send_mode,
               autonomy_mode
           )
           VALUES($1, $2, $3, false, true, false, false, 'deny', 'review')
           RETURNING id"#,
    )
    .bind(a.workspace_id)
    .bind(&name)
    .bind(key_hash)
    .fetch_one(&mut *tx)
    .await?;

    audit(
        &mut tx,
        org.id,
        a,
        "agent_create",
        json!({
            "agent_id": agent_id,
            "name": name,
            "can_write": false,
            "can_publish": false,
            "send_mode": "deny",
            "autonomy_mode": "review",
        }),
    )
    .await?;

    tx.commit().await?;
    Ok(json!({
        "id": agent_id,
        "token": token,
        "name": name,
        "workspace_id": a.workspace_id,
        "enabled": true,
        "can_write": false,
        "can_publish": false,
        "send_mode": "deny",
        "autonomy_mode": "review",
    }))
}

#[cfg(test)]
#[path = "tenant_access_test.rs"]
mod tests;
