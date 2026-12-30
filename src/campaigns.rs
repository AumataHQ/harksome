//! Campaigns, audiences, senders and one independent outreach plan per contact.
//! Nothing here delivers a message. A saved plan is a set of intentions that the delivery worker acts on once approved.
use super::*;
use chrono::NaiveTime;
use lifecycle::optional_id;

#[path = "grants.rs"]
pub(super) mod grants;

const CHANNELS: [&str; 4] = ["email", "linkedin", "whatsapp", "sms"];
/// These always stop later touches. A plan can add conditions but cannot remove these.
const REQUIRED_STOPS: [&str; 3] = ["reply", "opt_out", "suppressed"];
const EXTRA_STOPS: [&str; 2] = ["bounce", "meeting"];

pub(super) async fn read(t: &mut PgConnection, a: &Actor, name: &str, v: &Value) -> Result<Value> {
    let w = a.workspace_id;
    let limit = v["limit"].as_i64().unwrap_or(25).clamp(1, 100);
    match name {
        "plan_get" => {
            let plan = id(v, "id")?;
            let mut out = plan_value(t, w, plan).await?;
            out["owner_hold"] = json!(held(t, w, "plan", plan).await?);
            out["decisions"] = sqlx::query_scalar(r#"SELECT coalesce(jsonb_agg(x ORDER BY x.id DESC),'[]') FROM
 (SELECT d.id,d.plan_version,d.approved,d.created_at,d.invalidated_at,d.invalidated_reason,d.grant_id,d.grant_version,a.name AS actor
 FROM plan_decisions d JOIN actors a ON a.id=d.actor_id WHERE d.workspace_id=$1 AND d.plan_id=$2 ORDER BY d.id DESC LIMIT $3) x"#)
                .bind(w).bind(plan).bind(limit).fetch_one(t).await?;
            Ok(out)
        }
        "outreach_history" => {
            let table = versions(string(v, "kind", 20)?)?;
            let actor = if a.human {
                crate::console::actor_label("a")
            } else {
                "a.name".into()
            };
            let rows: Vec<Value> = sqlx::query_scalar(AssertSqlSafe(format!(
                r#"SELECT jsonb_build_object('version',h.version,'actor_id',h.actor_id,'actor',{actor},'created_at',h.created_at,'snapshot',CASE WHEN $5 THEN h.snapshot ELSE h.snapshot-'credential_ref' END)
 FROM {table} h JOIN actors a ON a.id=h.actor_id WHERE h.workspace_id=$1 AND h.id=$2 AND ($3::bigint IS NULL OR h.version<$3)
 ORDER BY h.version DESC LIMIT $4"#
            )))
            .bind(w)
            .bind(id(v, "id")?)
            .bind(v["before"].as_i64())
            .bind(limit)
            .bind(a.human)
            .fetch_all(t)
            .await?;
            ensure!(
                !rows.is_empty() || v["before"].is_i64(),
                sqlx::Error::RowNotFound
            );
            Ok(json!({"before":rows.last().map(|x|&x["version"]),"versions":rows}))
        }
        "delivery_history" => {
            let rows: Vec<Value> = sqlx::query_scalar(r#"SELECT to_jsonb(h)-'workspace_id' FROM delivery_history h WHERE workspace_id=$1 AND ($2::uuid IS NULL OR contact_id=$2)
 AND ($4::uuid IS NULL OR campaign_id=$4) AND ($5::uuid IS NULL OR plan_id=$5)
 AND ($6::uuid IS NULL OR EXISTS(SELECT 1 FROM actions x WHERE x.workspace_id=$1 AND x.id=$6 AND (h.created_at<x.created_at OR (h.created_at=x.created_at AND h.id>x.id))))
 ORDER BY created_at DESC,id LIMIT $3"#)
                .bind(w).bind(optional_id(v, "contact_id")?).bind(limit).bind(optional_id(v, "campaign_id")?).bind(optional_id(v, "plan_id")?)
                .bind(optional_id(v, "before_id")?).fetch_all(t).await?;
            Ok(json!({"before_id":rows.last().map(|x|&x["id"]),"deliveries":rows}))
        }
        _ => bail!("Unsupported campaign read"),
    }
}

pub(super) async fn write(t: &mut PgConnection, a: &Actor, name: &str, v: &Value) -> Result<Value> {
    match name {
        "sender_save" => sender(t, a, v).await,
        "contact_address_set" => address(t, a, v).await,
        "audience_save" => audience(t, a, v).await,
        "campaign_save" => campaign(t, a, v).await,
        "plan_save" => plan(t, a, v).await,
        "plan_decide" => decide(t, a, v).await,
        _ => bail!("Unsupported campaign write"),
    }
}

fn versions(kind: &str) -> Result<&'static str> {
    Ok(match kind {
        "sender" => "sender_versions",
        "audience" => "audience_versions",
        "campaign" => "campaign_versions",
        "plan" => "plan_versions",
        _ => bail!("Unknown history kind"),
    })
}
/// Append the state just saved, with its author, in the same transaction as the change.
async fn remember(t: &mut PgConnection, a: &Actor, kind: &str, state: &Value) -> Result<()> {
    sqlx::query(AssertSqlSafe(format!(
        "INSERT INTO {}(workspace_id,id,version,actor_id,snapshot,created_at) VALUES($1,$2,$3,$4,$5,clock_timestamp())",
        versions(kind)?
    )))
    .bind(a.workspace_id)
    .bind(id(state, "id")?)
    .bind(version(state)?)
    .bind(a.id)
    .bind(state)
    .execute(t)
    .await?;
    Ok(())
}
/// Void live approvals and record why. The plan_details view also detects these changes by itself;
/// this keeps an approval void even if the change is later undone.
pub(super) async fn invalidate(
    t: &mut PgConnection,
    a: &Actor,
    reason: &str,
    plans: Vec<Uuid>,
) -> Result<()> {
    sqlx::query(r#"WITH voided AS (
 UPDATE plan_decisions d SET invalidated_at=now(),invalidated_reason=$3 FROM outreach_plans p
 WHERE d.workspace_id=$1 AND d.plan_id=ANY($4) AND d.approved AND d.invalidated_at IS NULL AND p.workspace_id=d.workspace_id AND p.id=d.plan_id
 RETURNING d.plan_id,d.plan_version,p.contact_id)
 INSERT INTO events(workspace_id,actor_id,kind,contact_id,detail)
 SELECT $1,$2,'plan.approval_invalidated',contact_id,jsonb_build_object('id',plan_id,'version',plan_version,'reason',$3::text) FROM voided"#)
        .bind(a.workspace_id).bind(a.id).bind(reason).bind(plans).execute(t).await?;
    Ok(())
}

/// SQL for whether a paused row x was paused, or paused again, by an owner. It reads the append-only history,
/// so it also covers pauses saved by an earlier release. That release did not record requested_status,
/// so any owner save it made during a pause counts as one.
pub(super) fn owner_hold(table: &str) -> String {
    format!(
        "(x.status='paused' AND EXISTS(SELECT 1 FROM {table} h JOIN actors o ON o.id=h.actor_id AND o.human WHERE h.workspace_id=x.workspace_id AND h.id=x.id \
 AND coalesce(h.snapshot->>'requested_status','paused')='paused' \
 AND h.version>(SELECT coalesce(max(n.version),0) FROM {table} n WHERE n.workspace_id=x.workspace_id AND n.id=x.id AND n.snapshot->>'status'<>'paused')))"
    )
}
async fn held(t: &mut PgConnection, w: Uuid, kind: &str, target: Uuid) -> Result<bool> {
    let table = if kind == "plan" {
        "outreach_plans"
    } else {
        "campaigns"
    };
    let hold = owner_hold(versions(kind)?);
    let found: Option<bool> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {hold} FROM {table} x WHERE x.workspace_id=$1 AND x.id=$2"
    )))
    .bind(w)
    .bind(target)
    .fetch_optional(t)
    .await?;
    Ok(found == Some(true))
}
/// Leaving a pause an owner set needs an owner. Cancelling stops more, so agents can still do that.
async fn may_leave_pause(
    t: &mut PgConnection,
    a: &Actor,
    kind: &str,
    target: Uuid,
    status: Option<&str>,
) -> Result<()> {
    ensure!(
        a.human
            || !matches!(status, Some("draft" | "active"))
            || !held(t, a.workspace_id, kind, target).await?,
        "An owner paused this {kind}. Only an owner can resume it."
    );
    Ok(())
}

async fn sender(t: &mut PgConnection, a: &Actor, v: &Value) -> Result<Value> {
    let w = a.workspace_id;
    let provider = optional(v, "provider", 20)?;
    ensure!(
        matches!(provider, None | Some("simulation" | "unipile")),
        "Unknown provider"
    );
    let credential = optional(v, "credential_ref", 104)?;
    ensure!(
        credential.is_none_or(|s| s.strip_prefix("env:").is_some_and(|n| {
            n.starts_with(|c: char| c.is_ascii_uppercase())
                && n.bytes()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
        })),
        "credential_ref must name a server variable, such as env:SENDER_KEY. Never supply the secret."
    );
    let enabled = v.get("enabled").map(|_| flag(v, "enabled")).transpose()?;
    let old = if v.get("id").is_some() {
        ensure!(
            v.get("channel").is_none(),
            "A sender keeps its channel. Create another sender."
        );
        Some(sqlx::query_scalar::<_, Value>("SELECT to_jsonb(s) FROM sender_accounts s WHERE workspace_id=$1 AND id=$2 AND version=$3")
            .bind(w).bind(id(v, "id")?).bind(version(v)?).fetch_one(&mut *t).await?)
    } else {
        None
    };
    let channel = match &old {
        Some(s) => string(s, "channel", 20)?,
        None => string(v, "channel", 20)?,
    };
    ensure!(CHANNELS.contains(&channel), "Unknown channel");
    let endpoint = match optional(v, "address", 320)? {
        Some(s) if channel == "email" => Some(email(s)?),
        s => s.map(str::to_owned),
    };
    ensure!(endpoint.as_deref() != Some(""), "Address cannot be empty");
    let label = optional(v, "name", 200)?;
    ensure!(label != Some(""), "Name cannot be empty");
    let daily = v
        .get("daily_limit")
        .map(|x| x.as_i64().filter(|n| (0..=1000).contains(n)));
    ensure!(daily != Some(None), "daily_limit must be 0 to 1000");
    let daily = daily.flatten();
    let old_provider = old.as_ref().and_then(|s| s["provider"].as_str());
    let old_enabled = old.as_ref().is_some_and(|s| s["enabled"] == json!(true));
    let next_provider = provider.or(old_provider).unwrap_or("simulation");
    let live = next_provider == "unipile";
    let next_enabled = enabled.unwrap_or(if old.is_some() { old_enabled } else { !live });
    if live && next_enabled && !crate::live::enabled() {
        bail!("Live providers are disabled. Save this sender with enabled set to false.");
    }
    if let Some(prev_provider) = old_provider {
        if prev_provider == "unipile" && next_provider != "unipile" {
            bail!(
                "An existing live sender cannot be converted to simulation. Create another sender."
            );
        }
        if prev_provider != "unipile" && next_provider == "unipile" {
            bail!(
                "A simulation sender cannot be converted to a live provider. Create another sender."
            );
        }
    }
    if old.is_none() && live && next_enabled {
        bail!(
            "Live senders must be created with enabled set to false, then connected and verified before activation."
        );
    }
    if let Some(old_row) = &old
        && old_provider == Some("unipile")
    {
        let old_id = id(old_row, "id")?;
        let old_addr = old_row["address"].as_str().unwrap_or("");
        let old_cred = old_row["credential_ref"].as_str();
        let address_changed = endpoint.as_deref().is_some_and(|a| a != old_addr);
        let cred_changed = credential.is_some_and(|c| Some(c) != old_cred);
        if address_changed || cred_changed {
            let was_ever_live: bool = old_enabled
                || next_enabled
                || sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM sender_versions WHERE workspace_id=$1 AND id=$2 AND snapshot->>'provider'='unipile' AND (snapshot->>'enabled')::boolean)",
                )
                .bind(w)
                .bind(old_id)
                .fetch_one(&mut *t)
                .await?;
            let v2_bound: bool = crate::live::v2()
                && sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM unipile_accounts WHERE workspace_id=$1 AND sender_id=$2)",
                )
                .bind(w)
                .bind(old_id)
                .fetch_one(&mut *t)
                .await?;
            ensure!(
                !was_ever_live && !v2_bound,
                "Cannot change address or credential_ref on an existing live sender. Create another sender."
            );
        }
        if next_enabled {
            crate::unipile::ensure_live_sender_verified(t, w, old_id, channel, old_addr, old_cred)
                .await?;
        }
    }
    let row: Value = if let Some(old) = &old {
        sqlx::query_scalar("UPDATE sender_accounts SET name=coalesce($3,name),address=coalesce($4,address),provider=coalesce($5,provider),credential_ref=coalesce($6,credential_ref),enabled=coalesce($7,enabled),live_authorized=(provider='unipile' AND coalesce($7,enabled)),daily_limit=coalesce($8::bigint::int,daily_limit),version=version+1,updated_at=now() WHERE workspace_id=$1 AND id=$2 RETURNING to_jsonb(sender_accounts)-'workspace_id'")
            .bind(w).bind(id(old, "id")?).bind(label).bind(endpoint).bind(provider).bind(credential).bind(enabled).bind(daily).fetch_one(&mut *t).await?
    } else {
        ensure!(endpoint.is_some(), "Missing string: address");
        sqlx::query_scalar("INSERT INTO sender_accounts(workspace_id,name,channel,address,provider,credential_ref,enabled,daily_limit) VALUES($1,$2,$3,$4,$5,$6,$7,coalesce($8::bigint::int,50)) RETURNING to_jsonb(sender_accounts)-'workspace_id'")
            .bind(w).bind(string(v, "name", 200)?).bind(channel).bind(endpoint).bind(provider.unwrap_or("simulation")).bind(credential)
            .bind(enabled.unwrap_or(!live)).bind(daily).fetch_one(&mut *t).await?
    };
    // A new label or limit is harmless. A different identity is not what the owner approved.
    if old.is_some_and(|old| {
        ["address", "provider", "credential_ref", "enabled"]
            .iter()
            .any(|k| old[k] != row[k])
    }) {
        let plans = sqlx::query_scalar(
            "SELECT DISTINCT plan_id FROM plan_touches WHERE workspace_id=$1 AND sender_id=$2",
        )
        .bind(w)
        .bind(id(&row, "id")?)
        .fetch_all(&mut *t)
        .await?;
        invalidate(t, a, "sender changed", plans).await?;
    }
    remember(t, a, "sender", &row).await?;
    event(t, a, "sender.saved", None, json!({"id":row["id"],"name":row["name"],"channel":row["channel"],"enabled":row["enabled"],"daily_limit":row["daily_limit"],"version":row["version"]})).await?;
    Ok(row)
}

async fn address(t: &mut PgConnection, a: &Actor, v: &Value) -> Result<Value> {
    let w = a.workspace_id;
    let contact = id(v, "contact_id")?;
    let channel = string(v, "channel", 20)?;
    ensure!(
        channel != "email" && CHANNELS.contains(&channel),
        "Use contact_update for email, or choose linkedin, whatsapp or sms"
    );
    let endpoint = string(v, "address", 320)?;
    // The contact version moves, so everything prepared for the old endpoint becomes stale.
    let next: i64 = sqlx::query_scalar("UPDATE contacts SET version=version+1,updated_at=now() WHERE workspace_id=$1 AND id=$2 AND version=$3 RETURNING version")
        .bind(w).bind(contact).bind(version(v)?).fetch_one(&mut *t).await?;
    sqlx::query("INSERT INTO contact_addresses(workspace_id,contact_id,channel,address) VALUES($1,$2,$3,$4) ON CONFLICT(workspace_id,contact_id,channel) DO UPDATE SET address=excluded.address,updated_at=now()")
        .bind(w).bind(contact).bind(channel).bind(endpoint).execute(&mut *t).await?;
    cancel_pending(t, a, Some(contact), None).await?;
    event(
        t,
        a,
        "contact.address_changed",
        Some(contact),
        json!({"channel":channel,"version":next}),
    )
    .await?;
    Ok(json!({"contact_id":contact,"channel":channel,"address":endpoint,"version":next}))
}

async fn audience(t: &mut PgConnection, a: &Actor, v: &Value) -> Result<Value> {
    let w = a.workspace_id;
    let label = optional(v, "name", 200)?;
    ensure!(label != Some(""), "Name cannot be empty");
    let target: Uuid = if v.get("id").is_some() {
        sqlx::query_scalar("UPDATE audiences SET name=coalesce($4,name),version=version+1,updated_at=now() WHERE workspace_id=$1 AND id=$2 AND version=$3 RETURNING id")
            .bind(w).bind(id(v, "id")?).bind(version(v)?).bind(label).fetch_one(&mut *t).await?
    } else {
        sqlx::query_scalar("INSERT INTO audiences(workspace_id,name) VALUES($1,$2) RETURNING id")
            .bind(w)
            .bind(string(v, "name", 200)?)
            .fetch_one(&mut *t)
            .await?
    };
    if let Some(ids) = v.get("contact_ids") {
        let ids: Vec<Uuid> = serde_json::from_value(ids.clone())?;
        ensure!(ids.len() <= 1000, "At most 1000 contacts per audience");
        let removed: Vec<Uuid> = sqlx::query_scalar("UPDATE audience_members SET active=false WHERE workspace_id=$1 AND audience_id=$2 AND active AND contact_id<>ALL($3) RETURNING contact_id")
            .bind(w).bind(target).bind(&ids).fetch_all(&mut *t).await?;
        let kept = sqlx::query("INSERT INTO audience_members(workspace_id,audience_id,contact_id) SELECT workspace_id,$2,id FROM contacts WHERE workspace_id=$1 AND id=ANY($3) ON CONFLICT(workspace_id,audience_id,contact_id) DO UPDATE SET active=true")
            .bind(w).bind(target).bind(&ids).execute(&mut *t).await?.rows_affected();
        ensure!(kept == ids.len() as u64, "Missing or duplicate contact");
        let plans = sqlx::query_scalar("SELECT id FROM outreach_plans WHERE workspace_id=$1 AND audience_id=$2 AND contact_id=ANY($3)")
            .bind(w).bind(target).bind(&removed).fetch_all(&mut *t).await?;
        grants::revoke_removed_audience_members(t, w, target, &removed).await?;
        invalidate(t, a, "recipient removed from audience", plans).await?;
    }
    let row = audience_value(t, w, target).await?;
    remember(t, a, "audience", &row).await?;
    event(t, a, "audience.saved", None, json!({"id":target,"name":row["name"],"version":row["version"],"contacts":row["contact_ids"].as_array().map(Vec::len)})).await?;
    Ok(row)
}

pub(super) async fn audience_value(t: &mut PgConnection, w: Uuid, target: Uuid) -> Result<Value> {
    Ok(sqlx::query_scalar("SELECT (to_jsonb(x)-'workspace_id') || jsonb_build_object('contact_ids',ARRAY(SELECT contact_id FROM audience_members WHERE workspace_id=$1 AND audience_id=$2 AND active ORDER BY contact_id)) FROM audiences x WHERE workspace_id=$1 AND id=$2")
        .bind(w).bind(target).fetch_one(t).await?)
}

async fn campaign(t: &mut PgConnection, a: &Actor, v: &Value) -> Result<Value> {
    let w = a.workspace_id;
    let status = optional(v, "status", 20)?;
    ensure!(
        matches!(
            status,
            None | Some("draft" | "active" | "paused" | "completed" | "cancelled")
        ),
        "Invalid campaign state"
    );
    let label = optional(v, "name", 200)?;
    ensure!(label != Some(""), "Name cannot be empty");
    let brief = optional(v, "brief", 10000)?;
    let row: Value = if v.get("id").is_some() {
        ensure!(
            v.get("audience_id").is_none(),
            "A campaign keeps its audience. Edit the audience or create another campaign."
        );
        may_leave_pause(t, a, "campaign", id(v, "id")?, status).await?;
        ensure!(
            a.human || a.send_mode != "deny" || status != Some("active"),
            "Messaging denied"
        );
        sqlx::query_scalar("UPDATE campaigns SET name=coalesce($4,name),brief=coalesce($5,brief),status=coalesce($6,status),version=version+1,updated_at=now() WHERE workspace_id=$1 AND id=$2 AND version=$3 AND status NOT IN ('completed','cancelled') RETURNING to_jsonb(campaigns)-'workspace_id'")
            .bind(w).bind(id(v, "id")?).bind(version(v)?).bind(label).bind(brief).bind(status).fetch_one(&mut *t).await?
    } else {
        ensure!(
            a.human || a.send_mode != "deny" || status != Some("active"),
            "Messaging denied"
        );
        sqlx::query_scalar("INSERT INTO campaigns(workspace_id,audience_id,name,brief,status) SELECT workspace_id,id,$3,$4,$5 FROM audiences WHERE workspace_id=$1 AND id=$2 RETURNING to_jsonb(campaigns)-'workspace_id'")
            .bind(w).bind(id(v, "audience_id")?).bind(string(v, "name", 200)?).bind(brief.unwrap_or("")).bind(status.unwrap_or("draft")).fetch_one(&mut *t).await?
    };
    let mut state = row.clone();
    state["requested_status"] = json!(status.unwrap_or("unchanged"));
    remember(t, a, "campaign", &state).await?;
    event(
        t,
        a,
        "campaign.saved",
        None,
        json!({"id":row["id"],"name":row["name"],"status":row["status"],"version":row["version"]}),
    )
    .await?;
    Ok(row)
}

#[derive(sqlx::FromRow)]
struct Schedule {
    time_zone: String,
    window_start: Option<NaiveTime>,
    window_end: Option<NaiveTime>,
    weekdays: Vec<i16>,
    stop_on: Vec<String>,
    stop_at: Option<DateTime<Utc>>,
}
impl Schedule {
    const FIELDS: [&str; 6] = [
        "time_zone",
        "window_start",
        "window_end",
        "weekdays",
        "stop_on",
        "stop_at",
    ];
    /// Apply supplied fields. Null clears an optional one.
    async fn apply(&mut self, t: &mut PgConnection, v: &Value) -> Result<()> {
        if v.get("time_zone").is_some() {
            self.time_zone = string(v, "time_zone", 64)?.to_owned();
            let known: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_timezone_names WHERE name=$1)")
                    .bind(&self.time_zone)
                    .fetch_one(t)
                    .await?;
            ensure!(known, "Unknown IANA time zone");
        }
        for (key, slot) in [
            ("window_start", &mut self.window_start),
            ("window_end", &mut self.window_end),
        ] {
            if let Some(x) = v.get(key) {
                *slot = if x.is_null() {
                    None
                } else {
                    Some(
                        NaiveTime::parse_from_str(string(v, key, 5)?, "%H:%M")
                            .map_err(|_| anyhow::anyhow!("{key} must be HH:MM"))?,
                    )
                };
            }
        }
        ensure!(
            match (self.window_start, self.window_end) {
                (Some(a), Some(b)) => a < b,
                (None, None) => true,
                _ => false,
            },
            "Set both window_start and window_end, with the start first"
        );
        if let Some(days) = v.get("weekdays") {
            self.weekdays = serde_json::from_value(days.clone())?;
            self.weekdays.sort_unstable();
            self.weekdays.dedup();
            ensure!(
                !self.weekdays.is_empty() && self.weekdays.iter().all(|d| (1..=7).contains(d)),
                "weekdays uses 1 for Monday through 7 for Sunday"
            );
        }
        if let Some(stops) = v.get("stop_on") {
            let chosen: Vec<String> = serde_json::from_value(stops.clone())?;
            ensure!(
                chosen
                    .iter()
                    .all(|s| REQUIRED_STOPS.contains(&s.as_str())
                        || EXTRA_STOPS.contains(&s.as_str())),
                "Unknown stop condition"
            );
            self.stop_on = REQUIRED_STOPS
                .into_iter()
                .chain(
                    EXTRA_STOPS
                        .into_iter()
                        .filter(|s| chosen.iter().any(|c| c == s)),
                )
                .map(str::to_owned)
                .collect();
        }
        if let Some(x) = v.get("stop_at") {
            self.stop_at = if x.is_null() {
                None
            } else {
                Some(string(v, "stop_at", 64)?.parse()?)
            };
        }
        Ok(())
    }
}

#[derive(sqlx::FromRow)]
struct Touch {
    id: Uuid,
    channel: String,
    sender_id: Uuid,
    subject: String,
    body: String,
    due_at: DateTime<Utc>,
}
impl Touch {
    /// Existing touches keep their identity when their id is supplied. Each id can be used once.
    fn parse(v: &Value, existing: &mut Vec<Uuid>) -> Result<Self> {
        let obj = v
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("Each touch must be an object"))?;
        let touch = if v.get("id").is_some() {
            let wanted = id(v, "id")?;
            let at = existing.iter().position(|x| *x == wanted).ok_or_else(|| {
                anyhow::anyhow!("Touch {wanted} is unknown, repeated, or already delivered or being sent. Supply only remaining touches.")
            })?;
            existing.swap_remove(at)
        } else {
            Uuid::new_v4()
        };
        ensure!(
            obj.keys().all(|k| matches!(
                k.as_str(),
                "id" | "channel" | "sender_id" | "subject" | "body" | "due_at"
            )),
            "Unknown argument"
        );
        let channel = string(v, "channel", 20)?;
        ensure!(CHANNELS.contains(&channel), "Unknown channel");
        let subject = if channel == "email" {
            string(v, "subject", 300)?
        } else {
            optional(v, "subject", 300)?.unwrap_or("")
        };
        ensure!(!subject.contains(['\r', '\n']), "Invalid subject");
        Ok(Self {
            id: touch,
            channel: channel.to_owned(),
            sender_id: id(v, "sender_id")?,
            subject: subject.to_owned(),
            body: string(v, "body", 10000)?.to_owned(),
            due_at: string(v, "due_at", 64)?.parse()?,
        })
    }
}

async fn plan(t: &mut PgConnection, a: &Actor, v: &Value) -> Result<Value> {
    let w = a.workspace_id;
    let editing = v.get("id").is_some();
    let status = optional(v, "status", 20)?;
    ensure!(
        matches!(status, None | Some("active" | "paused" | "cancelled")),
        "Invalid plan state"
    );
    // Pausing or resuming leaves what was approved intact. Anything else is a content change.
    let content = !editing
        || ["contact_version", "touches"]
            .iter()
            .chain(&Schedule::FIELDS)
            .any(|k| v.get(k).is_some());
    let grant_id = optional_id(v, "grant_id")?;
    if grant_id.is_some() {
        ensure!(
            !a.human,
            "Grants authorize agents, not owners. Use plan_decide."
        );
        ensure!(content, "grant_id requires saving plan content");
        ensure!(
            status != Some("cancelled"),
            "Cannot authorize a cancelled plan under a grant"
        );
        ensure!(
            grants::autonomous_outreach_enabled(),
            "Autonomous outreach is disabled"
        );
        grants::ensure_actor_may_use_grants(t, a).await?;
    }
    let (target, audience, contact, mut schedule) = if editing {
        let target = id(v, "id")?;
        may_leave_pause(t, a, "plan", target, status).await?;
        ensure!(
            a.human || a.send_mode != "deny" || status != Some("active"),
            "Messaging denied"
        );
        let row = sqlx::query("SELECT p.* FROM outreach_plans p JOIN campaigns c ON c.workspace_id=p.workspace_id AND c.id=p.campaign_id WHERE p.workspace_id=$1 AND p.id=$2 AND p.version=$3 AND p.status IN ('active','paused','stopped') AND c.status NOT IN ('completed','cancelled')")
            .bind(w).bind(target).bind(version(v)?).fetch_one(&mut *t).await?;
        if row.get::<String, _>("status") == "stopped" && !content && status != Some("cancelled") {
            let revised: bool = row.get::<i64, _>("content_version") == row.get::<i64, _>("version")
                && sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM contacts WHERE workspace_id=$1 AND id=$2 AND version=$3 AND NOT suppressed)")
                    .bind(w)
                    .bind(row.get::<Uuid, _>("contact_id"))
                    .bind(row.get::<i64, _>("contact_version"))
                    .fetch_one(&mut *t)
                    .await?;
            ensure!(revised, "A stopped plan must be revised before resuming.");
        }
        (
            target,
            row.get::<Uuid, _>("audience_id"),
            row.get::<Uuid, _>("contact_id"),
            <Schedule as sqlx::FromRow<_>>::from_row(&row)?,
        )
    } else {
        ensure!(
            a.human || a.send_mode != "deny" || status != Some("active"),
            "Messaging denied"
        );
        let audience = sqlx::query_scalar("SELECT audience_id FROM campaigns WHERE workspace_id=$1 AND id=$2 AND status NOT IN ('completed','cancelled')")
            .bind(w).bind(id(v, "campaign_id")?).fetch_one(&mut *t).await?;
        (
            Uuid::new_v4(),
            audience,
            id(v, "contact_id")?,
            Schedule {
                time_zone: "UTC".into(),
                window_start: None,
                window_end: None,
                weekdays: (1..=7).collect(),
                stop_on: REQUIRED_STOPS.map(str::to_owned).to_vec(),
                stop_at: None,
            },
        )
    };
    if content {
        let current = v["contact_version"]
            .as_i64()
            .ok_or_else(|| anyhow::anyhow!("A current contact_version is required"))?;
        sqlx::query("SELECT 1 FROM contacts c JOIN audience_members m ON m.workspace_id=c.workspace_id AND m.contact_id=c.id WHERE c.workspace_id=$1 AND c.id=$2 AND c.version=$3 AND NOT c.suppressed AND m.audience_id=$4 AND m.active")
            .bind(w).bind(contact).bind(current).bind(audience).fetch_optional(&mut *t).await?
            .ok_or_else(|| anyhow::anyhow!("Contact suppressed, outside the audience or stale. Read current context."))?;
        schedule.apply(t, v).await?;
        if editing {
            sqlx::query("UPDATE outreach_plans SET actor_id=$3,contact_version=$4,time_zone=$5,window_start=$6,window_end=$7,weekdays=$8,stop_on=$9,stop_at=$10,status=coalesce($11,status),version=version+1,content_version=version+1,updated_at=now() WHERE workspace_id=$1 AND id=$2")
                .bind(w).bind(target).bind(a.id).bind(current).bind(schedule.time_zone).bind(schedule.window_start).bind(schedule.window_end)
                .bind(schedule.weekdays).bind(schedule.stop_on).bind(schedule.stop_at).bind(status).execute(&mut *t).await?;
        } else {
            sqlx::query("INSERT INTO outreach_plans(workspace_id,id,campaign_id,audience_id,contact_id,actor_id,contact_version,time_zone,window_start,window_end,weekdays,stop_on,stop_at,status) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14)")
                .bind(w).bind(target).bind(id(v, "campaign_id")?).bind(audience).bind(contact).bind(a.id).bind(current)
                .bind(schedule.time_zone).bind(schedule.window_start).bind(schedule.window_end).bind(schedule.weekdays).bind(schedule.stop_on).bind(schedule.stop_at)
                .bind(status.unwrap_or("active")).execute(&mut *t).await?;
        }
        touches(t, w, target, contact, v, editing).await?;
        invalidate(t, a, "content changed", vec![target]).await?;
    } else {
        ensure!(status.is_some(), "Nothing to change");
        if status == Some("active") {
            verify_plan_live_touches(t, w, target, None).await?;
            grants::recheck_on_plan_resume(t, a, target).await?;
        }
        sqlx::query("UPDATE outreach_plans SET status=$3,version=version+1,updated_at=now() WHERE workspace_id=$1 AND id=$2")
            .bind(w).bind(target).bind(status).execute(&mut *t).await?;
    }
    let mut out = plan_value(t, w, target).await?;
    let mut state = out.clone();
    // Approval and grant decision are derived from plan_decisions, not part of what this version says.
    state.as_object_mut().unwrap().remove("approval");
    state.as_object_mut().unwrap().remove("grant_id");
    state["requested_status"] = json!(status.unwrap_or("unchanged"));
    remember(t, a, "plan", &state).await?;
    if let Some(gid) = grant_id {
        let plan_version = version(&out)?;
        grants::authorize_plan(t, a, gid, target, plan_version, contact).await?;
        out = plan_value(t, w, target).await?;
        ensure!(
            out["approval"] == "approved",
            "Grant authorization failed. Refresh current context and grant state."
        );
    }
    let mut saved_detail = json!({"id":target,"campaign_id":out["campaign_id"],"status":out["status"],"version":out["version"],"approval":out["approval"],"touches":out["touches"].as_array().map(Vec::len)});
    if let Some(gid) = grant_id {
        saved_detail["grant_id"] = json!(gid);
    }
    event(t, a, "plan.saved", Some(contact), saved_detail).await?;
    Ok(out)
}

/// What plan_save would store, with each undelivered touch checked against the schedule. The caller rolls back.
pub(super) async fn preview(t: &mut PgConnection, a: &Actor, v: &Value) -> Result<Value> {
    let mut out = plan(t, a, v).await?;
    let checks: Vec<Value> = sqlx::query_scalar(r#"SELECT jsonb_build_object('local_time',to_char(l.at,'YYYY-MM-DD HH24:MI'),'warnings',CASE WHEN m.id IS NOT NULL THEN '{}' ELSE array_remove(ARRAY[
  CASE WHEN t.due_at<=now() THEN 'due in the past' END,
  CASE WHEN l.at::time<p.window_start OR l.at::time>=p.window_end THEN 'outside the sending window' END,
  CASE WHEN extract(isodow FROM l.at)::smallint<>ALL(p.weekdays) THEN 'on an excluded weekday' END,
  CASE WHEN t.due_at>p.stop_at THEN 'after stop_at' END],NULL) END)
 FROM plan_touches t JOIN outreach_plans p ON p.workspace_id=t.workspace_id AND p.id=t.plan_id CROSS JOIN LATERAL (SELECT t.due_at AT TIME ZONE p.time_zone AS at) l
 LEFT JOIN actions m ON m.workspace_id=t.workspace_id AND m.touch_id=t.id WHERE t.workspace_id=$1 AND t.plan_id=$2 ORDER BY t.due_at,t.id"#)
        .bind(a.workspace_id).bind(id(&out, "id")?).fetch_all(&mut *t).await?;
    // Generated ids would not exist after the rollback, so do not show them.
    let supplied = v["touches"].as_array();
    let mut undelivered_count = 0usize;
    for (touch, check) in out["touches"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .zip(checks)
    {
        if touch["delivery_id"].is_null() {
            undelivered_count += 1;
        }
        let kept = supplied.is_none_or(|list| list.iter().any(|x| x["id"] == touch["id"]));
        if !kept && touch["delivery_id"].is_null() {
            touch["id"] = Value::Null;
        }
        touch
            .as_object_mut()
            .unwrap()
            .extend(check.as_object().unwrap().clone());
    }
    if let Some(gid) = optional_id(v, "grant_id")? {
        let contact_id = id(&out, "contact_id")?;
        let summary =
            grants::preview_summary(t, a.workspace_id, gid, contact_id, undelivered_count).await?;
        if let Some(extra) = summary["warnings"].as_array() {
            for w in extra {
                if let Some(msg) = w.as_str() {
                    for touch in out["touches"].as_array_mut().unwrap() {
                        if touch["delivery_id"].is_null()
                            && let Some(list) = touch["warnings"].as_array_mut()
                        {
                            list.push(json!(msg));
                        }
                    }
                }
            }
        }
        out["grant"] = summary;
    }
    if v.get("id").is_none() {
        out["id"] = Value::Null;
    }
    out["saved"] = json!(false);
    Ok(out)
}

/// Replace the undelivered touches. A touch with a delivery row is part of history and stays as it was.
/// Recipients always come from the contact, so a caller cannot redirect a message.
async fn touches(
    t: &mut PgConnection,
    w: Uuid,
    plan: Uuid,
    contact: Uuid,
    v: &Value,
    editing: bool,
) -> Result<()> {
    let old = sqlx::query_as::<_, Touch>("DELETE FROM plan_touches t WHERE workspace_id=$1 AND plan_id=$2 AND NOT EXISTS(SELECT 1 FROM actions m WHERE m.workspace_id=t.workspace_id AND m.touch_id=t.id) RETURNING id,channel,sender_id,subject,body,due_at")
        .bind(w).bind(plan).fetch_all(&mut *t).await?;
    let next = if editing && v.get("touches").is_none() {
        old
    } else {
        let input = v["touches"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("touches must be a list"))?;
        ensure!(
            input.len() <= 50 && (editing || !input.is_empty()),
            "Choose between 1 and 50 touches"
        );
        let mut existing = old.iter().map(|x| x.id).collect();
        input
            .iter()
            .map(|x| Touch::parse(x, &mut existing))
            .collect::<Result<_>>()?
    };
    for x in next {
        let recipient: Option<String> = sqlx::query_scalar("SELECT CASE WHEN $3='email' THEN CASE WHEN NOT comet_missing_email(c.email) THEN c.email END ELSE (SELECT address FROM contact_addresses x WHERE x.workspace_id=c.workspace_id AND x.contact_id=c.id AND x.channel=$3) END FROM contacts c WHERE workspace_id=$1 AND id=$2")
            .bind(w).bind(contact).bind(&x.channel).fetch_one(&mut *t).await?;
        let recipient = recipient
            .ok_or_else(|| anyhow::anyhow!("This contact has no {} address", x.channel))?;
        let sender: Option<(String, String, Option<String>)> = sqlx::query_as(
            "SELECT provider,address,credential_ref FROM sender_accounts WHERE workspace_id=$1 AND id=$2 AND channel=$3 AND enabled",
        )
        .bind(w)
        .bind(x.sender_id)
        .bind(&x.channel)
        .fetch_optional(&mut *t)
        .await?;
        let Some((provider, sender_address, credential_ref)) = sender else {
            bail!("No enabled {} sender with that id", x.channel);
        };
        if provider == "unipile" {
            crate::unipile::ensure_live_route_authorized(
                t,
                w,
                x.sender_id,
                &x.channel,
                &sender_address,
                credential_ref.as_deref(),
                &recipient,
            )
            .await?;
        }
        sqlx::query("INSERT INTO plan_touches(workspace_id,id,plan_id,contact_id,channel,sender_id,recipient,subject,body,due_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)")
            .bind(w).bind(x.id).bind(plan).bind(contact).bind(&x.channel).bind(x.sender_id).bind(recipient).bind(x.subject).bind(x.body).bind(x.due_at)
            .execute(&mut *t).await?;
    }
    Ok(())
}

/// The delivery worker ends a plan. Its approval no longer matters, because an ended plan cannot be changed or sent.
pub(super) async fn finish(
    t: &mut PgConnection,
    a: &Actor,
    plan: Uuid,
    outcome: &str,
) -> Result<()> {
    let status = if outcome == "completed" {
        outcome
    } else {
        "stopped"
    };
    sqlx::query("UPDATE outreach_plans SET status=$3,version=version+1,updated_at=now() WHERE workspace_id=$1 AND id=$2")
        .bind(a.workspace_id).bind(plan).bind(status).execute(&mut *t).await?;
    let mut state = plan_value(t, a.workspace_id, plan).await?;
    state.as_object_mut().unwrap().remove("approval");
    state.as_object_mut().unwrap().remove("grant_id");
    state["requested_status"] = json!(status);
    remember(t, a, "plan", &state).await?;
    event(t, a, &format!("plan.{status}"), Some(id(&state, "contact_id")?), json!({"id":plan,"campaign_id":state["campaign_id"],"version":state["version"],"reason":outcome})).await
}

async fn plan_value(t: &mut PgConnection, w: Uuid, plan: Uuid) -> Result<Value> {
    Ok(sqlx::query_scalar(r#"SELECT (to_jsonb(p)-'workspace_id') || jsonb_build_object('touches',coalesce((SELECT jsonb_agg(x ORDER BY x.due_at,x.id) FROM
 (SELECT t.id,t.channel,t.sender_id,t.recipient,t.subject,t.body,t.due_at,m.id AS delivery_id,m.status AS delivery_status,h.reason AS hold FROM plan_touches t
 LEFT JOIN touch_holds h ON h.workspace_id=t.workspace_id AND h.touch_id=t.id
 LEFT JOIN actions m ON m.workspace_id=t.workspace_id AND m.touch_id=t.id WHERE t.workspace_id=p.workspace_id AND t.plan_id=p.id) x),'[]'))
 FROM plan_details p WHERE p.workspace_id=$1 AND p.id=$2"#)
        .bind(w).bind(plan).fetch_one(t).await?)
}

#[derive(sqlx::FromRow)]
struct LiveTouchCheck {
    sender_id: Uuid,
    channel: String,
    recipient: String,
    sender_address: String,
    credential_ref: Option<String>,
    sender_enabled: bool,
    current_recipient: Option<String>,
}

/// Verify that every undelivered `unipile` touch on `plan` is backed by an enabled, allowlisted,
/// connected, verified live sender and an exact authorized route. When `content_version` is given
/// (plan approval), also verify the live sender was already active when that plan version was
/// saved and stayed active since, preventing reinterpretation of pre-activation approvals.
async fn verify_plan_live_touches(
    t: &mut PgConnection,
    w: Uuid,
    plan: Uuid,
    content_version: Option<i64>,
) -> Result<()> {
    let touches = sqlx::query_as::<_, LiveTouchCheck>(
        r#"SELECT t.sender_id, t.channel, t.recipient,
                  s.address AS sender_address, s.credential_ref, s.enabled AS sender_enabled,
                  CASE WHEN t.channel='email' THEN c.email
                       ELSE (SELECT ca.address FROM contact_addresses ca
                             WHERE ca.workspace_id=t.workspace_id AND ca.contact_id=t.contact_id AND ca.channel=t.channel)
                  END AS current_recipient
           FROM plan_touches t
           JOIN sender_accounts s ON s.workspace_id=t.workspace_id AND s.id=t.sender_id
           JOIN contacts c ON c.workspace_id=t.workspace_id AND c.id=t.contact_id
           WHERE t.workspace_id=$1 AND t.plan_id=$2
             AND s.provider='unipile'
             AND NOT EXISTS(SELECT 1 FROM actions m WHERE m.workspace_id=t.workspace_id AND m.touch_id=t.id)"#,
    )
    .bind(w)
    .bind(plan)
    .fetch_all(&mut *t)
    .await?;
    for touch in touches {
        ensure!(touch.sender_enabled, "Live sender is disabled.");
        ensure!(
            touch.current_recipient.as_deref() == Some(touch.recipient.as_str()),
            "Contact recipient changed. Save the plan again before approval."
        );
        crate::unipile::ensure_live_route_authorized(
            t,
            w,
            touch.sender_id,
            &touch.channel,
            &touch.sender_address,
            touch.credential_ref.as_deref(),
            &touch.recipient,
        )
        .await?;
        if let Some(cv) = content_version {
            let active_since_plan: Option<bool> = sqlx::query_scalar(
                r#"SELECT coalesce(
                        (SELECT (sv.snapshot->>'enabled')::boolean
                         FROM sender_versions sv
                         WHERE sv.workspace_id=$1 AND sv.id=$2 AND sv.created_at<=pv.created_at
                         ORDER BY sv.version DESC LIMIT 1),
                        false
                    ) AND NOT EXISTS(
                        SELECT 1 FROM sender_versions sv
                        WHERE sv.workspace_id=$1 AND sv.id=$2
                          AND sv.created_at>pv.created_at
                          AND NOT (sv.snapshot->>'enabled')::boolean
                    )
                   FROM plan_versions pv
                   WHERE pv.workspace_id=$1 AND pv.id=$3 AND pv.version=$4"#,
            )
            .bind(w)
            .bind(touch.sender_id)
            .bind(plan)
            .bind(cv)
            .fetch_optional(&mut *t)
            .await?;
            ensure!(
                active_since_plan == Some(true),
                "Live sender activation changed since this plan was saved. Save the plan again before approval."
            );
        }
    }
    Ok(())
}

async fn decide(t: &mut PgConnection, a: &Actor, v: &Value) -> Result<Value> {
    let w = a.workspace_id;
    let plan = id(v, "id")?;
    let seen = version(v)?;
    let approve = flag(v, "approve")?;
    let (state, content_version): (String, i64) = sqlx::query_as("SELECT p.approval,p.content_version FROM plan_details p JOIN campaigns c ON c.workspace_id=p.workspace_id AND c.id=p.campaign_id WHERE p.workspace_id=$1 AND p.id=$2 AND p.version=$3 AND p.status IN ('active','paused') AND c.status NOT IN ('completed','cancelled')")
        .bind(w).bind(plan).bind(seen).fetch_one(&mut *t).await?;
    // An owner can withdraw an approval. A rejected plan needs a new version.
    ensure!(
        state != "rejected" && !(approve && state == "approved"),
        "This plan version is already {state}"
    );
    if approve {
        verify_plan_live_touches(t, w, plan, Some(content_version)).await?;
    }
    sqlx::query("INSERT INTO plan_decisions(workspace_id,plan_id,plan_version,actor_id,approved) VALUES($1,$2,$3,$4,$5)")
        .bind(w).bind(plan).bind(seen).bind(a.id).bind(approve).execute(&mut *t).await?;
    let out = plan_value(t, w, plan).await?;
    ensure!(
        !approve || out["approval"] == "approved",
        "The contact, audience, sender or author changed. Save the plan again before approval."
    );
    let kind = if approve {
        "plan.approved"
    } else {
        "plan.rejected"
    };
    let contact = id(&out, "contact_id")?;
    event(
        t,
        a,
        kind,
        Some(contact),
        json!({"id":plan,"campaign_id":out["campaign_id"],"version":seen}),
    )
    .await?;
    Ok(out)
}

#[cfg(test)]
#[path = "campaigns_test.rs"]
pub(super) mod tests;

#[cfg(test)]
mod live_access_tests {
    use super::*;
    use crate::live::{LivePolicy, with_test_policy};
    use crate::unipile::{WorkspaceCredentialAllowlist, with_test_allowlist};
    use tests::Desk;

    async fn drop_live_providers_constraint(db: &PgPool) {
        sqlx::query(
            "ALTER TABLE sender_accounts DROP CONSTRAINT IF EXISTS live_providers_disabled",
        )
        .execute(db)
        .await
        .unwrap();
    }

    async fn seed_verified_account(
        db: &PgPool,
        workspace_id: Uuid,
        sender_id: Uuid,
        provider_account_id: &str,
        provider_type: &str,
        status: &str,
        capabilities: Value,
    ) {
        sqlx::query(
            r#"INSERT INTO unipile_accounts(
                workspace_id, sender_id, provider_account_id, provider_type, status,
                provider_status, capabilities, last_synced_at
            ) VALUES($1,$2,$3,$4,$5,'RUNNING',$6,now())"#,
        )
        .bind(workspace_id)
        .bind(sender_id)
        .bind(provider_account_id)
        .bind(provider_type)
        .bind(status)
        .bind(capabilities)
        .execute(db)
        .await
        .unwrap();
    }

    fn policy_for(routes: Value) -> LivePolicy {
        LivePolicy::parse(Some("1"), Some("enabled"), Some(&routes.to_string())).unwrap()
    }

    fn allowlist_for(workspace_id: Uuid, aliases: &[&str]) -> WorkspaceCredentialAllowlist {
        WorkspaceCredentialAllowlist::from_json(
            &json!({ workspace_id.to_string(): aliases }).to_string(),
        )
        .unwrap()
    }

    #[sqlx::test]
    async fn live_sender_activation_immutability_and_no_simulation_conversion(db: PgPool) {
        drop_live_providers_constraint(&db).await;
        let d = Desk::new(&db).await;
        let w = d.owner.workspace_id;

        let sim = d.sender("email", "sim@example.invalid").await;
        let uni = d
            .own(
                "sender_save",
                json!({
                    "name": "Own V2 Mail",
                    "channel": "email",
                    "address": "owner@example.invalid",
                    "provider": "unipile",
                    "credential_ref": "env:UNIPILE_OWN",
                    "enabled": false
                }),
            )
            .await;
        let uni_id: Uuid = uni["id"].as_str().unwrap().parse().unwrap();

        let other_uni = d
            .own(
                "sender_save",
                json!({
                    "name": "Unlisted Mail",
                    "channel": "email",
                    "address": "unlisted@example.invalid",
                    "provider": "unipile",
                    "credential_ref": "env:UNIPILE_OWN",
                    "enabled": false
                }),
            )
            .await;
        let other_uni_id: Uuid = other_uni["id"].as_str().unwrap().parse().unwrap();

        // Even with a verified account, activation is refused when live policy is OFF.
        seed_verified_account(
            &db,
            w,
            uni_id,
            "acc_v2_own_mail",
            "GOOGLE",
            "ok",
            json!({"verified_identity": "owner@example.invalid"}),
        )
        .await;
        assert!(
            d.refused(
                &d.owner,
                "sender_save",
                json!({"id": uni_id, "version": 1, "enabled": true})
            )
            .await
            .starts_with("Live providers are disabled")
        );

        let policy = policy_for(json!([{
            "workspace_id": w,
            "sender_id": uni_id,
            "channel": "email",
            "recipient": "self-target@example.invalid"
        }]));
        let allowlist = allowlist_for(w, &["env:UNIPILE_OWN"]);

        with_test_policy(policy.clone(), async {
            // 1. Cannot create a brand-new live sender with enabled=true.
            assert!(
                d.refused(
                    &d.owner,
                    "sender_save",
                    json!({
                        "name": "New Live",
                        "channel": "email",
                        "address": "newlive@example.invalid",
                        "provider": "unipile",
                        "credential_ref": "env:UNIPILE_OWN",
                        "enabled": true
                    })
                )
                .await
                .contains("enabled set to false")
            );

            // 2. Cannot activate without COMET_UNIPILE_WORKSPACE_ALLOWLIST.
            assert!(
                d.refused(
                    &d.owner,
                    "sender_save",
                    json!({"id": uni_id, "version": 1, "enabled": true})
                )
                .await
                .contains("allowlist")
            );

            with_test_allowlist(allowlist.clone(), async {
                // 3. Cannot activate an unauthorized sender (not in COMET_UNIPILE_TEST_ROUTES).
                seed_verified_account(
                    &db,
                    w,
                    other_uni_id,
                    "acc_v2_unlisted",
                    "GOOGLE",
                    "ok",
                    json!({"verified_identity": "unlisted@example.invalid"}),
                )
                .await;
                assert!(
                    d.refused(
                        &d.owner,
                        "sender_save",
                        json!({"id": other_uni_id, "version": 1, "enabled": true})
                    )
                    .await
                    .contains("COMET_UNIPILE_TEST_ROUTES")
                );

                // 4. Cannot activate if account identity is unverified or unhealthy.
                sqlx::query("UPDATE unipile_accounts SET capabilities='{}' WHERE sender_id=$1")
                    .bind(uni_id)
                    .execute(&db)
                    .await
                    .unwrap();
                assert!(
                    d.refused(
                        &d.owner,
                        "sender_save",
                        json!({"id": uni_id, "version": 1, "enabled": true})
                    )
                    .await
                    .contains("identity is not verified")
                );
                sqlx::query(
                    "UPDATE unipile_accounts SET capabilities=$2, status='credentials_required' WHERE sender_id=$1",
                )
                .bind(uni_id)
                .bind(json!({"verified_identity": "owner@example.invalid"}))
                .execute(&db)
                .await
                .unwrap();
                assert!(
                    d.refused(
                        &d.owner,
                        "sender_save",
                        json!({"id": uni_id, "version": 1, "enabled": true})
                    )
                    .await
                    .contains("not healthy")
                );
                sqlx::query("UPDATE unipile_accounts SET status='ok' WHERE sender_id=$1")
                    .bind(uni_id)
                    .execute(&db)
                    .await
                    .unwrap();

                // 5. Cannot simultaneously activate and alter identity.
                assert!(
                    d.refused(
                        &d.owner,
                        "sender_save",
                        json!({"id": uni_id, "version": 1, "enabled": true, "address": "spoof@example.invalid"})
                    )
                    .await
                    .contains("Cannot change address or credential_ref")
                );

                // 6. Agent cannot activate; owner activates existing verified authorized sender.
                assert_eq!(
                    d.refused(
                        &d.agent,
                        "sender_save",
                        json!({"id": uni_id, "version": 1, "enabled": true})
                    )
                    .await,
                    "Human authority required"
                );
                let active = d
                    .own(
                        "sender_save",
                        json!({"id": uni_id, "version": 1, "enabled": true}),
                    )
                    .await;
                assert_eq!(active["enabled"], true);
                assert_eq!(active["version"], 2);

                // 7. Reject identity change and simulation conversion on existing live sender.
                assert!(
                    d.refused(
                        &d.owner,
                        "sender_save",
                        json!({"id": uni_id, "version": 2, "address": "other@example.invalid"})
                    )
                    .await
                    .contains("Cannot change address or credential_ref")
                );
                assert!(
                    d.refused(
                        &d.owner,
                        "sender_save",
                        json!({"id": uni_id, "version": 2, "credential_ref": "env:UNIPILE_OTHER"})
                    )
                    .await
                    .contains("Cannot change address or credential_ref")
                );
                assert!(
                    d.refused(
                        &d.owner,
                        "sender_save",
                        json!({"id": uni_id, "version": 2, "provider": "simulation"})
                    )
                    .await
                    .contains("cannot be converted to simulation")
                );
                assert!(
                    d.refused(
                        &d.owner,
                        "sender_save",
                        json!({"id": sim["id"], "version": 1, "provider": "unipile", "enabled": false})
                    )
                    .await
                    .contains("cannot be converted to a live provider")
                );

                // 8. Harmless label / daily_limit update succeeds while active.
                let tuned = d
                    .own(
                        "sender_save",
                        json!({"id": uni_id, "version": 2, "name": "Own V2 Mail Tuned", "daily_limit": 10}),
                    )
                    .await;
                assert_eq!(tuned["daily_limit"], 10);
                assert_eq!(tuned["enabled"], true);
                assert_eq!(tuned["version"], 3);

                // 9. Disabling succeeds, and identity change / simulation conversion remain blocked
                //    even after disabling a previously live sender.
                let disabled = d
                    .own(
                        "sender_save",
                        json!({"id": uni_id, "version": 3, "enabled": false}),
                    )
                    .await;
                assert_eq!(disabled["enabled"], false);
                assert!(
                    d.refused(
                        &d.owner,
                        "sender_save",
                        json!({"id": uni_id, "version": 4, "address": "after-disable@example.invalid"})
                    )
                    .await
                    .contains("Cannot change address or credential_ref")
                );
                assert!(
                    d.refused(
                        &d.owner,
                        "sender_save",
                        json!({"id": uni_id, "version": 4, "provider": "simulation"})
                    )
                    .await
                    .contains("cannot be converted to simulation")
                );
            })
            .await;
        })
        .await;
    }

    #[sqlx::test]
    async fn live_plan_save_rejects_unauthorized_recipients_and_guards_previous_approvals(
        db: PgPool,
    ) {
        drop_live_providers_constraint(&db).await;
        let d = Desk::new(&db).await;
        let w = d.owner.workspace_id;

        let own_contact = d
            .ask(
                "contact_create",
                json!({"name": "Self Email", "email": "self-target@example.invalid"}),
            )
            .await;
        let other_contact = d
            .ask(
                "contact_create",
                json!({"name": "Stranger", "email": "stranger@example.invalid"}),
            )
            .await;
        let own_li_contact = d
            .own(
                "contact_address_set",
                json!({
                    "contact_id": own_contact["id"],
                    "version": own_contact["version"],
                    "channel": "linkedin",
                    "address": "ACoFictionalTarget01"
                }),
            )
            .await;
        let own_contact_v2 = json!({"id": own_contact["id"], "version": own_li_contact["version"]});

        let uni_mail = d
            .own(
                "sender_save",
                json!({
                    "name": "Own Mail",
                    "channel": "email",
                    "address": "owner@example.invalid",
                    "provider": "unipile",
                    "credential_ref": "env:UNIPILE_OWN",
                    "enabled": false
                }),
            )
            .await;
        let uni_mail_id: Uuid = uni_mail["id"].as_str().unwrap().parse().unwrap();
        seed_verified_account(
            &db,
            w,
            uni_mail_id,
            "acc_v2_plan_mail",
            "GOOGLE",
            "ok",
            json!({"verified_identity": "owner@example.invalid"}),
        )
        .await;

        let (_, campaign) = d.campaign(&[&own_contact_v2, &other_contact]).await;

        // Seed a pre-activation plan + approval row referencing the disabled live sender to verify
        // that activating the live sender voids prior approvals and never reinterprets them.
        let pre_plan_id: Uuid = sqlx::query_scalar(
            "INSERT INTO outreach_plans(workspace_id,campaign_id,audience_id,contact_id,actor_id,contact_version) SELECT workspace_id,id,audience_id,$3,$4,$5 FROM campaigns WHERE workspace_id=$1 AND id=$2 RETURNING id",
        )
        .bind(w)
        .bind(id(&campaign, "id").unwrap())
        .bind(id(&own_contact_v2, "id").unwrap())
        .bind(d.owner.id)
        .bind(own_contact_v2["version"].as_i64().unwrap())
        .fetch_one(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO plan_touches(workspace_id,plan_id,contact_id,channel,sender_id,recipient,subject,body,due_at) VALUES($1,$2,$3,'email',$4,'self-target@example.invalid','Pre','Body','2031-03-04T09:00:00Z')",
        )
        .bind(w)
        .bind(pre_plan_id)
        .bind(id(&own_contact_v2, "id").unwrap())
        .bind(uni_mail_id)
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO plan_versions(workspace_id,id,version,actor_id,snapshot,created_at) VALUES($1,$2,1,$3,$4,clock_timestamp())",
        )
        .bind(w)
        .bind(pre_plan_id)
        .bind(d.owner.id)
        .bind(json!({"id": pre_plan_id, "version": 1}))
        .execute(&db)
        .await
        .unwrap();
        let pre_decision_id: i64 = sqlx::query_scalar(
            "INSERT INTO plan_decisions(workspace_id,plan_id,plan_version,actor_id,approved) VALUES($1,$2,1,$3,true) RETURNING id",
        )
        .bind(w)
        .bind(pre_plan_id)
        .bind(d.owner.id)
        .fetch_one(&db)
        .await
        .unwrap();

        let policy = policy_for(json!([{
            "workspace_id": w,
            "sender_id": uni_mail_id,
            "channel": "email",
            "recipient": "self-target@example.invalid"
        }]));
        let allowlist = allowlist_for(w, &["env:UNIPILE_OWN"]);

        with_test_policy(policy.clone(), async {
            with_test_allowlist(allowlist.clone(), async {
                // Activating the verified sender invalidates the pre-existing approval immediately.
                let activated = d
                    .own(
                        "sender_save",
                        json!({"id": uni_mail_id, "version": 1, "enabled": true}),
                    )
                    .await;
                assert_eq!(activated["enabled"], true);

                let (inv_at, inv_reason): (Option<DateTime<Utc>>, Option<String>) = sqlx::query_as(
                    "SELECT invalidated_at,invalidated_reason FROM plan_decisions WHERE workspace_id=$1 AND id=$2",
                )
                .bind(w)
                .bind(pre_decision_id)
                .fetch_one(&db)
                .await
                .unwrap();
                assert!(inv_at.is_some());
                assert_eq!(inv_reason.as_deref(), Some("sender changed"));
                assert_eq!(
                    d.ask("plan_get", json!({"id": pre_plan_id})).await["approval"],
                    "invalidated"
                );

                // Even explicit plan_decide on the pre-activation version refuses until plan_save re-saves.
                assert!(
                    d.refused(
                        &d.owner,
                        "plan_decide",
                        json!({"id": pre_plan_id, "version": 1, "approve": true})
                    )
                    .await
                    .contains("Save the plan again before approval")
                );

                // Unauthorized recipient is rejected on both plan_preview and plan_save.
                let touch = json!([{
                    "channel": "email",
                    "sender_id": uni_mail_id,
                    "subject": "Live test",
                    "body": "Hello self",
                    "due_at": "2031-03-04T09:00:00Z"
                }]);
                assert!(
                    d.refused(
                        &d.agent,
                        "plan_preview",
                        json!({
                            "campaign_id": campaign["id"],
                            "contact_id": other_contact["id"],
                            "contact_version": other_contact["version"],
                            "touches": touch
                        })
                    )
                    .await
                    .contains("not authorized for live Unipile delivery")
                );
                assert!(
                    d.refused(
                        &d.agent,
                        "plan_save",
                        json!({
                            "campaign_id": campaign["id"],
                            "contact_id": other_contact["id"],
                            "contact_version": other_contact["version"],
                            "touches": touch
                        })
                    )
                    .await
                    .contains("not authorized for live Unipile delivery")
                );

                // Re-saving the plan for the authorized recipient succeeds and can now be approved.
                let resaved = d
                    .ask(
                        "plan_save",
                        json!({
                            "id": pre_plan_id,
                            "version": 1,
                            "contact_version": own_contact_v2["version"],
                            "touches": touch
                        }),
                    )
                    .await;
                assert_eq!(resaved["version"], 2);
                let approved = d.approve(&resaved).await;
                assert_eq!(approved["approval"], "approved");

                // Pausing is allowed; if route authorization is revoked, resuming to active is rejected.
                let paused = d
                    .ask(
                        "plan_save",
                        json!({"id": pre_plan_id, "version": 2, "status": "paused"}),
                    )
                    .await;
                assert_eq!(paused["status"], "paused");
            })
            .await;
        })
        .await;

        // With live delivery disabled, resuming a paused live plan is rejected (pausing/cancelling still works).
        assert!(
            d.refused(
                &d.owner,
                "plan_save",
                json!({"id": pre_plan_id, "version": 3, "status": "active"})
            )
            .await
            .contains("Live Unipile delivery is disabled")
        );
        let cancelled = d
            .own(
                "plan_save",
                json!({"id": pre_plan_id, "version": 3, "status": "cancelled"}),
            )
            .await;
        assert_eq!(cancelled["status"], "cancelled");
    }
}
