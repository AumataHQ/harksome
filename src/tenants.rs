//! Organization management lives outside the CRM command surface. Every
//! client selection must resolve to an enabled membership on the server.
use super::*;
use anyhow::{Context, bail, ensure};
use sqlx::PgConnection;

pub(crate) fn limits_for(plan: &str) -> (i64, i64, i64) {
    match plan {
        "internal" => (500, 5000, 5_000_000),
        "agency" => (50, 250, 250_000),
        "starter" => (1, 5, 10_000),
        _ => (3, 10, 1000),
    }
}

pub(crate) fn clean_name(input: &Value) -> Result<&str> {
    let name = input["name"].as_str().unwrap_or_default().trim();
    ensure!(
        !name.is_empty() && name.len() <= 96 && !name.chars().any(char::is_control),
        "Enter a name of up to 96 bytes"
    );
    Ok(name)
}

pub(crate) async fn bootstrap(
    db: &PgPool,
    workspace: Uuid,
    actor: Uuid,
    email: &str,
) -> Result<()> {
    let mut t = db.begin().await?;
    let org:Option<Uuid>=sqlx::query_scalar("SELECT w.organization_id FROM workspaces w JOIN actors a ON a.workspace_id=w.id WHERE w.id=$1 AND a.id=$2 AND a.human AND a.enabled FOR UPDATE OF w")
        .bind(workspace).bind(actor).fetch_one(&mut *t).await?;
    if org.is_none() {
        let id:Uuid=sqlx::query_scalar("INSERT INTO organizations(name,kind,owner_email,plan,status,trial_ends_at) VALUES('My agency','agency',$1,'internal','active',NULL) RETURNING id")
            .bind(email).fetch_one(&mut *t).await?;
        sqlx::query("UPDATE workspaces SET organization_id=$1 WHERE id=$2")
            .bind(id)
            .bind(workspace)
            .execute(&mut *t)
            .await?;
        sqlx::query("INSERT INTO workspace_members(workspace_id,actor_id,email,role) VALUES($1,$2,$3,'owner')")
            .bind(workspace).bind(actor).bind(email).execute(&mut *t).await?;
    } else {
        let valid:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM workspace_members m JOIN organizations o ON o.id=$4 WHERE m.actor_id=$1 AND m.email=$2 AND m.workspace_id=$3 AND m.role='owner' AND o.owner_email=m.email AND o.plan='internal')")
            .bind(actor).bind(email).bind(workspace).bind(org).fetch_one(&mut *t).await?;
        ensure!(
            valid,
            "Configured platform owner does not match existing workspace"
        );
    }
    t.commit().await?;
    Ok(())
}

async fn insert_workspace(
    t: &mut PgConnection,
    org: Uuid,
    email: &str,
    name: &str,
) -> Result<(Uuid, Uuid)> {
    let w: Uuid = sqlx::query_scalar(
        "INSERT INTO workspaces(name,organization_id) VALUES($1,$2) RETURNING id",
    )
    .bind(name)
    .bind(org)
    .fetch_one(&mut *t)
    .await?;
    let a:Uuid=sqlx::query_scalar("INSERT INTO actors(workspace_id,name,human,key_hash,can_write,can_publish) VALUES($1,'Workspace owner',true,$2,true,true) RETURNING id")
        .bind(w).bind(Sha256::digest(Uuid::new_v4().as_bytes()).to_vec()).fetch_one(&mut *t).await?;
    sqlx::query(
        "INSERT INTO workspace_members(workspace_id,actor_id,email,role) VALUES($1,$2,$3,'owner')",
    )
    .bind(w)
    .bind(a)
    .bind(email)
    .execute(&mut *t)
    .await?;
    sqlx::query("INSERT INTO tenant_audit(organization_id,workspace_id,actor_id,action) VALUES($1,$2,$3,'workspace.created')").bind(org).bind(w).bind(a).execute(&mut *t).await?;
    Ok((w, a))
}

// Only called in the transaction that verifies and spends the mailbox challenge.
pub(crate) async fn provision(
    t: &mut PgConnection,
    email: &str,
    name: &str,
    kind: &str,
) -> Result<(Uuid, Uuid)> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 138))")
        .bind(email)
        .execute(&mut *t)
        .await?;
    if let Some(pair)=sqlx::query_as("SELECT m.workspace_id,m.actor_id FROM workspace_members m JOIN actors a ON a.id=m.actor_id WHERE m.email=$1 AND a.enabled AND a.human ORDER BY (m.role='owner') DESC,m.created_at LIMIT 1").bind(email).fetch_optional(&mut *t).await?{
        return Ok(pair);
    }
    ensure!(
        !name.is_empty() && matches!(kind, "agency" | "direct"),
        "Membership unavailable"
    );
    let org = sqlx::query_scalar(
        "INSERT INTO organizations(name,kind,owner_email) VALUES($1,$2,$3) RETURNING id",
    )
    .bind(name)
    .bind(kind)
    .bind(email)
    .fetch_one(&mut *t)
    .await?;
    insert_workspace(t, org, email, name).await
}

#[derive(sqlx::FromRow)]
struct Membership {
    email: String,
    role: String,
    org: Uuid,
    kind: String,
    plan: String,
    active: bool,
    owner: bool,
}
impl Membership {
    fn admin(&self) -> bool {
        self.owner || self.role == "admin"
    }
}
async fn membership(db: &PgPool, a: &Actor) -> Result<Option<Membership>> {
    Ok(sqlx::query_as("SELECT m.email,m.role,o.id org,o.kind,o.plan,(o.status='active' OR (o.status='trialing' AND o.trial_ends_at>now())) IS TRUE AS active,
        (m.role='owner' AND o.owner_email=m.email) IS TRUE AS owner
        FROM workspace_members m JOIN actors a ON a.id=m.actor_id JOIN workspaces w ON w.id=m.workspace_id JOIN organizations o ON o.id=w.organization_id
        WHERE a.enabled AND a.human AND a.id=$1 AND m.workspace_id=$2")
        .bind(a.id).bind(a.workspace_id).fetch_optional(db).await?)
}
pub(crate) async fn select(db: &PgPool, a: Actor, headers: &HeaderMap) -> Result<Actor> {
    let Some(id) = headers.get("x-comet-workspace") else {
        return Ok(a);
    };
    ensure!(a.human, "Only console members may switch workspaces");
    let w: Uuid = id.to_str()?.parse()?;
    if w == a.workspace_id {
        return Ok(a);
    }
    Ok(sqlx::query_as("SELECT b.id,b.workspace_id,b.name,b.human,b.can_write,b.can_publish,b.send_mode,b.autonomy_mode
        FROM workspace_members src JOIN actors s ON s.id=src.actor_id
        JOIN workspace_members dest ON dest.email=src.email JOIN actors b ON b.id=dest.actor_id
        WHERE src.actor_id=$1 AND src.workspace_id=$2 AND dest.workspace_id=$3 AND s.enabled AND s.human AND b.enabled AND b.human")
        .bind(a.id).bind(a.workspace_id).bind(w).fetch_one(db).await?)
}

async fn create(db: &PgPool, a: &Actor, m: &Membership, input: &Value) -> Result<Value> {
    ensure!(
        m.owner && m.kind == "agency" && m.active,
        "An active agency owner is required"
    );
    let name = clean_name(input)?;
    let request: Uuid = serde_json::from_value(input["request_id"].clone())
        .context("A unique request_id is required")?;
    let mut t = db.begin().await?;
    let plan:String=sqlx::query_scalar("SELECT o.plan FROM organizations o JOIN workspaces w ON w.organization_id=o.id JOIN workspace_members m ON m.workspace_id=w.id JOIN actors a ON a.id=m.actor_id WHERE o.id=$1 AND m.actor_id=$2 AND a.enabled AND m.role='owner' AND m.email=o.owner_email AND (o.status='active' OR (o.status='trialing' AND o.trial_ends_at>now())) FOR UPDATE OF o").bind(m.org).bind(a.id).fetch_one(&mut *t).await?;
    if let Some((id,old))=sqlx::query_as::<_,(Uuid,String)>("SELECT w.id,w.name FROM provision_requests p JOIN workspaces w ON w.id=p.workspace_id WHERE actor_id=$1 AND request_id=$2 AND w.organization_id=$3").bind(a.id).bind(request).bind(m.org).fetch_optional(&mut *t).await?{
        ensure!(old==name,"Request ID already used");
        return Ok(json!({"id":id}));
    }
    let (maxw, _, _) = limits_for(&plan);
    // The owner already consumes one seat even when managing many clients.
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM workspaces WHERE organization_id=$1")
        .bind(m.org)
        .fetch_one(&mut *t)
        .await?;
    ensure!(count < maxw, "Workspace limit reached");
    let (w, _) = insert_workspace(&mut t, m.org, &m.email, name).await?;
    sqlx::query(
        "INSERT INTO provision_requests(actor_id,request_id,workspace_id) VALUES($1,$2,$3)",
    )
    .bind(a.id)
    .bind(request)
    .bind(w)
    .execute(&mut *t)
    .await?;
    t.commit().await?;
    Ok(json!({"id":w}))
}

pub(crate) async fn context(db: &PgPool, a: &Actor) -> Result<Value> {
    let Some(m) = membership(db, a).await? else {
        return Ok(Value::Null);
    };
    let workspaces = tenant_metrics::workspaces(db, &m.email).await?;
    let members: Value = if m.admin() {
        sqlx::query_scalar("SELECT coalesce(jsonb_agg(jsonb_build_object('email',m.email,'role',m.role,'enabled',a.enabled) ORDER BY m.email),'[]') FROM workspace_members m JOIN actors a ON a.id=m.actor_id WHERE m.workspace_id=$1")
            .bind(a.workspace_id).fetch_one(db).await?
    } else {
        json!([])
    };
    let mut org:Value=sqlx::query_scalar("SELECT jsonb_build_object('id',id,'name',name,'kind',kind,'plan',plan,'status',status,'trial_ends_at',trial_ends_at) FROM organizations WHERE id=$1").bind(m.org).fetch_one(db).await?;
    org["owner"] = json!(m.owner);
    let (workspaces_limit, seats, contacts) = limits_for(&m.plan);
    let (usage, billing) = if m.owner {
        (
            tenant_metrics::usage(db, m.org).await?,
            billing::manage(db, m.org, &m.email, "billing_status", &json!({})).await?,
        )
    } else {
        org = json!({"owner":false,"kind":m.kind,"name":org["name"]});
        (json!({}), json!({}))
    };
    Ok(
        json!({"current":a.workspace_id,"email":m.email,"role":m.role,"active":m.active,
        "platform_admin":m.owner && m.plan=="internal" && is_platform_actor(a),
        "workspaces":workspaces,"members":members,"organization":org,"usage":usage,"billing":billing,
        "limits":{"workspaces":workspaces_limit,"seats":seats,"contacts":contacts}}),
    )
}
fn is_platform_actor(a: &Actor) -> bool {
    env::var("COMET_LOGIN_ACTOR")
        .ok()
        .and_then(|v| v.parse().ok())
        == Some(a.id)
        && env::var("COMET_LOGIN_WORKSPACE")
            .ok()
            .and_then(|v| v.parse().ok())
            == Some(a.workspace_id)
}

pub(crate) async fn handler(
    State(db): State<PgPool>,
    Extension(a): Extension<Actor>,
    Extension(worker): Extension<crm::WorkerHealth>,
    Json(input): Json<Value>,
) -> Response {
    let action = input["action"].as_str().unwrap_or_default();
    let result = manage(&db, &a, action, &input, &worker).await;
    if action == "invite"
        && result.is_ok()
        && let Some(email) = input["email"].as_str()
    {
        login::invite(&db, email).await;
    }
    reply(result)
}
pub(crate) async fn manage(
    db: &PgPool,
    a: &Actor,
    action: &str,
    input: &Value,
    worker: &crm::WorkerHealth,
) -> Result<Value> {
    let m = membership(db, a)
        .await?
        .context("Workspace membership required")?;
    match action {
        "inbox" => tenant_metrics::inbox(db, &m.email).await,
        "create_workspace" => create(db, a, &m, input).await,
        "platform" if m.owner && m.plan == "internal" && is_platform_actor(a) => {
            let mut data = tenant_metrics::platform(db).await?;
            data["worker_healthy"] = json!(worker.snapshot().healthy);
            Ok(data)
        }
        "checkout" | "portal" if m.owner && m.plan != "internal" => {
            billing::manage(db, m.org, &m.email, action, input).await
        }
        "invite" | "brand" | "agent_create" if m.admin() && m.active => {
            tenant_access::manage(db, a, action, input).await
        }
        "revoke" if m.admin() => tenant_access::manage(db, a, action, input).await,
        "agent_link" | "agent_unlink" | "agent_links"
            if m.owner && m.kind == "agency" && (m.active || action != "agent_link") =>
        {
            agency_agents::manage(db, a, action, input).await
        }
        "sender_status" | "sender_save_domain" | "sender_verify_domain"
            if m.admin() && m.active =>
        {
            sender_setup::manage(db, a, action, input).await
        }
        "transfer" if m.owner && m.active && m.kind == "agency" => {
            transfers::manage(db, a, action, input).await
        }
        "transfers" | "accept_transfer" if m.admin() => {
            transfers::manage(db, a, action, input).await
        }
        _ => bail!("Action unavailable for this role or subscription"),
    }
}

// Legacy standalone workspaces created by the local CLI have no organization.
// Once a workspace belongs to one, human writes always require a membership.
#[cfg(test)]
async fn authorize(db: &PgPool, a: &Actor, op: &str) -> Result<bool> {
    authorize_command(db, a, op, &Value::Null).await
}

/// Returns whether full subscription access is available. Inactive agent
/// edits must also be compared with stored permissions under the write fence.
pub(crate) async fn authorize_command(db: &PgPool, a: &Actor, op: &str, v: &Value) -> Result<bool> {
    let row:Option<(Option<String>,bool)>=sqlx::query_as("SELECT m.role,
        (o.status='active' OR (o.status='trialing' AND o.trial_ends_at>now())) IS TRUE
        FROM workspaces w JOIN organizations o ON o.id=w.organization_id LEFT JOIN workspace_members m ON m.workspace_id=w.id AND m.actor_id=$2 AND EXISTS(SELECT 1 FROM actors b WHERE b.id=m.actor_id AND b.enabled)
        WHERE w.id=$1").bind(a.workspace_id).bind(a.id).fetch_optional(db).await?;
    let Some((role, active)) = row else {
        return Ok(true);
    };
    let stop = match op {
        "newsletter_cancel" | "grant_revoke" | "ai_cancel" | "intelligence_stop" => true,
        "subscription_set" => v["subscribed"] == false,
        "contact_update" => {
            v["suppressed"] == true
                && v.as_object().is_some_and(|fields| {
                    fields
                        .keys()
                        .all(|k| matches!(k.as_str(), "id" | "version" | "suppressed"))
                })
        }
        "agent_set" => {
            v["enabled"] == false
                || v["send_mode"] == "deny"
                || v["can_write"] == false
                || v["can_publish"] == false
        }
        "plan_save" | "campaign_save" => {
            v["id"].is_string()
                && v["version"].is_number()
                && matches!(v["status"].as_str(), Some("paused" | "cancelled"))
                && v.as_object().is_some_and(|o| {
                    o.keys()
                        .all(|k| matches!(k.as_str(), "id" | "version" | "status"))
                })
        }
        _ => false,
    };
    ensure!(
        active || (a.human && matches!(role.as_deref(), Some("owner" | "admin")) && stop),
        "Subscription inactive. Ask the organization owner to review billing."
    );
    if !a.human {
        return Ok(true);
    }
    let allowed = match role.as_deref() {
        Some("owner" | "admin") => true,
        Some("operator") if op == "contact_update" => {
            v.get("email").is_none() && v["suppressed"] != false
        }
        Some("operator") if matches!(op, "campaign_save" | "plan_save") => {
            v.get("id").is_none()
                && v["status"] == if op == "plan_save" { "paused" } else { "draft" }
        }
        Some("operator") => matches!(
            op,
            "contact_create"
                | "memory_add"
                | "record_save"
                | "goal_save"
                | "audience_save"
                | "plan_preview"
                | "newsletter_schedule"
                | "wake_schedule"
                | "wake_complete"
        ),
        Some("approver") => matches!(
            op,
            "approval_decide"
                | "plan_decide"
                | "newsletter_authorize"
                | "revision"
                | "edition_decide"
        ),
        _ => false,
    };
    ensure!(allowed, "This action requires a different workspace role");
    Ok(active)
}

pub(crate) async fn contacts_full(t: &mut PgConnection, w: Uuid) -> Result<bool> {
    let row:Option<(Uuid,String)>=sqlx::query_as("SELECT o.id,o.plan FROM organizations o JOIN workspaces w ON w.organization_id=o.id WHERE w.id=$1 FOR UPDATE OF o").bind(w).fetch_optional(&mut *t).await?;
    if let Some((org, plan)) = row {
        let count:i64=sqlx::query_scalar("SELECT count(*) FROM contacts c JOIN workspaces w ON w.id=c.workspace_id WHERE w.organization_id=$1").bind(org).fetch_one(&mut *t).await?;
        return Ok(count >= limits_for(&plan).2);
    }
    Ok(false)
}

#[cfg(test)]
#[path = "tenants_test.rs"]
mod tests;
