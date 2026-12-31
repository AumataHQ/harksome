use super::*;
#[path = "broadcast.rs"]
pub(crate) mod broadcast;
#[path = "campaigns.rs"]
mod campaigns;
#[path = "connections.rs"]
pub(crate) mod connections;
#[path = "delivery.rs"]
mod delivery;
#[path = "lifecycle.rs"]
mod lifecycle;
#[path = "newsletters.rs"]
mod newsletters;
#[path = "outreach.rs"]
pub(crate) mod outreach;
#[path = "records.rs"]
mod records;
#[path = "resend_events.rs"]
pub(crate) mod resend_events;
pub(crate) use delivery::issues as delivery_issues;
pub use delivery::{WorkerHealth, work};
pub fn more_tools() -> Vec<rmcp::model::Tool> {
    let mut tools = records::tools();
    tools.extend(lifecycle::tools());
    tools.extend(campaigns::grants::tools());
    tools.extend(connections::tools());
    tools.extend(broadcast::tools());
    tools.push(outreach::status_tool());
    tools
}
use anyhow::{bail, ensure};
use chrono::{DateTime, Utc};
use sqlx::{AssertSqlSafe, PgConnection, Row};

fn string<'a>(input: &'a Value, key: &str, max: usize) -> Result<&'a str> {
    let s = input[key]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Missing string: {key}"))?
        .trim();
    ensure!(
        !s.is_empty() && s.len() <= max && !s.contains('\0'),
        "Invalid {key} (1–{max} bytes)"
    );
    Ok(s)
}
fn id(input: &Value, key: &str) -> Result<Uuid> {
    Ok(string(input, key, 36)?.parse()?)
}
fn version(input: &Value) -> Result<i64> {
    input["version"]
        .as_i64()
        .filter(|n| *n > 0)
        .ok_or_else(|| anyhow::anyhow!("A current version is required"))
}
fn cursor(input: &Value, key: &str) -> Result<i64> {
    let Some(value) = input.get(key) else {
        return Ok(0);
    };
    value
        .as_i64()
        .filter(|n| *n >= 0)
        .ok_or_else(|| anyhow::anyhow!("{key} must be a non-negative integer"))
}
fn flag(input: &Value, key: &str) -> Result<bool> {
    input[key]
        .as_bool()
        .ok_or_else(|| anyhow::anyhow!("{key} must be a boolean"))
}
fn optional<'a>(input: &'a Value, key: &str, max: usize) -> Result<Option<&'a str>> {
    if input.get(key).is_none() {
        return Ok(None);
    }
    let s = input[key]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Expected text for {key}"))?
        .trim();
    ensure!(s.len() <= max && !s.contains('\0'), "Invalid {key}");
    Ok(Some(s))
}
fn email(value: &str) -> Result<String> {
    let parts: Vec<_> = value.split('@').collect();
    ensure!(
        parts.len() == 2
            && !parts[0].is_empty()
            && parts[1].contains('.')
            && !value.chars().any(char::is_whitespace),
        "Enter one email address"
    );
    Ok(value.to_lowercase())
}
/// A short per-workspace commit fence keeps the event cursor safe under concurrent writers.
/// Neither models nor provider calls run while it is held.
pub(crate) async fn fence(t: &mut PgConnection, w: Uuid) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::uuid::text, 17))")
        .bind(w)
        .execute(t)
        .await?;
    Ok(())
}
pub(crate) async fn event(
    t: &mut PgConnection,
    a: &Actor,
    kind: &str,
    c: Option<Uuid>,
    detail: Value,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO events(workspace_id,actor_id,kind,contact_id,detail) VALUES($1,$2,$3,$4,$5)",
    )
    .bind(a.workspace_id)
    .bind(a.id)
    .bind(kind)
    .bind(c)
    .bind(detail)
    .execute(t)
    .await?;
    Ok(())
}

pub async fn overview(db: &PgPool, a: &Actor) -> Result<Value> {
    ensure!(a.human, "Human access required");
    let mut t = db.begin().await?;
    tenant_scope::enter(&mut t, a.workspace_id).await?;
    let mut out: Value = sqlx::query_scalar(r#"
 SELECT jsonb_build_object('workspace',w.name,'actor',$2::text,
 'records',coalesce((SELECT jsonb_agg(to_jsonb(x)-'workspace_id') FROM (SELECT * FROM record_details WHERE workspace_id=w.id ORDER BY updated_at DESC,id LIMIT 200) x),'[]'),
 'contacts',coalesce((SELECT jsonb_agg((to_jsonb(c)-'workspace_id') || jsonb_build_object('topics',ARRAY(SELECT topic FROM subscriptions WHERE workspace_id=w.id AND contact_id=c.id AND subscribed ORDER BY topic))) FROM
 (SELECT * FROM contacts WHERE workspace_id=w.id ORDER BY updated_at DESC,id LIMIT 500) c),'[]'),
 'events',coalesce((SELECT jsonb_agg(e) FROM
 (SELECT e.id,e.kind,e.contact_id,e.created_at,e.detail,a.name AS actor FROM events e JOIN actors a ON a.id=e.actor_id WHERE e.workspace_id=w.id ORDER BY e.id DESC LIMIT 200) e),'[]'),
 'agents',coalesce((SELECT jsonb_agg(a) FROM (SELECT id,name,enabled,can_write,can_publish,send_mode,autonomy_mode FROM actors WHERE workspace_id=w.id AND NOT human AND id NOT IN (SELECT actor_id FROM system_actors) ORDER BY name) a),'[]'),
 'actions',coalesce((SELECT jsonb_agg(x) FROM (SELECT m.id,m.contact_id,(SELECT topic FROM editions e WHERE e.workspace_id=w.id AND e.id=m.edition_id) AS topic,m.subject,m.body,m.recipient,m.status,m.created_at,a.name AS agent FROM actions m JOIN actors a ON a.id=m.actor_id WHERE m.workspace_id=w.id ORDER BY (status='pending') DESC,m.created_at DESC LIMIT 300) x),'[]'),
 'goals',coalesce((SELECT jsonb_agg(x) FROM (SELECT g.id,g.actor_id,g.title,g.notes,g.status,g.version,a.name AS agent FROM goals g JOIN actors a ON a.id=g.actor_id WHERE g.workspace_id=w.id ORDER BY g.updated_at DESC LIMIT 100) x),'[]'))
 FROM workspaces w WHERE id=$1"#).bind(a.workspace_id).bind(&a.name).fetch_one(&mut *t).await?;
    out["delivery_issues"] =
        json!(delivery::issues(&mut t, a.workspace_id, None, None, 100).await?);
    Ok(out)
}

pub async fn run(
    db: &PgPool,
    actor: &Actor,
    name: &str,
    mut v: Value,
    header: Option<&str>,
) -> Result<Value> {
    if name == "linkedin_credits" {
        ensure!(actor.human, "Human authority required");
        tenants::authorize_command(db, actor, name, &v).await?;
        return crate::unipile::linkedin_credits(db, actor.workspace_id, id(&v, "sender_id")?)
            .await;
    }
    if crate::unipile::OWNER_COMMANDS.contains(&name) {
        tenants::authorize_command(db, actor, name, &v).await?;
        return crate::unipile::run_owner_command(db, actor, name, v, header).await;
    }
    ensure!(v.is_object(), "Arguments must be an object");
    let w = actor.workspace_id;
    let writing = !matches!(
        name,
        "identity"
            | "outreach_status"
            | "grant_list"
            | "linkedin_connection_list"
            | "newsletter_report"
            | "contact_search"
            | "contact_context"
            | "events_since"
            | "goal_list"
            | "wake_list"
            | "message_status"
            | "record_search"
            | "record_get"
            | "newsletter_audience"
            | "newsletter_status"
            | "plan_get"
            | "outreach_history"
            | "delivery_history"
    ) && !lifecycle::READS.contains(&name)
        && !crate::local_ai::READS.contains(&name);
    let active = !writing || tenants::authorize_command(db, actor, name, &v).await?;
    let mut tx = db.begin().await?;
    let t = &mut *tx;
    // Lock the organization before switching to the workspace role. A replay
    // at the cap can still return its result without creating another contact.
    let full = name == "contact_create" && tenants::contacts_full(t, w).await?;
    tenant_scope::enter(t, w).await?;
    if writing {
        fence(t, w).await?;
    }
    let a=sqlx::query_as::<_,Actor>("SELECT id,workspace_id,name,human,can_write,can_publish,send_mode,autonomy_mode FROM actors WHERE id=$1 AND workspace_id=$2 AND enabled")
 .bind(actor.id).bind(w).fetch_one(&mut *t).await?;
    if !writing {
        return read(t, &a, name, &v).await;
    }
    ensure!(
        a.human
            || !matches!(
                name,
                "agent_set"
                    | "grant_save"
                    | "grant_revoke"
                    | "newsletter_authorize"
                    | "linkedin_invitation_record"
                    | "approval_decide"
                    | "inbound_record"
                    | "plan_decide"
                    | "sender_save"
                    | "contact_address_set"
                    | "delegation_set"
                    | "delivery_resolve"
            ),
        "Human authority required"
    );
    ensure!(
        a.human || a.can_write || matches!(name, "message_send" | "newsletter_publish"),
        "Write access denied"
    );
    if name == "plan_preview" {
        // The real save runs, then rolls back, so a preview cannot drift from what saving would do.
        let out = campaigns::preview(t, &a, &v).await?;
        tx.rollback().await?;
        return Ok(out);
    }
    let key = if a.human {
        header.unwrap_or("").to_owned()
    } else {
        string(&v, "request_id", 128)?.to_owned()
    };
    ensure!(
        !key.trim().is_empty() && key.len() <= 128,
        "Idempotency key required"
    );
    v.as_object_mut().unwrap().remove("request_id");
    let hash = Sha256::digest(serde_json::to_vec(&(name, &v))?).to_vec();
    if let Some(prev)=sqlx::query("SELECT request_hash,result FROM commands WHERE workspace_id=$1 AND actor_id=$2 AND request_key=$3")
 .bind(w).bind(a.id).bind(&key).fetch_optional(&mut *t).await?{
 ensure!(prev.get::<Vec<u8>,_>(0)==hash,"Idempotency key belongs to a different intent");
 return Ok(prev.get(1))
 }
    if !active && name == "agent_set" {
        let prior=sqlx::query_as::<_,Actor>("SELECT id,workspace_id,name,human,can_write,can_publish,send_mode,autonomy_mode FROM actors WHERE workspace_id=$1 AND id=$2 AND NOT human AND enabled FOR UPDATE")
            .bind(w).bind(id(&v,"id")?).fetch_optional(&mut *t).await?.ok_or_else(||anyhow::anyhow!("Enabled agent required"))?;
        let (send, autonomy) = resolve_agent_modes(&v)?;
        ensure!(
            (!flag(&v, "can_write")? || prior.can_write)
                && (v["can_publish"] != true || prior.can_publish)
                && (send == "deny" || (prior.send_mode == send && prior.autonomy_mode == autonomy)),
            "Only permission reductions are allowed while inactive"
        );
    }
    ensure!(!full, "Organization contact limit reached");
    if name == "newsletter_authorize" && v["approve"] != false {
        string(&v, "content_sha256", 64)?;
        ensure!(
            outreach::resend_ready(w),
            "Newsletter delivery and feedback must be configured for this workspace"
        );
    }
    let out = write(t, &a, name, &v).await?;
    sqlx::query("INSERT INTO commands(workspace_id,actor_id,request_key,request_hash,result) VALUES ($1,$2,$3,$4,$5)")
 .bind(w).bind(a.id).bind(key).bind(hash).bind(&out).execute(&mut *t).await?;
    tx.commit().await?;
    Ok(out)
}
async fn read(t: &mut PgConnection, a: &Actor, name: &str, v: &Value) -> Result<Value> {
    if crate::local_ai::READS.contains(&name) {
        return crate::local_ai::command(t, a, name, v).await;
    }
    let w = a.workspace_id;
    let limit = v["limit"].as_i64().unwrap_or(25).clamp(1, 100);
    if lifecycle::READS.contains(&name) {
        return lifecycle::read(t, a, name, v).await;
    }
    Ok(match name {
        "outreach_status" => outreach::status(a),
        "grant_list" => return campaigns::grants::run(t, a, name, v).await,
        "linkedin_connection_list" => return connections::run(t, a, name, v).await,
        "newsletter_report" => return broadcast::run(t, a, name, v).await,
        "record_search" | "record_get" => return records::read(t, a, name, v).await,
        "newsletter_audience" | "newsletter_status" => {
            return newsletters::read(t, a, name, v).await;
        }
        "plan_get" | "outreach_history" | "delivery_history" => {
            return campaigns::read(t, a, name, v).await;
        }
        "identity" => {
            let administers: Vec<Uuid> = sqlx::query_scalar("SELECT agent_id FROM agent_delegations WHERE workspace_id=$1 AND admin_id=$2 ORDER BY agent_id")
                .bind(w).bind(a.id).fetch_all(&mut *t).await?;
            let live =
                crate::unipile::import::live_senders(t, w).await? > 0 || outreach::resend_ready(w);
            json!({"administers":administers,"agent":a.name,"id":a.id,"workspace_id":w,"can_write":a.can_write,"can_publish":a.can_publish,"send_mode":a.send_mode,"autonomy_mode":a.autonomy_mode(),"transport":if live {"restricted"} else {"simulation"},"external_delivery":live})
        }
        "contact_search" => {
            let q = optional(v, "query", 200)?.unwrap_or("");
            let contacts:Vec<Value>=sqlx::query_scalar("SELECT (to_jsonb(c)-'workspace_id'-'notes') || jsonb_build_object('email_available',NOT comet_missing_email(c.email)) FROM contacts c WHERE workspace_id=$1 AND ($2='' OR strpos(lower(name || ' ' || company || ' ' || email),lower($2))>0) AND ($3::uuid IS NULL OR id>$3) ORDER BY id LIMIT $4")
 .bind(w).bind(q).bind(v.get("after_id").map(|_|id(v,"after_id")).transpose()?).bind(limit).fetch_all(t).await?;
            json!({"contacts":contacts,"after_id":contacts.last().map(|x|&x["id"])})
        }
        "contact_context" => {
            let (contact_id, address) = match (v.get("id"), v.get("email")) {
                (Some(_), None) => (Some(id(v, "id")?), None),
                (None, Some(_)) => (None, Some(email(string(v, "email", 320)?)?)),
                _ => bail!("Provide exactly one contact id or exact email address"),
            };
            let mut context:Value=sqlx::query_scalar(r#"SELECT jsonb_build_object('contact',(to_jsonb(c)-'workspace_id') || jsonb_build_object('topics',ARRAY(SELECT topic FROM subscriptions WHERE workspace_id=$1 AND contact_id=c.id AND subscribed ORDER BY topic)),
 'records',coalesce((SELECT jsonb_agg(t) FROM (SELECT r.id,r.kind,r.title,r.stage,r.version FROM record_contacts link
 JOIN records r ON r.workspace_id=link.workspace_id AND r.id=link.record_id
 WHERE link.workspace_id=$1 AND link.contact_id=c.id ORDER BY r.updated_at DESC,r.id LIMIT $3) t),'[]'),
 'events',coalesce((SELECT jsonb_agg(x) FROM (SELECT e.id,e.created_at,e.kind,e.detail,a.name AS actor FROM events e JOIN actors a ON a.id=e.actor_id WHERE e.workspace_id=$1 AND e.contact_id=c.id ORDER BY e.id DESC LIMIT $3) x),'[]'),
 'actions',coalesce((SELECT jsonb_agg(x) FROM (SELECT id,subject,body,status,recipient,created_at FROM actions WHERE workspace_id=$1 AND contact_id=c.id ORDER BY created_at DESC LIMIT $3) x),'[]'))
 FROM contacts c WHERE c.workspace_id=$1 AND c.id=coalesce($2::uuid,(SELECT id FROM contacts WHERE workspace_id=$1 AND email=$4))"#)
 .bind(w).bind(contact_id).bind(limit.min(20)).bind(address).fetch_one(&mut *t).await?;
            let contact = id(&context["contact"], "id")?;
            context["custom_fields"] = crate::fields::context(t, w, contact).await?;
            context["email_available"] = json!(!crate::reachability::missing_email(
                context["contact"]["email"].as_str().unwrap_or_default()
            ));
            context
        }
        "events_since" => {
            let after = cursor(v, "after")?;
            let events:Vec<Value>=sqlx::query_scalar("SELECT jsonb_build_object('id',e.id,'kind',e.kind,'actor',a.name,'contact_id',e.contact_id,'detail',e.detail,'created_at',e.created_at) FROM events e JOIN actors a ON a.id=e.actor_id WHERE e.workspace_id=$1 AND e.id>$2 ORDER BY e.id LIMIT $3").bind(w).bind(after).bind(limit).fetch_all(t).await?;
            json!({"events":events,"cursor":events.last().and_then(|r|r["id"].as_i64()).unwrap_or(after)})
        }
        "message_status" => {
            sqlx::query_scalar(
                "SELECT to_jsonb(m)-'workspace_id' FROM actions m WHERE workspace_id=$1 AND id=$2",
            )
            .bind(w)
            .bind(id(v, "id")?)
            .fetch_one(t)
            .await?
        }
        "goal_list" => {
            let goals: Vec<Value> = sqlx::query_scalar("SELECT to_jsonb(g)-'workspace_id' FROM goals g WHERE workspace_id=$1 AND ($3::uuid IS NULL OR (updated_at,id)<(SELECT updated_at,id FROM goals WHERE workspace_id=$1 AND id=$3)) ORDER BY updated_at DESC,id DESC LIMIT $2")
                .bind(w).bind(limit).bind(lifecycle::optional_id(v, "before_id")?).fetch_all(t).await?;
            json!({"before_id":goals.last().map(|x|&x["id"]),"goals":goals})
        }
        "wake_list" => {
            json!({"wakeups":sqlx::query_scalar::<_,Value>("SELECT to_jsonb(q)-'workspace_id'-'lease_id' FROM wakeups q WHERE workspace_id=$1 AND actor_id=$2 AND completed_at IS NULL ORDER BY due_at LIMIT $3").bind(w).bind(a.id).bind(limit).fetch_all(t).await?})
        }
        _ => bail!("Unsupported read"),
    })
}
async fn write(t: &mut PgConnection, a: &Actor, name: &str, v: &Value) -> Result<Value> {
    if crate::local_ai::WRITES.contains(&name) {
        return crate::local_ai::command(t, a, name, v).await;
    }
    let w = a.workspace_id;
    let mut contact = None;
    let (kind, result) = match name {
        "grant_save" | "grant_revoke" => return campaigns::grants::run(t, a, name, v).await,
        "newsletter_schedule" | "newsletter_cancel" | "newsletter_authorize" => {
            return broadcast::run(t, a, name, v).await;
        }
        "linkedin_invitation_prepare" | "linkedin_invitation_record" => {
            return connections::run(t, a, name, v).await;
        }
        "record_save" => return records::write(t, a, name, v).await,
        "subscription_set" => return newsletters::subscribe(t, a, v).await,
        "newsletter_publish" => return newsletters::publish(t, a, v).await,
        "sender_save"
        | "contact_address_set"
        | "audience_save"
        | "campaign_save"
        | "plan_save"
        | "plan_decide" => return campaigns::write(t, a, name, v).await,
        "delivery_check" | "delivery_resolve" => return delivery::write(t, a, name, v).await,
        "delegation_set" => return lifecycle::delegate(t, a, v).await,
        "contact_create" => {
            let address = email(string(v, "email", 320)?)?;
            let missing = crate::reachability::missing_email(&address);
            let explicit_suppressed = v
                .get("suppressed")
                .map(|_| flag(v, "suppressed"))
                .transpose()?;
            ensure!(
                !missing || explicit_suppressed != Some(false),
                "Contacts without an email address must remain suppressed"
            );
            let suppressed = explicit_suppressed.unwrap_or(false) || missing;
            let r: Value = sqlx::query_scalar(
                "INSERT INTO contacts(workspace_id,name,email,company,notes,suppressed) VALUES ($1,$2,$3,$4,$5,$6) RETURNING to_jsonb(contacts)-'workspace_id'",
            )
            .bind(w)
            .bind(string(v, "name", 200)?)
            .bind(&address)
            .bind(optional(v, "company", 200)?.unwrap_or(""))
            .bind(optional(v, "notes", 10000)?.unwrap_or(""))
            .bind(suppressed)
            .fetch_one(&mut *t)
            .await?;
            let cid = id(&r, "id")?;
            contact = Some(cid);
            if missing {
                let unavailable_source = optional(v, "email_unavailable_source", 40)?
                    .filter(|s| !s.is_empty())
                    .unwrap_or("placeholder_domain");
                ensure!(
                    matches!(
                        unavailable_source,
                        "twenty_import" | "owner_marked" | "placeholder_domain"
                    ),
                    "Invalid email_unavailable_source"
                );
                let unavailable_reason = optional(v, "email_unavailable_reason", 500)?
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Created without an email address (placeholder @no-email.invalid)");
                let import_source = optional(v, "import_source", 120)?.filter(|s| !s.is_empty());
                let external_id = optional(v, "external_id", 128)?.filter(|s| !s.is_empty());
                let profile_id = optional(v, "source_profile_id", 256)?
                    .filter(|s| !s.is_empty())
                    .or(external_id);
                sqlx::query(
                    "INSERT INTO contact_reachability_state(workspace_id,contact_id,email_unavailable,email_unavailable_source,email_unavailable_reason,source_profile_id,placeholder_email) VALUES ($1,$2,true,$3,$4,$5,$6) ON CONFLICT (workspace_id,contact_id) DO UPDATE SET email_unavailable=true,email_unavailable_source=EXCLUDED.email_unavailable_source,email_unavailable_reason=EXCLUDED.email_unavailable_reason,source_profile_id=coalesce(contact_reachability_state.source_profile_id,EXCLUDED.source_profile_id),placeholder_email=coalesce(contact_reachability_state.placeholder_email,EXCLUDED.placeholder_email),updated_at=now()",
                )
                .bind(w)
                .bind(cid)
                .bind(unavailable_source)
                .bind(unavailable_reason)
                .bind(profile_id)
                .bind(&address)
                .execute(&mut *t)
                .await?;
                event(
                    t,
                    a,
                    "contact.email_unavailable_recorded",
                    Some(cid),
                    json!({
                        "source": import_source.unwrap_or(unavailable_source),
                        "email_unavailable_source": unavailable_source,
                        "external_id": external_id,
                        "source_profile_id": profile_id,
                        "placeholder_email": &address,
                        "suppressed": suppressed,
                    }),
                )
                .await?;
            }
            ("contact.created", r)
        }
        "contact_update" => {
            let c = id(v, "id")?;
            contact = Some(c);
            let current=sqlx::query("SELECT suppressed,email FROM contacts WHERE workspace_id=$1 AND id=$2 AND version=$3")
 .bind(w).bind(c).bind(version(v)?).fetch_one(&mut *t).await?;
            let old = current.get::<bool, _>(0);
            let blocked = if v.get("suppressed").is_some() {
                flag(v, "suppressed")?
            } else {
                old
            };
            let address = optional(v, "email", 320)?.map(email).transpose()?;
            ensure!(
                a.human || !old || blocked,
                "Only a human can remove suppression"
            );
            ensure!(
                address
                    .as_ref()
                    .is_none_or(|s| s == current.get::<&str, _>(1))
                    || a.human && !old,
                "Only owners can change an unsuppressed endpoint"
            );
            if address
                .as_ref()
                .is_some_and(|s| s != current.get::<&str, _>(1))
            {
                // Remove only active opt-ins so newsletter consent does not carry over to the new address,
                // while preserving prior explicit opt-out rows (subscribed = false) and never fabricating new ones.
                sqlx::query("DELETE FROM subscriptions WHERE workspace_id=$1 AND contact_id=$2 AND subscribed").bind(w).bind(c).execute(&mut *t).await?;
            }
            let label = optional(v, "name", 200)?;
            ensure!(label != Some(""), "Name cannot be empty");
            let r=sqlx::query_scalar::<_,Value>("UPDATE contacts SET name=coalesce($3,name),email=coalesce($4,email),company=coalesce($5,company),notes=coalesce($6,notes),suppressed=$7,version=version+1,updated_at=now() WHERE workspace_id=$1 AND id=$2 RETURNING to_jsonb(contacts)-'workspace_id'")
 .bind(w).bind(c).bind(label).bind(address).bind(optional(v,"company",200)?).bind(optional(v,"notes",10000)?).bind(blocked).fetch_one(&mut *t).await?;
            if old && !blocked {
                inbound::clear_opt_out_guard(t, w, c).await?;
            }
            cancel_pending(t, a, Some(c), None).await?;
            ("contact.updated", r)
        }
        "memory_add" => {
            let c = id(v, "contact_id")?;
            ensure_contact(t, w, c).await?;
            contact = Some(c);
            (
                "memory.added",
                json!({"text":string(v,"text",5000)?,"source":string(v,"source",500)?,"category":string(v,"category",80)?}),
            )
        }
        "inbound_record" => {
            let c = id(v, "contact_id")?;
            ensure_contact(t, w, c).await?;
            contact = Some(c);
            sqlx::query("UPDATE contacts SET version=version+1,updated_at=now() WHERE workspace_id=$1 AND id=$2").bind(w).bind(c).execute(&mut *t).await?;
            cancel_pending(t, a, Some(c), None).await?;
            (
                "message.inbound",
                json!({"body":string(v,"body",10000)?,"source":"owner simulation"}),
            )
        }
        "message_send" => {
            ensure!(a.send_mode != "deny" && !a.human, "Messaging denied");
            let c = id(v, "contact_id")?;
            contact = Some(c);
            let subject = string(v, "subject", 300)?;
            ensure!(!subject.contains(['\r', '\n']), "Invalid subject");
            let status = if a.send_mode == "allow" {
                "simulated"
            } else {
                "pending"
            };
            let r=sqlx::query_scalar::<_,Value>(r#"INSERT INTO actions(workspace_id,actor_id,contact_id,contact_version,recipient,subject,body,status)
 SELECT workspace_id,$2,id,version,email,$5,$6,$7 FROM contacts WHERE workspace_id=$1 AND id=$3 AND version=$4 AND NOT suppressed AND NOT comet_missing_email(email)
 RETURNING to_jsonb(actions)-'workspace_id'"#)
 .bind(w).bind(a.id).bind(c).bind(version(v)?).bind(subject).bind(string(v,"body",10000)?).bind(status).fetch_optional(&mut *t).await?
 .ok_or_else(||anyhow::anyhow!("Contact suppressed, unavailable or stale. Read current context."))?;
            (
                if status == "pending" {
                    "message.pending"
                } else {
                    "message.simulated"
                },
                r,
            )
        }
        "approval_decide" => {
            let approve = flag(v, "approve")?;
            let r=sqlx::query_scalar::<_,Value>(r#"UPDATE actions m SET status=CASE WHEN $3 THEN 'simulated' ELSE 'rejected' END,decided_at=now()
 FROM contacts c,actors a WHERE m.workspace_id=$1 AND m.id=$2 AND m.status='pending' AND c.id=m.contact_id AND a.id=m.actor_id
 AND c.workspace_id=$1 AND a.workspace_id=$1 AND (NOT $3 OR (a.enabled AND a.send_mode='review' AND (m.edition_id IS NULL OR (a.can_publish AND EXISTS (SELECT 1 FROM subscriptions s JOIN editions e ON s.workspace_id=e.workspace_id AND e.topic=s.topic WHERE s.workspace_id=m.workspace_id AND s.contact_id=c.id AND s.subscribed AND e.id=m.edition_id))) AND NOT c.suppressed AND NOT comet_missing_email(c.email) AND c.version=m.contact_version AND c.email=m.recipient AND m.created_at>now()-interval '24 hours'))
 RETURNING to_jsonb(m)-'workspace_id'"#).bind(w).bind(id(v,"id")?).bind(approve).fetch_one(&mut *t).await?;
            contact = Some(id(&r, "contact_id")?);
            (
                if approve {
                    "message.approved"
                } else {
                    "message.rejected"
                },
                r,
            )
        }
        "agent_set" => ("agent.permissions", set_agent(t, a, v).await?),
        "agent_admin_set" => {
            let next = lifecycle::administer(t, a, v).await?;
            ("agent.permissions", set_agent(t, a, &next).await?)
        }
        "goal_save" => {
            let status = optional(v, "status", 20)?;
            ensure!(
                matches!(status, None | Some("paused" | "active" | "closed")),
                "Invalid goal state"
            );
            let r = if v.get("id").is_some() {
                let title = optional(v, "title", 300)?;
                ensure!(title != Some(""), "Title cannot be empty");
                sqlx::query_scalar("UPDATE goals SET title=coalesce($4,title),notes=coalesce($5,notes),status=coalesce($6,status),version=version+1,updated_at=now() WHERE workspace_id=$1 AND id=$2 AND version=$3 AND (actor_id=$7 OR $8) RETURNING to_jsonb(goals)-'workspace_id'")
 .bind(w).bind(id(v,"id")?).bind(version(v)?).bind(title).bind(optional(v,"notes",10000)?).bind(status).bind(a.id).bind(a.human).fetch_one(&mut *t).await?
            } else {
                let assigned = if a.human { id(v, "actor_id")? } else { a.id };
                sqlx::query_scalar("INSERT INTO goals(workspace_id,actor_id,title,notes,status) SELECT $1,id,$3,$4,$5 FROM actors WHERE workspace_id=$1 AND id=$2 AND NOT human AND id NOT IN (SELECT actor_id FROM system_actors) RETURNING to_jsonb(goals)-'workspace_id'")
 .bind(w).bind(assigned).bind(string(v,"title",300)?).bind(optional(v,"notes",10000)?.unwrap_or("")).bind(status.unwrap_or("active")).fetch_one(&mut *t).await?
            };
            ("goal.saved", r)
        }
        "wake_schedule" => {
            let due = string(v, "due_at", 64)?.parse::<DateTime<Utc>>()?;
            contact = v
                .get("contact_id")
                .map(|_| id(v, "contact_id"))
                .transpose()?;
            if let Some(c) = contact {
                ensure_contact(t, w, c).await?
            }
            let r=sqlx::query_scalar("INSERT INTO wakeups(workspace_id,actor_id,contact_id,reason,due_at) VALUES($1,$2,$3,$4,$5) RETURNING to_jsonb(wakeups)-'workspace_id'")
 .bind(w).bind(a.id).bind(contact).bind(string(v,"reason",2000)?).bind(due).fetch_one(&mut *t).await?;
            ("wake.scheduled", r)
        }
        "wake_claim" => {
            let rows:Vec<Value>=sqlx::query_scalar(r#"UPDATE wakeups SET lease_id=gen_random_uuid(),lease_until=now()+interval '10 minutes' WHERE id IN (SELECT id FROM wakeups WHERE workspace_id=$1 AND actor_id=$2 AND completed_at IS NULL AND due_at<=now() AND (lease_until IS NULL OR lease_until<=now()) ORDER BY due_at LIMIT 10 FOR UPDATE SKIP LOCKED)
 RETURNING to_jsonb(wakeups)-'workspace_id'"#).bind(w).bind(a.id).fetch_all(&mut *t).await?;
            if rows.is_empty() {
                return Ok(json!({"wakeups":[]}));
            }
            ("wake.claimed", json!({"wakeups":rows}))
        }
        "wake_complete" => {
            let r:Value=sqlx::query_scalar("UPDATE wakeups SET completed_at=now() WHERE workspace_id=$1 AND actor_id=$2 AND id=$3 AND lease_id=$4 AND lease_until>now() AND completed_at IS NULL RETURNING to_jsonb(wakeups)-'lease_id'-'workspace_id'").bind(w).bind(a.id).bind(id(v,"id")?).bind(id(v,"lease_id")?).fetch_one(&mut *t).await?;
            ("wake.completed", r)
        }
        _ => bail!("Unsupported command"),
    };
    let detail = if kind.starts_with("message.") && kind != "message.inbound" {
        json!({"id":result["id"],"status":result["status"],"subject":result["subject"]})
    } else if kind == "wake.claimed" {
        json!({"count":result["wakeups"].as_array().map(Vec::len)})
    } else if kind.starts_with("contact.") {
        json!({"name":result["name"],"version":result["version"],"suppressed":result["suppressed"]})
    } else {
        result.clone()
    };
    event(t, a, kind, contact, detail).await?;
    Ok(result)
}
/// Resolve and validate the `(send_mode, autonomy_mode)` pair for `agent_set`.
///
/// - `review` => `send_mode = "review"`
/// - `campaign` / `autonomous` => `send_mode = "allow"`
/// - `send_mode = "deny"` keeps the previous selection dormant.
/// - Legacy `send_mode = "allow"` without `autonomy_mode` preserves `campaign` and never
///   auto-upgrades to `autonomous`.
/// - Any unknown value, bad type, or inconsistent combination fails closed.
fn resolve_agent_modes(v: &Value) -> Result<(&'static str, &'static str)> {
    let raw_send = match v.get("send_mode") {
        Some(_) => Some(string(v, "send_mode", 10)?),
        None => None,
    };
    if let Some(m) = raw_send {
        ensure!(
            matches!(m, "allow" | "review" | "deny"),
            "Unknown permission"
        );
    }
    let raw_autonomy = match v.get("autonomy_mode") {
        Some(_) => Some(string(v, "autonomy_mode", 20)?),
        None => None,
    };
    if let Some(m) = raw_autonomy {
        ensure!(
            matches!(m, "review" | "campaign" | "autonomous"),
            "Unknown autonomy_mode"
        );
    }
    match (raw_send, raw_autonomy) {
        (Some("deny"), None) | (Some("deny"), Some("review")) => Ok(("deny", "review")),
        (Some("review"), None) | (Some("review"), Some("review")) | (None, Some("review")) => {
            Ok(("review", "review"))
        }
        (Some("allow"), None) | (Some("allow"), Some("campaign")) | (None, Some("campaign")) => {
            Ok(("allow", "campaign"))
        }
        (Some("allow"), Some("autonomous")) | (None, Some("autonomous")) => {
            Ok(("allow", "autonomous"))
        }
        (None, None) => bail!("Missing string: send_mode"),
        (Some(_), Some(_)) => bail!("Inconsistent send_mode and autonomy_mode"),
        (Some(_), None) | (None, Some(_)) => bail!("Unknown permission"),
    }
}
async fn invalidate_stale_grant_plans(t: &mut PgConnection, a: &Actor, agent: Uuid) -> Result<()> {
    sqlx::query(
        r#"WITH voided AS (
 UPDATE plan_decisions d
 SET invalidated_at=now(),
     invalidated_reason=CASE
      WHEN g.revoked_at IS NOT NULL THEN 'grant revoked'
      WHEN g.expires_at<=now() THEN 'grant expired'
      WHEN g.outreach_cutoff_at IS NOT NULL AND g.outreach_cutoff_at<=now() THEN 'grant outreach cutoff'
      ELSE 'agent autonomous permission revoked'
     END
 FROM plan_details p, campaign_grants g
 WHERE d.workspace_id=$1
   AND d.grant_id IS NOT NULL
   AND d.approved
   AND d.invalidated_at IS NULL
   AND d.id=(
    SELECT x.id FROM plan_decisions x
    WHERE x.workspace_id=d.workspace_id AND x.plan_id=d.plan_id
    ORDER BY x.id DESC LIMIT 1
   )
   AND p.workspace_id=d.workspace_id
   AND p.id=d.plan_id
   AND p.actor_id=$3
   AND p.approval<>'approved'
   AND g.workspace_id=d.workspace_id
   AND g.id=d.grant_id
 RETURNING d.plan_id,d.plan_version,p.contact_id,d.grant_id,d.invalidated_reason
)
INSERT INTO events(workspace_id,actor_id,kind,contact_id,detail)
SELECT $1,$2,'plan.approval_invalidated',contact_id,
       jsonb_build_object('id',plan_id,'version',plan_version,'grant_id',grant_id,'reason',invalidated_reason)
FROM voided"#,
    )
    .bind(a.workspace_id)
    .bind(a.id)
    .bind(agent)
    .execute(t)
    .await?;
    Ok(())
}
async fn set_agent(t: &mut PgConnection, a: &Actor, v: &Value) -> Result<Value> {
    ensure!(
        v.as_object().is_some_and(|o| o.keys().all(|k| matches!(
            k.as_str(),
            "id" | "enabled" | "can_write" | "can_publish" | "send_mode" | "autonomy_mode"
        ))),
        "Unknown argument"
    );
    let w = a.workspace_id;
    let target = id(v, "id")?;
    let enabled = flag(v, "enabled")?;
    let can_write = flag(v, "can_write")?;
    let (mode, autonomy) = resolve_agent_modes(v)?;
    let publish = v
        .get("can_publish")
        .map(|_| flag(v, "can_publish"))
        .transpose()?;
    let (old_enabled, old_mode): (bool, String) = sqlx::query_as("SELECT enabled,send_mode FROM actors WHERE workspace_id=$1 AND id=$2 AND NOT human AND id NOT IN (SELECT actor_id FROM system_actors)")
        .bind(w)
        .bind(target)
        .fetch_one(&mut *t)
        .await?;
    // Materialize any live grant-backed approval that is already invalid under plan_details
    // before mutating actor permissions so raising or restoring authority can never revive it.
    invalidate_stale_grant_plans(t, a, target).await?;
    let r=sqlx::query_scalar("UPDATE actors SET enabled=$3,can_write=$4,send_mode=$5,autonomy_mode=CASE WHEN $5='deny' THEN autonomy_mode ELSE $6 END,can_publish=coalesce($7,can_publish) WHERE workspace_id=$1 AND id=$2 AND NOT human AND id NOT IN (SELECT actor_id FROM system_actors) RETURNING jsonb_build_object('id',id,'name',name,'enabled',enabled,'can_write',can_write,'can_publish',can_publish,'send_mode',send_mode,'autonomy_mode',autonomy_mode)")
 .bind(w).bind(target).bind(enabled).bind(can_write).bind(mode).bind(autonomy).bind(publish).fetch_one(&mut *t).await?;
    if publish == Some(false) {
        sqlx::query("UPDATE actions SET status='cancelled',decided_at=now() WHERE workspace_id=$1 AND actor_id=$2 AND edition_id IS NOT NULL AND status='pending'").bind(w).bind(target).execute(&mut *t).await?;
    }
    if !enabled || mode != "review" {
        cancel_pending_actions(t, a, None, Some(target)).await?;
    }
    // Plan approval authority matches plan_details (enabled and send_mode <> 'deny').
    // Checking both old and new authority preserves valid approvals across no-op or
    // non-revoking edits while ensuring restoring access never reinstates invalid ones.
    let was_allowed = old_enabled && old_mode != "deny";
    let now_allowed = enabled && mode != "deny";
    if !was_allowed || !now_allowed {
        invalidate_plans(t, a, None, Some(target)).await?;
    }
    Ok(r)
}
async fn ensure_contact(t: &mut PgConnection, w: Uuid, c: Uuid) -> Result<()> {
    sqlx::query("SELECT 1 FROM contacts WHERE workspace_id=$1 AND id=$2")
        .bind(w)
        .bind(c)
        .fetch_one(t)
        .await?;
    Ok(())
}
async fn cancel_pending_actions(
    t: &mut PgConnection,
    a: &Actor,
    c: Option<Uuid>,
    agent: Option<Uuid>,
) -> Result<()> {
    let rows=sqlx::query("UPDATE actions SET status='cancelled',decided_at=now() WHERE workspace_id=$1 AND status='pending' AND (contact_id=$2 OR actor_id=$3) RETURNING id,contact_id")
 .bind(a.workspace_id).bind(c).bind(agent).fetch_all(&mut *t).await?;
    for row in rows {
        event(
            t,
            a,
            "message.cancelled",
            Some(row.get(1)),
            json!({"id":row.get::<Uuid,_>(0)}),
        )
        .await?
    }
    Ok(())
}
async fn invalidate_plans(
    t: &mut PgConnection,
    a: &Actor,
    c: Option<Uuid>,
    agent: Option<Uuid>,
) -> Result<()> {
    let plans = sqlx::query_scalar(
        "SELECT id FROM outreach_plans WHERE workspace_id=$1 AND (contact_id=$2 OR actor_id=$3)",
    )
    .bind(a.workspace_id)
    .bind(c)
    .bind(agent)
    .fetch_all(&mut *t)
    .await?;
    let reason = if c.is_some() {
        "contact changed"
    } else {
        "agent permissions changed"
    };
    campaigns::invalidate(t, a, reason, plans).await
}
async fn cancel_pending(
    t: &mut PgConnection,
    a: &Actor,
    c: Option<Uuid>,
    agent: Option<Uuid>,
) -> Result<()> {
    cancel_pending_actions(t, a, c, agent).await?;
    invalidate_plans(t, a, c, agent).await
}
