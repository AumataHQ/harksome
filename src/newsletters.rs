use super::*;
pub(super) fn topic(v: &Value) -> Result<String> {
    let n = string(v, "topic", 80)?.to_lowercase();
    ensure!(!n.chars().any(char::is_control), "Invalid topic");
    Ok(n)
}

pub(super) async fn read(t: &mut PgConnection, a: &Actor, name: &str, v: &Value) -> Result<Value> {
    let w = a.workspace_id;
    match name{
        "newsletter_audience"=>Ok(sqlx::query_scalar(r#"
 SELECT jsonb_build_object('topic',$2::text,'eligible',count(*),
 'excluded_by_suppression',(SELECT count(*) FROM subscriptions s JOIN contacts c ON c.id=s.contact_id AND c.workspace_id=s.workspace_id WHERE s.workspace_id=$1 AND s.topic=$2 AND s.subscribed AND c.suppressed))
 FROM subscriptions s JOIN contacts c ON c.id=s.contact_id AND c.workspace_id=s.workspace_id
 WHERE s.workspace_id=$1 AND s.topic=$2 AND s.subscribed AND NOT c.suppressed AND NOT comet_missing_email(c.email)
 "#).bind(w).bind(topic(v)?).fetch_one(t).await?),
        "newsletter_status"=>Ok(sqlx::query_scalar(r#"
 SELECT jsonb_build_object('id',e.id,'topic',e.topic,'subject',e.subject,'created_at',e.created_at,'recipients',count(*),
 'pending',count(*) FILTER(WHERE m.status='pending'),'simulated',count(*) FILTER(WHERE m.status='simulated'),
 'cancelled',count(*) FILTER(WHERE m.status='cancelled'),'rejected',count(*) FILTER(WHERE m.status='rejected'))
 FROM editions e JOIN actions m ON m.workspace_id=e.workspace_id AND m.edition_id=e.id
 WHERE e.workspace_id=$1 AND e.id=$2 GROUP BY e.workspace_id,e.id
 "#).bind(w).bind(id(v,"id")?).fetch_one(t).await?),
        _=>bail!("Unknown newsletter query")
    }
}
pub(super) async fn subscribe(t: &mut PgConnection, a: &Actor, v: &Value) -> Result<Value> {
    let w = a.workspace_id;
    let contact = id(v, "contact_id")?;
    let topic = topic(v)?;
    let yes = flag(v, "subscribed")?;
    ensure!(!yes || a.human, "Only a human can register a subscription");
    let evidence = if yes {
        string(v, "evidence", 500)?
    } else {
        optional(v, "evidence", 500)?.unwrap_or("Unsubscribe")
    };
    ensure_contact(t, w, contact).await?;
    sqlx::query(
        r#"INSERT INTO subscriptions(workspace_id,contact_id,topic,subscribed,evidence)
 VALUES($1,$2,$3,$4,$5) ON CONFLICT(workspace_id,contact_id,topic) DO UPDATE
 SET subscribed=excluded.subscribed,evidence=excluded.evidence,updated_at=now()"#,
    )
    .bind(w)
    .bind(contact)
    .bind(&topic)
    .bind(yes)
    .bind(evidence)
    .execute(&mut *t)
    .await?;
    let mut cancelled = 0;
    if !yes {
        cancelled=sqlx::query("UPDATE actions m SET status='cancelled',decided_at=now() FROM editions e WHERE m.workspace_id=$1 AND m.contact_id=$2 AND m.status='pending' AND e.workspace_id=m.workspace_id AND m.edition_id=e.id AND e.topic=$3")
        .bind(w).bind(contact).bind(&topic).execute(&mut *t).await?.rows_affected();
    }
    let out = json!({"contact_id":contact,"topic":topic,"subscribed":yes,"evidence":evidence,"cancelled":cancelled});
    event(t, a, "subscription.changed", Some(contact), out.clone()).await?;
    Ok(out)
}

pub(super) async fn publish(t: &mut PgConnection, a: &Actor, v: &Value) -> Result<Value> {
    ensure!(
        !a.human && a.can_publish && a.send_mode != "deny",
        "Newsletter permission required"
    );
    let w = a.workspace_id;
    let topic = topic(v)?;
    let subject = string(v, "subject", 300)?;
    ensure!(!subject.contains(['\n', '\r']), "Invalid subject");
    let body = string(v, "body", 10000)?;
    let status = if a.send_mode == "review" {
        "pending"
    } else {
        "simulated"
    };
    let cap = v["max_recipients"]
        .as_i64()
        .filter(|n| (1..=250).contains(n))
        .ok_or_else(|| anyhow::anyhow!("Set max_recipients between 1 and 250"))?;
    let edition:Uuid=sqlx::query_scalar("INSERT INTO editions(workspace_id,actor_id,topic,subject,body) VALUES($1,$2,$3,$4,$5) RETURNING id")
    .bind(w).bind(a.id).bind(&topic).bind(subject).bind(body).fetch_one(&mut *t).await?;
    // All recipients use one database snapshot. A limit violation rolls back the edition and every action.
    let count=sqlx::query(r#"
 WITH members AS (
 SELECT c.id,c.version,c.email FROM subscriptions s JOIN contacts c ON c.id=s.contact_id AND c.workspace_id=s.workspace_id
 WHERE s.workspace_id=$1 AND s.topic=$3 AND s.subscribed AND NOT c.suppressed AND NOT comet_missing_email(c.email) LIMIT $8
 ), submitted AS (
 INSERT INTO actions(workspace_id,actor_id,contact_id,contact_version,recipient,subject,body,status,edition_id)
 SELECT $1,$2,id,version,email,$4,$5,$6,$7 FROM members RETURNING id,contact_id,status
 )
 INSERT INTO events(workspace_id,actor_id,kind,contact_id,detail)
 SELECT $1,$2,'newsletter.requested',contact_id,jsonb_build_object('id',id,'status',status,'edition_id',$7::uuid,'topic',$3::text) FROM submitted"#)
    .bind(w).bind(a.id).bind(&topic).bind(subject).bind(body).bind(status).bind(edition).bind(cap+1).execute(&mut *t).await?.rows_affected();
    ensure!(count > 0, "No eligible subscribers");
    ensure!(
        count <= cap as u64,
        "Audience exceeds requested limit. No messages created."
    );
    let result = json!({"id":edition,"topic":topic,"status":status,"recipients":count});
    event(t, a, "newsletter.edition", None, result.clone()).await?;
    Ok(result)
}
