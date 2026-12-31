//! Operator-funded requests. Free reads and previews never contact a provider.
//! CRM writes are serialized per workspace and replayed by request key.
use crate::{Actor, bring_keys, crm, local_signals};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use uuid::Uuid;

pub(crate) const READS: &[&str] = &[
    "credit_summary",
    "ai_quote",
    "ai_list",
    "intelligence_get",
    "intelligence_quote",
    "signal_feed",
    "signal_list",
    "prospect_list",
    "linkedin_activity",
    "fit_get",
];
pub(crate) const WRITES: &[&str] = &[
    "ai_run",
    "ai_cancel",
    "intelligence_run",
    "intelligence_stop",
    "credit_settings",
    "fit_save",
];

// One operator account funds one explicitly named workspace. Also bind
// managed workspaces to their organization so a transfer invalidates the grant.
fn cap_for(w: Uuid, org: Option<Uuid>, scope: &str, limit: &str) -> i64 {
    let expected = org.map_or_else(|| w.to_string(), |id| format!("{w}:{id}"));
    if scope.trim() != expected {
        return 0;
    }
    if limit.trim().is_empty() {
        return 100;
    }
    limit
        .trim()
        .parse::<i64>()
        .ok()
        .filter(|n| (1..=10000).contains(n))
        .unwrap_or(0)
}

pub(crate) async fn ceiling(t: &mut PgConnection, w: Uuid) -> Result<i64> {
    let scope = crate::bring_keys::env_lookup("HARKSOME_PROVIDER_SCOPE").unwrap_or_default();
    if scope.is_empty() {
        return Ok(0);
    }
    let org: Option<Uuid> =
        sqlx::query_scalar("SELECT organization_id FROM workspaces WHERE id=$1")
            .bind(w)
            .fetch_one(t)
            .await?;
    Ok(cap_for(
        w,
        org,
        &scope,
        &crate::bring_keys::env_lookup("HARKSOME_PROVIDER_LIMIT").unwrap_or_default(),
    ))
}

async fn owner(t: &mut PgConnection, a: &Actor) -> Result<bool> {
    if !a.human {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM local_authority WHERE workspace_id=$1 AND id=$2 AND human)",
    )
    .bind(a.workspace_id)
    .bind(a.id)
    .fetch_one(t)
    .await?)
}

pub(crate) async fn allowed(
    t: &mut PgConnection,
    w: Uuid,
    actor_id: Uuid,
    ai: bool,
    recurring: bool,
) -> Result<bool> {
    if !bring_keys::configured(ai) || ceiling(t, w).await? == 0 {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM local_authority a JOIN local_controls c USING(workspace_id)
 WHERE a.workspace_id=$1 AND a.id=$2 AND c.monthly_limit>0
 AND (a.human OR (NOT $4 AND CASE WHEN $3 THEN c.ai_agents ELSE c.enrichment_agents END))
 AND CASE WHEN $3 THEN c.ai_enabled ELSE c.enrichment_enabled END)",
    )
    .bind(w)
    .bind(actor_id)
    .bind(ai)
    .bind(recurring)
    .fetch_one(t)
    .await?)
}

async fn usage(t: &mut PgConnection, w: Uuid) -> Result<(i64, i64, i64)> {
    // Count attempts even when the provider timed out. Carry pending work over
    // the month boundary so parallel requests cannot exceed the operator cap.
    let cap = ceiling(t, w).await?;
    Ok(sqlx::query_as("SELECT least($2,coalesce((SELECT monthly_limit::bigint FROM local_controls WHERE workspace_id=$1),0)),
 count(*) FILTER (WHERE status='running' OR started_at>=date_trunc('month',now(),'UTC')),
 count(*) FILTER (WHERE status='queued') FROM local_jobs WHERE workspace_id=$1")
 .bind(w).bind(cap).fetch_one(t).await?)
}
pub(crate) async fn remaining(t: &mut PgConnection, w: Uuid) -> Result<i64> {
    let (limit, used, held) = usage(t, w).await?;
    Ok((limit - used - held).max(0))
}
pub(crate) async fn contact_data(
    t: &mut PgConnection,
    w: Uuid,
    c: Uuid,
    linkedin: bool,
) -> Result<Option<(i64, Value)>> {
    Ok(sqlx::query_as("SELECT c.version,jsonb_strip_nulls(jsonb_build_object(
 'name',left(c.name,200),'company',left(c.company,200),
 'linkedin_url',CASE WHEN $3 THEN comet_canonical_linkedin_url(d.address) END))
 FROM contacts c LEFT JOIN contact_addresses d ON d.workspace_id=c.workspace_id AND d.contact_id=c.id AND d.channel='linkedin'
 WHERE c.workspace_id=$1 AND c.id=$2 AND NOT c.suppressed AND NOT EXISTS(
 SELECT FROM contact_aliases x WHERE x.workspace_id=$1 AND x.duplicate_contact_id=$2 AND x.reverted_at IS NULL)")
 .bind(w).bind(c).bind(linkedin).fetch_optional(t).await?)
}

fn uuid(v: &Value) -> Result<Uuid> {
    v.as_str()
        .and_then(|s| Uuid::try_parse(s).ok())
        .context("Expected a record ID")
}
fn flag(v: &Value, key: &str) -> Result<bool> {
    v[key].as_bool().context("Choose true or false")
}
fn number(v: &Value, key: &str, fallback: i32) -> Result<i32> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(fallback),
        Some(n) => n
            .as_i64()
            .and_then(|i| i32::try_from(i).ok())
            .context("Expected a whole number"),
    }
}
fn fit_keywords(v: &Value) -> Result<Vec<String>> {
    let words = v.as_array().context("Enter a list of keywords")?;
    ensure!(words.len() <= 20, "Use up to 20 short keywords");
    let mut clean = Vec::with_capacity(words.len());
    for word in words {
        let s = word.as_str().context("Enter a list of keywords")?;
        ensure!(
            !s.trim().is_empty() && s.chars().count() <= 64 && !s.chars().any(char::is_control),
            "Use up to 20 short keywords"
        );
        clean.push(s.trim().to_lowercase());
    }
    clean.sort();
    clean.dedup();
    Ok(clean)
}
async fn jobs(
    t: &mut PgConnection,
    a: &Actor,
    manage: bool,
    v: &Value,
    ai_only: bool,
) -> Result<Vec<Value>> {
    let c = v
        .get("contact_id")
        .filter(|x| !x.is_null())
        .map(uuid)
        .transpose()?;
    Ok(sqlx::query_scalar("SELECT jsonb_build_object('id',j.id,'contact_id',j.contact_id,'action',j.action,
 'objective',CASE WHEN $6 THEN j.objective ELSE '' END,'answer',CASE WHEN $6 THEN j.answer ELSE '' END,
 'reason',j.reason,'created_at',j.created_at,'status',j.status,'next_at',j.next_at,'remaining',j.remaining,
 'started_at',j.started_at,'repeat_days',j.repeat_days,'input_tokens',j.input_tokens,'output_tokens',j.output_tokens)
 FROM local_jobs j WHERE j.workspace_id=$1 AND ($2 OR j.actor_id=$3)
 AND ($4::uuid IS NULL OR j.contact_id=$4)
 AND (NOT $6 OR j.action NOT IN ('enrich','research','watch'))
 AND (j.contact_id IS NULL OR EXISTS(SELECT 1 FROM contacts c WHERE c.workspace_id=$1 AND c.id=j.contact_id AND NOT c.suppressed
 AND NOT EXISTS(SELECT FROM contact_aliases x WHERE x.workspace_id=$1 AND x.duplicate_contact_id=c.id AND x.reverted_at IS NULL)))
 ORDER BY (j.remaining>0 OR j.status IN ('queued','running')) DESC,j.created_at DESC,j.id LIMIT $5")
 .bind(a.workspace_id).bind(manage).bind(a.id).bind(c).bind(number(v,"limit",30)?.clamp(1,100)).bind(ai_only).fetch_all(t).await?)
}

async fn summary(t: &mut PgConnection, a: &Actor, manage: bool) -> Result<Value> {
    let w = a.workspace_id;
    let cap = ceiling(t, w).await?;
    let (limit, used, held) = usage(t, w).await?;
    let (ai,enrich,agents,lookups):(bool,bool,bool,bool)=sqlx::query_as("SELECT ai_enabled,enrichment_enabled,ai_agents,enrichment_agents FROM local_controls WHERE workspace_id=$1")
 .bind(w).fetch_optional(&mut *t).await?.unwrap_or_default();
    Ok(
        json!({"byok":true,"can_manage":manage,"operator_limit":cap,"ai_available":cap>0 && bring_keys::configured(true),"enrichment_available":cap>0 && bring_keys::configured(false),
 "ai_enabled":ai,"enrichment_enabled":enrich,"ai_agents":agents,"enrichment_agents":lookups,
 "monthly_limit":limit,"used":used,"held":held,"remaining":(limit-used-held).max(0),
 "history":jobs(t,a,manage,&json!({}),false).await?}),
    )
}

#[derive(serde::Serialize)]
struct Request {
    action: String,
    objective: String,
    contact_id: Option<Uuid>,
    include_linkedin: bool,
    repeat_days: i32,
    runs: i32,
}
fn request(v: &Value, ai: bool) -> Result<Request> {
    let action = v["action"].as_str().context("Choose an action")?;
    let contact_id = v
        .get("contact_id")
        .filter(|x| !x.is_null())
        .map(uuid)
        .transpose()?;
    let objective = if ai {
        v["objective"].as_str().unwrap_or("").trim()
    } else {
        ""
    };
    if ai {
        ensure!(
            matches!(
                action,
                "analyze" | "draft" | "strategy" | "campaign" | "newsletter"
            ),
            "Unknown AI action"
        );
        ensure!(
            !objective.is_empty() && objective.chars().count() <= 2000 && !objective.contains('\0'),
            "Provide a short objective"
        );
    } else {
        ensure!(
            matches!(action, "enrich" | "research" | "watch"),
            "Unknown lookup"
        );
    }
    ensure!(
        contact_id.is_some() || (ai && !matches!(action, "draft" | "analyze")),
        "Select a contact"
    );
    let include_linkedin = !ai && v["include_linkedin"] == true;
    let repeat_days = if action == "watch" {
        7
    } else {
        number(v, "repeat_days", 0)?
    };
    let runs = number(v, "runs", if action == "watch" { 4 } else { 1 })?;
    ensure!(
        (runs == 1 && (repeat_days == 0 || action == "watch"))
            || ((2..=30).contains(&runs)
                && (ai || action == "watch")
                && matches!(repeat_days, 1 | 7)),
        "Choose one run or up to 30 daily or weekly runs"
    );
    Ok(Request {
        action: action.into(),
        objective: objective.into(),
        contact_id,
        include_linkedin,
        repeat_days,
        runs,
    })
}

async fn preview(t: &mut PgConnection, a: &Actor, ai: bool, r: &Request) -> Result<Value> {
    let w = a.workspace_id;
    let mut version = None;
    let mut missing = false;
    if let Some(c) = r.contact_id {
        let (v, contact) = contact_data(t, w, c, r.include_linkedin)
            .await?
            .context("Select an active primary contact")?;
        version = Some(v);
        missing = r.include_linkedin && !contact["linkedin_url"].is_string();
    }
    let slots = remaining(t, w).await?;
    let (revision,busy,scheduled):(i64,i64,i64)=sqlx::query_as("SELECT count(*) FILTER (WHERE actor_id=$2),count(*) FILTER(WHERE status IN ('queued','running')),count(*) FILTER(WHERE remaining>0) FROM local_jobs WHERE workspace_id=$1")
 .bind(w).bind(a.id).fetch_one(&mut *t).await?;
    let reason = if ceiling(t, w).await? == 0 {
        "The operator has not enabled providers for this workspace."
    } else if !bring_keys::configured(ai) {
        "Configure your own provider on the server first."
    } else if !allowed(t, w, a.id, ai, r.runs > 1 || r.action == "watch").await? {
        "Workspace permission is required. Only owners can schedule repeat runs."
    } else if missing {
        "Set a LinkedIn profile on this person before requesting LinkedIn data."
    } else if slots == 0 {
        "Monthly provider request limit reached."
    } else if busy >= 5 || (scheduled >= 10 && r.runs > 1) {
        "Wait for an active job to finish or stop an existing schedule."
    } else {
        ""
    };
    let id = hex::encode(Sha256::digest(serde_json::to_vec(&(
        "self-host",
        w,
        a.id,
        r,
        version,
        revision,
    ))?));
    let fields = if ai {
        vec!["objective", "professional context", "fit and signals"]
    } else if r.include_linkedin {
        vec!["name", "company", "linkedin_url"]
    } else {
        vec!["name", "company"]
    };
    Ok(
        json!({"data_fields":fields,"total_requests":r.runs,"exceeds_remaining":i64::from(r.runs)>slots,"available":reason.is_empty(),"reason":reason,"quote_id":id,"credits":0,"requests":1,"remaining":slots,"runs":r.runs,"repeat_days":r.repeat_days,"byok":true}),
    )
}

async fn configure(t: &mut PgConnection, a: &Actor, v: &Value) -> Result<Value> {
    let w = a.workspace_id;
    let ai = flag(v, "ai_enabled")?;
    let enrich = flag(v, "enrichment_enabled")?;
    let agents = ai && flag(v, "ai_agents")?;
    let lookups = enrich && flag(v, "enrichment_agents")?;
    let cap = number(v, "monthly_limit", -1)?;
    ensure!(
        (0..=10000).contains(&cap) && (cap > 0 || (!ai && !enrich)),
        "Choose a monthly request limit"
    );
    let maximum = ceiling(t, w).await?;
    ensure!(
        i64::from(cap) <= maximum,
        "Monthly limit exceeds the operator maximum of {maximum}"
    );
    ensure!(
        !ai || bring_keys::configured(true),
        "Configure the model on the server first"
    );
    ensure!(
        !enrich || bring_keys::configured(false),
        "Configure enrichment on the server first"
    );
    let old = usage(t, w).await?.0;
    sqlx::query("INSERT INTO local_controls(workspace_id,ai_enabled,enrichment_enabled,ai_agents,enrichment_agents,monthly_limit)
 VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT(workspace_id) DO UPDATE SET ai_enabled=$2,enrichment_enabled=$3,ai_agents=$4,enrichment_agents=$5,monthly_limit=$6")
 .bind(w).bind(ai).bind(enrich).bind(agents).bind(lookups).bind(cap).execute(&mut *t).await?;
    sqlx::query("UPDATE local_jobs j SET status=CASE WHEN j.status IN ('queued','running') THEN 'cancelled' ELSE j.status END,
 reason='Provider permissions changed',remaining=0,next_at=NULL,finished_at=coalesce(finished_at,now())
 FROM actors a WHERE j.workspace_id=$1 AND j.actor_id=a.id AND (j.status IN ('queued','running') OR j.remaining>0)
 AND ($6 OR CASE WHEN j.action IN ('enrich','research','watch') THEN NOT $3 OR (NOT a.human AND NOT $5) ELSE NOT $2 OR (NOT a.human AND NOT $4) END)")
 .bind(w).bind(ai).bind(enrich).bind(agents).bind(lookups).bind(i64::from(cap)<old).execute(&mut *t).await?;
    Ok(
        json!({"ai_enabled":ai,"enrichment_enabled":enrich,"monthly_limit":cap,"ai_agents":agents,"enrichment_agents":lookups}),
    )
}

pub(crate) async fn command(
    t: &mut PgConnection,
    a: &Actor,
    name: &str,
    v: &Value,
) -> Result<Value> {
    let w = a.workspace_id;
    let manage = owner(t, a).await?;
    let ai = name.starts_with("ai_");
    let result = match name {
        "credit_summary" => return summary(t, a, manage).await,
        "ai_list" => return Ok(json!({"items":jobs(t,a,manage,v,true).await?})),
        "ai_quote" | "intelligence_quote" => return preview(t, a, ai, &request(v, ai)?).await,
        "credit_settings" => {
            ensure!(manage, "Owner access required");
            configure(t, a, v).await?
        }
        "fit_save" => {
            ensure!(manage, "Owner access required");
            let clean = fit_keywords(&v["keywords"])?;
            sqlx::query("INSERT INTO local_controls(workspace_id,keywords) VALUES ($1,$2) ON CONFLICT(workspace_id) DO UPDATE SET keywords=$2")
 .bind(w).bind(&clean).execute(&mut *t).await?;
            json!({"saved":true,"count":clean.len()})
        }
        "ai_run" | "intelligence_run" => {
            let r = request(v, ai)?;
            let q = preview(t, a, ai, &r).await?;
            ensure!(
                q["available"] == true,
                "{}",
                q["reason"].as_str().unwrap_or("Not available")
            );
            ensure!(
                q["quote_id"] == v["quote_id"] && v["max_credits"] == 0,
                "Preview this request again"
            );
            let version = if let Some(c) = r.contact_id {
                Some(
                    contact_data(t, w, c, r.include_linkedin)
                        .await?
                        .context("Contact unavailable")?
                        .0,
                )
            } else {
                None
            };
            let id:Uuid=sqlx::query_scalar("INSERT INTO local_jobs(workspace_id,actor_id,contact_id,contact_version,action,objective,include_linkedin,remaining,repeat_days)
 VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9) RETURNING id").bind(w).bind(a.id).bind(r.contact_id).bind(version).bind(&r.action).bind(&r.objective).bind(r.include_linkedin).bind(r.runs-1).bind(r.repeat_days).fetch_one(&mut *t).await?;
            json!({"id":id,"status":"queued","action":r.action,"remaining":r.runs-1})
        }
        "ai_cancel" | "intelligence_stop" => {
            let id = uuid(&v["id"])?;
            let n=sqlx::query("UPDATE local_jobs SET remaining=0,next_at=NULL,reason='Stopped by user',finished_at=coalesce(finished_at,now()),
 status=CASE WHEN status IN ('queued','running') THEN 'cancelled' ELSE status END
 WHERE workspace_id=$1 AND id=$2 AND (actor_id=$3 OR $4) AND (status IN ('queued','running') OR remaining>0)
 AND (action NOT IN ('enrich','research','watch'))=$5")
 .bind(w).bind(id).bind(a.id).bind(manage).bind(ai).execute(&mut *t).await?.rows_affected();
            ensure!(n == 1, "No active request to stop");
            json!({"id":id,"status":"cancelled"})
        }
        _ if READS.contains(&name) => return local_signals::read(t, a, name, v, manage).await,
        _ => bail!("Unknown intelligence operation"),
    };
    crm::event(t, a, name, None, result.clone()).await?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ids_and_limits_require_typed_inputs() {
        let id = Uuid::new_v4();
        assert_eq!(uuid(&json!(id)).unwrap(), id);
        for invalid in [json!("bad"), json!([id]), json!(null)] {
            assert!(uuid(&invalid).is_err());
        }
        for n in [
            json!(1.5),
            json!("3"),
            json!(2147483648_i64),
            json!(-2147483649_i64),
        ] {
            assert!(number(&json!({"runs": n}), "runs", 1).is_err());
        }
        assert_eq!(number(&json!({"runs": 5}), "runs", 1).unwrap(), 5);
        assert_eq!(number(&json!({}), "runs", 1).unwrap(), 1);
    }
    #[test]
    fn keywords_are_bounded_before_normalization() {
        for invalid in [
            json!("a"),
            json!(["ok", null]),
            json!([" "]),
            json!(["a\nb"]),
            json!(["b".repeat(65)]),
            json!(vec!["same"; 21]),
        ] {
            assert!(fit_keywords(&invalid).is_err());
        }
        assert!(fit_keywords(&json!([])).unwrap().is_empty());
        assert_eq!(
            fit_keywords(&json!([" Tech ", "tech", "Apps"])).unwrap(),
            ["apps", "tech"]
        );
    }
    #[test]
    fn operator_scope_follows_neither_a_transfer_nor_a_new_signup() {
        let w = Uuid::new_v4();
        let org = Uuid::new_v4();
        let scope = format!("{w}:{org}");
        assert_eq!(cap_for(w, Some(org), &scope, ""), 100);
        assert_eq!(cap_for(w, Some(org), &scope, "invalid"), 0);
        assert_eq!(cap_for(w, Some(Uuid::new_v4()), &scope, "25"), 0);
        assert_eq!(cap_for(w, Some(org), &w.to_string(), "25"), 0);
        assert_eq!(cap_for(Uuid::new_v4(), None, &w.to_string(), "25"), 0);
        assert_eq!(cap_for(w, None, "", "25"), 0);
    }
}
