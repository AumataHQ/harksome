//! Each test gets its own disposable database. All people and addresses are fictional, and only the simulated provider runs.
//! The simulated provider does not remove duplicates, so `sent` above 1 would expose a double send.
use super::*;
use campaigns::tests::Desk;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

const DUE: &str = "2031-03-04T09:00:00Z"; // A Tuesday.
fn at(s: &str) -> DateTime<Utc> {
    s.parse().unwrap()
}
fn plus(s: &str, seconds: i64) -> DateTime<Utc> {
    at(s) + chrono::Duration::seconds(seconds)
}
fn worker(db: &PgPool, now: DateTime<Utc>) -> Worker<Simulation> {
    Worker {
        db: db.clone(),
        provider: Simulation(db.clone()),
        now: Some(now),
        send_timeout: Duration::from_millis(300),
        health: WorkerHealth::new(),
    }
}
async fn tick(db: &PgPool, now: DateTime<Utc>) {
    let (_stop, flag) = watch::channel(false);
    worker(db, now).tick(&flag).await.unwrap();
}
/// Work through every follow-up for about two hours.
async fn drain(db: &PgPool, from: DateTime<Utc>) -> DateTime<Utc> {
    let mut now = from;
    for _ in 0..60 {
        tick(db, now).await;
        now += chrono::Duration::seconds(120);
    }
    now
}
fn touch(sender: &Value, due: &str) -> Value {
    json!({"channel":"email","sender_id":sender["id"],"subject":"Question","body":format!("Due {due}"),"due_at":due})
}

struct Case {
    d: Desk,
    contact: Value,
    sender: Value,
    campaign: Value,
    plan: Value,
    w: Uuid,
}
impl Case {
    /// An approved plan. mode chooses how the simulated provider behaves.
    async fn new(db: &PgPool, mode: &str, dues: &[&str], schedule: Value) -> Self {
        let d = Desk::new(db).await;
        let contact = d
            .ask(
                "contact_create",
                json!({"name":"Robin","email":format!("robin+sim-{mode}@example.invalid")}),
            )
            .await;
        let sender = d.sender("email", "desk@example.invalid").await;
        let (_, campaign) = d.campaign(&[&contact]).await;
        let touches: Vec<_> = dues.iter().map(|x| touch(&sender, x)).collect();
        let mut v = json!({"campaign_id":campaign["id"],"contact_id":contact["id"],"contact_version":1,"touches":touches});
        v.as_object_mut()
            .unwrap()
            .extend(schedule.as_object().unwrap().clone());
        let plan = d.ask("plan_save", v).await;
        let plan = d.approve(&plan).await;
        let w = d.owner.workspace_id;
        Self {
            d,
            contact,
            sender,
            campaign,
            plan,
            w,
        }
    }
    async fn one(db: &PgPool, mode: &str) -> Self {
        Self::new(db, mode, &[DUE], json!({})).await
    }
    fn ids(&self) -> (Uuid, Uuid, Uuid) {
        (
            self.w,
            id(&self.plan, "id").unwrap(),
            id(&self.plan["touches"][0], "id").unwrap(),
        )
    }
    /// Delivery status of each touch in order. A dash means nothing was started.
    async fn states(&self) -> Vec<String> {
        sqlx::query_scalar("SELECT coalesce(m.status,'-') FROM plan_touches t LEFT JOIN actions m ON m.touch_id=t.id WHERE t.plan_id=$1 ORDER BY t.due_at,t.id")
            .bind(self.ids().1).fetch_all(&self.d.db).await.unwrap()
    }
    async fn state(&self) -> String {
        self.states().await.remove(0)
    }
    /// Messages a person would have received, across all touches.
    async fn sent(&self) -> i64 {
        sqlx::query_scalar("SELECT coalesce(sum(sent),0) FROM simulated_messages")
            .fetch_one(&self.d.db)
            .await
            .unwrap()
    }
    async fn issue(&self) -> Value {
        let mut x = self.d.ask("delivery_issues", json!({})).await["issues"].take();
        x.get_mut(0).map_or(Value::Null, Value::take)
    }
    async fn plan_state(&self) -> Value {
        self.d.get(&self.plan).await["status"].take()
    }
    async fn change(&self, name: &str, target: &Value, v: Value) -> Value {
        let mut v = v;
        v["id"] = target["id"].clone();
        v["version"] = target["version"].clone();
        self.d.own(name, v).await
    }
    async fn action(&self) -> Uuid {
        sqlx::query_scalar("SELECT action_id FROM delivery_jobs")
            .fetch_one(&self.d.db)
            .await
            .unwrap()
    }
    async fn resolve(&self, outcome: &str) -> Result<Value> {
        let v = json!({"id":self.action().await,"outcome":outcome});
        self.d.send(&self.d.owner, "delivery_resolve", v).await
    }
    /// Commands use the real clock. Move an owner's retry to the time under test.
    async fn retried(&self, now: DateTime<Utc>) {
        sqlx::query("UPDATE delivery_jobs SET retry_at=$1,check_at=$1 WHERE retry_at IS NOT NULL")
            .bind(now)
            .execute(&self.d.db)
            .await
            .unwrap();
    }
}

#[sqlx::test]
async fn acceptance_and_confirmation_are_different_states(db: PgPool) {
    let c = Case::one(&db, "ok").await;
    tick(&db, plus(DUE, -1)).await;
    assert_eq!(c.state().await, "-");
    tick(&db, at(DUE)).await;
    assert_eq!(c.state().await, "simulated_accepted");
    let listed = c.d.ask("plan_list", json!({})).await["plans"][0].take();
    assert_eq!(
        (&listed["delivered"], &listed["unconfirmed"]),
        (&json!(0), &json!(1))
    );
    assert_eq!(c.plan_state().await, "active");
    tick(&db, plus(DUE, 31)).await;
    assert_eq!(c.state().await, "simulated");
    tick(&db, plus(DUE, 60)).await;
    assert_eq!(
        (c.plan_state().await, c.sent().await),
        (json!("completed"), 1)
    );
    let h = c.d.ask("delivery_history", json!({})).await["deliveries"][0].take();
    assert_eq!(
        (&h["provider"], &h["attempts"], &h["recipient"], &h["body"]),
        (
            &json!("simulation"),
            &json!(1),
            &c.contact["email"],
            &c.plan["touches"][0]["body"]
        )
    );
    // The worker signs its own events, and its identity is not an agent anyone can manage.
    let events = c.d.ask("events_since", json!({"limit":100})).await;
    let mine: Vec<_> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["actor"] == "Harksome delivery")
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        mine,
        ["delivery.accepted", "delivery.confirmed", "plan.completed"]
    );
    let agents = c.d.ask("agent_list", json!({})).await;
    assert_eq!(agents["agents"].as_array().unwrap().len(), 1);
    let ghost: Uuid = sqlx::query_scalar("SELECT actor_id FROM system_actors")
        .fetch_one(&db)
        .await
        .unwrap();
    let enable = json!({"id":ghost,"enabled":true,"can_write":true,"send_mode":"allow"});
    c.d.refused(&c.d.owner, "agent_set", enable).await;
}

#[sqlx::test]
async fn concurrent_workers_send_each_message_once(db: PgPool) {
    let d = Desk::new(&db).await;
    let mut people = vec![];
    for i in 0..12 {
        people.push(d.person(&format!("Person {i}")).await);
    }
    let (_, campaign) = d.campaign(&people.iter().collect::<Vec<_>>()).await;
    for (i, p) in people.iter().enumerate() {
        let s = d.sender("email", &format!("desk{i}@example.invalid")).await;
        let plan = d.plan(&campaign, p, json!([touch(&s, DUE)])).await;
        d.approve(&plan).await;
    }
    let round = |now| {
        let db = db.clone();
        async move {
            let all: Vec<_> = (0..6)
                .map(|_| {
                    let db = db.clone();
                    tokio::spawn(async move {
                        // This test measures concurrent claims. The short timeout used to
                        // provoke hangs in other tests can turn a slow insert into a
                        // scheduled retry beyond the second round at +40 seconds.
                        let (_stop, flag) = watch::channel(false);
                        Worker::new(db.clone(), Simulation(db))
                            .with_clock(now)
                            .tick(&flag)
                            .await
                            .unwrap();
                    })
                })
                .collect();
            for x in all {
                x.await.unwrap();
            }
        }
    };
    round(at(DUE)).await;
    round(plus(DUE, 40)).await;
    let (messages, most, calls): (i64, i32, i64) =
        sqlx::query_as("SELECT count(*),max(sent),sum(calls) FROM simulated_messages")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!((messages, most, calls), (12, 1, 12));
    let done: i64 = sqlx::query_scalar("SELECT count(*) FROM actions WHERE status='simulated'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(done, 12);
}

/// Stop a worker after each step by dropping it there. Another worker then finishes the job.
#[sqlx::test]
async fn a_worker_killed_at_any_stage_is_recovered_without_a_second_send(db: PgPool) {
    for (stage, mode) in [
        ("claimed", "ok"),
        ("sent", "ok"),
        ("recorded", "ok"),
        ("lookup taken", "noanswer"),
        ("lookup answered", "noanswer"),
        ("resend claimed", "lost"),
        ("resend sent", "lost"),
    ] {
        sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
            .execute(&db)
            .await
            .unwrap();
        let c = Case::one(&db, mode).await;
        let (w, plan, touch) = c.ids();
        let first = worker(&db, at(DUE));
        let claim = first.claim(w, plan, touch).await.unwrap().unwrap();
        let action = claim.action;
        // A second worker cannot claim the same touch, and the row already says a message may be out.
        assert!(first.claim(w, plan, touch).await.unwrap().is_none());
        assert_eq!(c.state().await, "dispatching");
        let mut now = at(DUE);
        if stage != "claimed" {
            let answer = first.provider.send(&claim.message).await;
            if stage != "sent" {
                first
                    .record(w, action, claim.lease, Asked::Send, answer)
                    .await
                    .unwrap();
            }
        }
        if stage.starts_with("lookup") || stage.starts_with("resend") {
            now = plus(DUE, 90);
            let second = worker(&db, now);
            let lease = second.take(w, action).await.unwrap().unwrap();
            // Only one worker can take it over.
            assert!(second.take(w, action).await.unwrap().is_none());
            let answer = second.provider.lookup(touch).await;
            if stage.starts_with("resend") {
                let again = second
                    .record(w, action, lease, Asked::Lookup, answer)
                    .await
                    .unwrap()
                    .unwrap();
                if stage == "resend sent" {
                    second.provider.send(&again.message).await;
                }
            }
        }
        // While the lease holds, nobody else acts on it.
        let calls = "SELECT coalesce(sum(calls),0) FROM simulated_messages";
        let before: i64 = sqlx::query_scalar(calls).fetch_one(&db).await.unwrap();
        tick(&db, now + chrono::Duration::seconds(10)).await;
        let after: i64 = sqlx::query_scalar(calls).fetch_one(&db).await.unwrap();
        assert_eq!(before, after, "{stage}");
        drain(&db, now + chrono::Duration::seconds(61)).await;
        assert_eq!(
            (c.state().await, c.sent().await),
            ("simulated".into(), 1),
            "{stage}"
        );
        // An answer that arrives after another worker took over changes nothing.
        let late = Answer::Refused("late".into());
        first
            .record(w, action, claim.lease, Asked::Send, late)
            .await
            .unwrap();
        assert_eq!(c.state().await, "simulated", "{stage}");
    }
}

#[sqlx::test]
async fn a_stale_claim_is_not_sent(db: PgPool) {
    let c = Case::one(&db, "ok").await;
    let (w, plan, touch) = c.ids();
    let first = worker(&db, at(DUE));
    let mut claim = first.claim(w, plan, touch).await.unwrap().unwrap();
    claim.since = Instant::now() - FRESH - Duration::from_secs(1);
    first.attempt(claim).await.unwrap();
    assert_eq!(c.sent().await, 0);
    drain(&db, plus(DUE, 61)).await;
    assert_eq!((c.state().await, c.sent().await), ("simulated".into(), 1));
}

#[sqlx::test]
async fn ambiguous_timeouts_are_reconciled_before_any_retry(db: PgPool) {
    // mode, final state, messages out, calls to send
    for (mode, state, sent, calls) in [
        ("noanswer", "simulated", 1, 1),
        ("hang", "simulated", 1, 1),
        ("lost", "simulated", 1, 2),
        ("silent", "unknown", 1, 1),
        ("refuse", "failed", 0, 1),
        ("bounce", "failed", 1, 1),
        ("unconfirmed", "simulated_accepted", 1, 1),
    ] {
        sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
            .execute(&db)
            .await
            .unwrap();
        let c = Case::one(&db, mode).await;
        let end = drain(&db, at(DUE)).await;
        let n: i32 = sqlx::query_scalar("SELECT calls FROM simulated_messages")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(
            (c.state().await.as_str(), c.sent().await, n),
            (state, sent, calls),
            "{mode}"
        );
        if mode == "unconfirmed" {
            // Tracking ends, and the state still says accepted rather than delivered.
            for hour in 1..90 {
                tick(&db, end + chrono::Duration::hours(hour)).await;
            }
            assert_eq!(c.state().await, "simulated_accepted");
            let h = c.d.ask("delivery_history", json!({})).await["deliveries"][0].take();
            assert_eq!(
                (&h["reason"], &h["check_at"]),
                (&json!("accepted, never confirmed"), &Value::Null)
            );
        }
        if ["unknown", "failed"].contains(&state) {
            assert_eq!(c.issue().await["state"], state);
            // Parked for good. Days later nothing has been sent again.
            for day in 1..5 {
                tick(&db, end + chrono::Duration::days(day)).await;
            }
            assert_eq!((c.state().await.as_str(), c.sent().await), (state, sent));
        }
    }
}

#[sqlx::test]
async fn an_agent_can_ask_again_but_only_an_owner_can_resend(db: PgPool) {
    let c = Case::one(&db, "silent").await;
    let now = drain(&db, at(DUE)).await;
    let action = c.action().await;
    let ask = json!({"id":action});
    for outcome in ["retry", "delivered", "not_delivered"] {
        let v = json!({"id":action,"outcome":outcome});
        assert_eq!(
            c.d.refused(&c.d.agent, "delivery_resolve", v).await,
            "Human authority required"
        );
    }
    c.d.ask("delivery_check", ask.clone()).await;
    assert_eq!(c.issue().await["checking"], true);
    tick(&db, now).await;
    assert_eq!((c.state().await, c.sent().await), ("unknown".into(), 1));
    // The provider turns out never to have had it. An agent's question still does not send it.
    sqlx::query("UPDATE simulated_messages SET state='lost',sent=0,mode='ok'")
        .execute(&db)
        .await
        .unwrap();
    c.d.ask("delivery_check", ask.clone()).await;
    tick(&db, now).await;
    assert_eq!((c.state().await, c.sent().await), ("failed".into(), 0));
    assert!(
        c.d.refused(&c.d.agent, "delivery_check", ask)
            .await
            .starts_with("Only an unknown")
    );
    c.resolve("retry").await.unwrap();
    // While it is being retried nobody can decide it twice.
    assert!(c.resolve("retry").await.is_err());
    c.retried(now).await;
    drain(&db, now).await;
    assert_eq!((c.state().await, c.sent().await), ("simulated".into(), 1));
    assert!(c.resolve("retry").await.is_err());
}

#[sqlx::test]
async fn an_owner_retry_asks_the_provider_first(db: PgPool) {
    // Still no answer, so it is parked again instead of being sent twice.
    let c = Case::one(&db, "silent").await;
    let now = drain(&db, at(DUE)).await;
    c.resolve("retry").await.unwrap();
    c.retried(now).await;
    let now = drain(&db, now).await;
    assert_eq!((c.state().await, c.sent().await), ("unknown".into(), 1));
    // It had arrived all along.
    sqlx::query("UPDATE simulated_messages SET mode='ok'")
        .execute(&db)
        .await
        .unwrap();
    c.resolve("retry").await.unwrap();
    c.retried(now).await;
    drain(&db, now).await;
    assert_eq!((c.state().await, c.sent().await), ("simulated".into(), 1));
}

#[sqlx::test]
async fn a_refused_message_goes_out_once_after_an_owner_retry(db: PgPool) {
    let next = "2031-03-05T09:00:00Z";
    let c = Case::new(&db, "refuse-once", &[DUE, next], json!({})).await;
    drain(&db, at(DUE)).await;
    // The failure holds the next message, and does not cause a retry by itself.
    let now = plus(next, 3600);
    tick(&db, now).await;
    assert_eq!(c.states().await, ["failed", "-"]);
    let issue = c.issue().await;
    assert_eq!(
        (&issue["reason"], &issue["later_touches"]),
        (&json!("simulated refusal"), &json!(1))
    );
    c.resolve("retry").await.unwrap();
    c.retried(now).await;
    drain(&db, now).await;
    // The second message keeps its planned distance of a day.
    assert_eq!(c.states().await, ["simulated", "-"]);
    drain(&db, now + chrono::Duration::hours(24)).await;
    // This provider refuses each new message once, so the second one now needs its own decision.
    assert_eq!(c.states().await, ["simulated", "failed"]);
    assert_eq!(c.sent().await, 1);
}

#[sqlx::test]
async fn an_owner_can_skip_or_confirm(db: PgPool) {
    for (mode, outcome, state) in [
        ("refuse", "not_delivered", "failed"),
        ("silent", "delivered", "simulated"),
    ] {
        sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
            .execute(&db)
            .await
            .unwrap();
        let c = Case::new(&db, mode, &[DUE, "2031-03-05T09:00:00Z"], json!({})).await;
        drain(&db, at(DUE)).await;
        c.resolve(outcome).await.unwrap();
        assert_eq!(c.issue().await, Value::Null);
        tick(&db, at("2031-03-05T09:00:00Z")).await;
        let states = c.states().await;
        assert_eq!(states[0], state);
        assert_ne!(states[1], "-");
    }
}

/// Every change an owner, agent or contact can make between planning and the claim.
#[sqlx::test]
async fn changes_before_dispatch_stop_it(db: PgPool) {
    for (change, hold, plan) in [
        ("owner pauses plan", None, "paused"),
        ("owner pauses campaign", None, "active"),
        ("agent cancels plan", None, "cancelled"),
        ("campaign cancelled", None, "active"),
        ("approval withdrawn", Some("approval rejected"), "active"),
        ("reply", None, "stopped"),
        ("opt-out", None, "stopped"),
        ("suppressed", None, "stopped"),
        ("meeting", None, "stopped"),
        ("email changed", Some("approval invalidated"), "active"),
        (
            "removed from audience",
            Some("approval invalidated"),
            "active",
        ),
        ("sender disabled", Some("approval invalidated"), "active"),
        (
            "sender address changed",
            Some("approval invalidated"),
            "active",
        ),
        (
            "author loses permission",
            Some("approval invalidated"),
            "active",
        ),
        ("author disabled", Some("approval invalidated"), "active"),
        ("limit lowered", Some("daily limit"), "active"),
        ("content edited", Some("approval invalidated"), "active"),
    ] {
        sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
            .execute(&db)
            .await
            .unwrap();
        let c = Case::new(&db, "ok", &[DUE], json!({"stop_on":["meeting"]})).await;
        let agent = |v: Value| {
            let mut out =
                json!({"id":c.d.agent.id,"enabled":true,"can_write":true,"send_mode":"review"});
            out.as_object_mut()
                .unwrap()
                .extend(v.as_object().unwrap().clone());
            out
        };
        match change {
            "owner pauses plan" => {
                c.change("plan_save", &c.plan, json!({"status":"paused"})).await
            }
            "owner pauses campaign" => {
                c.change("campaign_save", &c.campaign, json!({"status":"paused"})).await
            }
            "agent cancels plan" => {
                c.d.ask("plan_save", json!({"id":c.plan["id"],"version":1,"status":"cancelled"})).await
            }
            "campaign cancelled" => {
                c.change("campaign_save", &c.campaign, json!({"status":"cancelled"})).await
            }
            "approval withdrawn" => {
                c.change("plan_decide", &c.plan, json!({"approve":false})).await
            }
            "reply" => {
                c.d.own("inbound_record", json!({"contact_id":c.contact["id"],"body":"Not now"})).await
            }
            "opt-out" => {
                c.d.ask("subscription_set", json!({"contact_id":c.contact["id"],"topic":"news","subscribed":false})).await
            }
            "suppressed" => {
                c.d.ask("contact_update", json!({"id":c.contact["id"],"version":1,"suppressed":true})).await
            }
            "meeting" => {
                c.d.ask("record_save", json!({"kind":"meeting","title":"Call","contact_ids":[c.contact["id"]]})).await
            }
            "email changed" => {
                c.change("contact_update", &c.contact, json!({"email":"other@example.invalid"})).await
            }
            "removed from audience" => {
                let audience = json!({"id":c.campaign["audience_id"],"version":1});
                c.change("audience_save", &audience, json!({"contact_ids":[]})).await
            }
            "sender disabled" => {
                c.change("sender_save", &c.sender, json!({"enabled":false})).await
            }
            "sender address changed" => {
                c.change("sender_save", &c.sender, json!({"address":"new@example.invalid"})).await
            }
            "author loses permission" => {
                c.d.own("agent_set", agent(json!({"send_mode":"deny"}))).await
            }
            "author disabled" => c.d.own("agent_set", agent(json!({"enabled":false}))).await,
            "limit lowered" => {
                c.change("sender_save", &c.sender, json!({"daily_limit":0})).await
            }
            _ => {
                c.d.ask("plan_save", json!({"id":c.plan["id"],"version":1,"contact_version":1,"touches":[touch(&c.sender, DUE)]})).await
            }
        };
        // A worker that chose this touch before the change must notice it when claiming.
        let (w, target, touch) = c.ids();
        let claimed = worker(&db, at(DUE)).claim(w, target, touch).await.unwrap();
        assert!(claimed.is_none(), "{change}");
        tick(&db, at(DUE)).await;
        assert_eq!(
            (c.state().await.as_str(), c.sent().await),
            ("-", 0),
            "{change}"
        );
        let row: (String, Option<String>) = sqlx::query_as("SELECT p.status,(SELECT reason FROM touch_holds h WHERE h.workspace_id=p.workspace_id) FROM outreach_plans p WHERE id=$1")
            .bind(target).fetch_one(&db).await.unwrap();
        assert_eq!((row.0.as_str(), row.1.as_deref()), (plan, hold), "{change}");
    }
}

/// The same checks apply again before an unreceived message is repeated.
#[sqlx::test]
async fn changes_after_a_lost_send_stop_the_repeat(db: PgPool) {
    for (change, state, resolved) in [
        ("none", "simulated", false),
        ("paused", "failed", false),
        ("cancelled", "failed", true),
        ("reply", "failed", true),
        ("approval withdrawn", "failed", false),
        ("expired", "failed", false),
    ] {
        sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
            .execute(&db)
            .await
            .unwrap();
        let c = Case::one(&db, "lost").await;
        tick(&db, at(DUE)).await;
        assert_eq!(c.state().await, "dispatching");
        match change {
            "none" => Value::Null,
            "expired" => {
                sqlx::query("WITH expired AS (INSERT INTO organizations(name,kind,status) VALUES('Lapsed','direct','canceled') RETURNING id) UPDATE workspaces SET organization_id=(SELECT id FROM expired)").execute(&db).await.unwrap();
                Value::Null
            }
            "paused" | "cancelled" => {
                c.change("plan_save", &c.plan, json!({"status":change}))
                    .await
            }
            "reply" => {
                c.d.own(
                    "inbound_record",
                    json!({"contact_id":c.contact["id"],"body":"Stop"}),
                )
                .await
            }
            _ => {
                c.change("plan_decide", &c.plan, json!({"approve":false}))
                    .await
            }
        };
        let now = drain(&db, plus(DUE, 60)).await;
        if ["paused", "approval withdrawn", "expired"].contains(&change) {
            // It waits for the block to lift, but not for longer than any other late message.
            assert_eq!(c.state().await, "dispatching", "{change}");
            drain(&db, now + chrono::Duration::hours(3)).await;
        }
        let sent = i64::from(change == "none");
        assert_eq!(
            (c.state().await.as_str(), c.sent().await),
            (state, sent),
            "{change}"
        );
        let decided: bool = sqlx::query_scalar("SELECT resolved_at IS NOT NULL FROM delivery_jobs")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(decided, resolved, "{change}");
        if change != "none" {
            // No route sends it while the reason stands.
            if resolved {
                assert!(c.resolve("retry").await.is_err());
            } else if change == "approval withdrawn" {
                let refused = c.resolve("retry").await.unwrap_err().to_string();
                assert!(refused.contains("approval rejected"), "{refused}");
            }
        }
    }
}

#[sqlx::test]
async fn a_pause_resumes_where_it_left_off(db: PgPool) {
    let c = Case::one(&db, "ok").await;
    let paused = c
        .change("plan_save", &c.plan, json!({"status":"paused"}))
        .await;
    drain(&db, at(DUE)).await;
    assert_eq!(c.state().await, "-");
    c.change("plan_save", &paused, json!({"status":"active"}))
        .await;
    tick(&db, plus(DUE, 3 * 3600)).await;
    assert_eq!(c.state().await, "simulated_accepted");
}

#[sqlx::test]
async fn late_messages_are_missed_and_never_sent_in_a_burst(db: PgPool) {
    let dues = [DUE, "2031-03-05T09:00:00Z", "2031-03-06T09:00:00Z"];
    let c = Case::new(&db, "ok", &dues, json!({})).await;
    // Nothing ran for a week.
    let back = at("2031-03-11T09:00:00Z");
    drain(&db, back).await;
    assert_eq!(
        (c.states().await, c.sent().await),
        (vec!["-".to_owned(); 3], 0)
    );
    let issue = c.issue().await;
    assert_eq!(
        (&issue["reason"], &issue["later_touches"]),
        (&json!("missed"), &json!(2))
    );
    // One event, however often the worker looks.
    let held: i64 = sqlx::query_scalar("SELECT count(*) FROM events WHERE kind='delivery.held'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(held, 1);
    // Even an owner's approval cannot revive the old times. New times need a new approval.
    let touches: Vec<_> = ["2031-03-12T09:00:00Z", "2031-03-13T09:00:00Z"]
        .iter()
        .map(|x| touch(&c.sender, x))
        .collect();
    let next =
        c.d.ask(
            "plan_save",
            json!({"id":c.plan["id"],"version":1,"contact_version":1,"touches":touches}),
        )
        .await;
    assert_eq!(c.issue().await, Value::Null);
    c.d.approve(&next).await;
    drain(&db, at("2031-03-12T09:00:00Z")).await;
    assert_eq!(c.states().await, ["simulated", "-"]);
}

#[sqlx::test]
async fn the_late_allowance_ends_after_four_hours(db: PgPool) {
    for (late, state) in [(4 * 3600, "simulated_accepted"), (4 * 3600 + 1, "-")] {
        sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
            .execute(&db)
            .await
            .unwrap();
        let c = Case::one(&db, "ok").await;
        tick(&db, plus(DUE, late)).await;
        assert_eq!(c.state().await, state);
    }
}

#[sqlx::test]
async fn delayed_messages_keep_their_planned_distance(db: PgPool) {
    // Both fall on a weekend and open on Monday, but were planned a day apart.
    let c = Case::new(
        &db,
        "ok",
        &["2031-03-08T10:00:00Z", "2031-03-09T10:00:00Z"],
        json!({"window_start":"09:00","window_end":"17:00","weekdays":[1,2,3,4,5]}),
    )
    .await;
    drain(&db, at("2031-03-08T10:00:00Z")).await;
    assert_eq!(c.states().await, ["-", "-"]);
    drain(&db, at("2031-03-10T09:00:00Z")).await;
    assert_eq!(c.states().await, ["simulated", "-"]);
    tick(&db, at("2031-03-11T09:00:00Z")).await;
    assert_eq!(c.states().await, ["simulated", "simulated_accepted"]);
}

#[sqlx::test]
async fn sender_limits_and_pace_hold_across_workers(db: PgPool) {
    let d = Desk::new(&db).await;
    let s = d
        .own(
            "sender_save",
            json!({"name":"Desk","channel":"email","address":"desk@example.invalid","daily_limit":3}),
        )
        .await;
    let mut people = vec![];
    for i in 0..5 {
        people.push(d.person(&format!("Person {i}")).await);
    }
    let (_, campaign) = d.campaign(&people.iter().collect::<Vec<_>>()).await;
    for p in &people {
        let plan = d.plan(&campaign, p, json!([touch(&s, DUE)])).await;
        d.approve(&plan).await;
    }
    let count = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM actions WHERE touch_id IS NOT NULL")
            .fetch_one(&db)
            .await
            .unwrap()
    };
    for (seconds, expected) in [(0, 1), (30, 1), (60, 2), (120, 3), (180, 3), (3600, 3)] {
        let now = plus(DUE, seconds);
        tokio::join!(tick(&db, now), tick(&db, now), tick(&db, now));
        assert_eq!(count().await, expected, "after {seconds} s");
    }
    let issues = d.ask("delivery_issues", json!({"limit":1})).await;
    assert_eq!(issues["issues"][0]["reason"], "daily limit");
    let rest = d
        .ask("delivery_issues", json!({"after_id":issues["after_id"]}))
        .await;
    assert_eq!(rest["issues"].as_array().unwrap().len(), 1);
    // Raising the limit is the owner's call and keeps the approvals.
    let wrong = json!({"id":s["id"],"version":1,"daily_limit":5000});
    d.refused(&d.owner, "sender_save", wrong).await;
    d.own(
        "sender_save",
        json!({"id":s["id"],"version":1,"daily_limit":5}),
    )
    .await;
    drain(&db, plus(DUE, 3700)).await;
    assert_eq!(count().await, 5);
}

#[sqlx::test]
async fn windows_follow_the_plans_own_clock(db: PgPool) {
    let open = |start: &'static str,
                zone: &'static str,
                a: &'static str,
                b: &'static str,
                days: Vec<i16>| {
        let db = db.clone();
        async move {
            sqlx::query_scalar::<_, Option<DateTime<Utc>>>(
                "SELECT next_open($1,$2,$3::time,$4::time,$5)",
            )
            .bind(at(start))
            .bind(zone)
            .bind(chrono::NaiveTime::parse_from_str(a, "%H:%M").unwrap())
            .bind(chrono::NaiveTime::parse_from_str(b, "%H:%M").unwrap())
            .bind(days)
            .fetch_one(&db)
            .await
            .unwrap()
        }
    };
    let all: Vec<i16> = (1..=7).collect();
    let cases = [
        // Berlin moves from +1 to +2 on Sunday 2031-03-30, so nine o'clock comes an hour earlier in UTC.
        (
            "2031-03-29T17:00:00Z",
            "Europe/Berlin",
            "09:00",
            "17:00",
            all.clone(),
            "2031-03-30T07:00:00Z",
        ),
        (
            "2031-03-28T17:00:00Z",
            "Europe/Berlin",
            "09:00",
            "17:00",
            vec![1],
            "2031-03-31T07:00:00Z",
        ),
        // And back on 2031-10-26.
        (
            "2031-10-25T16:00:00Z",
            "Europe/Berlin",
            "09:00",
            "17:00",
            all.clone(),
            "2031-10-26T08:00:00Z",
        ),
        // 02:00 to 03:00 does not exist that Sunday.
        (
            "2031-03-30T00:00:00Z",
            "Europe/Berlin",
            "02:00",
            "02:45",
            all.clone(),
            "2031-03-31T00:00:00Z",
        ),
        (
            "2031-03-30T00:00:00Z",
            "Europe/Berlin",
            "02:00",
            "02:45",
            vec![7],
            "2031-04-06T00:00:00Z",
        ),
        // 02:30 happens twice in October. Already open the first time means open.
        (
            "2031-10-26T00:30:00Z",
            "Europe/Berlin",
            "02:00",
            "02:45",
            all.clone(),
            "2031-10-26T00:30:00Z",
        ),
        (
            "2031-10-26T01:30:00Z",
            "Europe/Berlin",
            "02:00",
            "02:45",
            all.clone(),
            "2031-10-26T01:30:00Z",
        ),
        // The local weekday counts, not the UTC one. Tuesday evening UTC is Wednesday in Tokyo.
        (
            "2031-03-04T23:30:00Z",
            "Asia/Tokyo",
            "08:00",
            "18:00",
            vec![2],
            "2031-03-10T23:00:00Z",
        ),
        // The start is included and the end is not.
        (
            "2031-03-04T09:00:00Z",
            "UTC",
            "09:00",
            "17:00",
            all.clone(),
            "2031-03-04T09:00:00Z",
        ),
        (
            "2031-03-04T17:00:00Z",
            "UTC",
            "09:00",
            "17:00",
            all,
            "2031-03-05T09:00:00Z",
        ),
    ];
    for (start, zone, a, b, days, expected) in cases {
        assert_eq!(
            open(start, zone, a, b, days).await,
            Some(at(expected)),
            "{start} {zone} {a}"
        );
    }
}

#[sqlx::test]
async fn sending_hours_move_with_daylight_saving(db: PgPool) {
    // Planned as 09:00 winter time for both days. After the change that instant is 10:00 local.
    let c = Case::new(
        &db,
        "ok",
        &["2031-03-29T07:00:00Z", "2031-03-30T07:00:00Z"],
        json!({"time_zone":"Europe/Berlin","window_start":"09:00","window_end":"09:30"}),
    )
    .await;
    // Saturday opens at 08:00 UTC and Sunday at 07:00 UTC, which is only 23 hours later.
    tick(&db, at("2031-03-29T07:59:59Z")).await;
    assert_eq!(c.states().await, ["-", "-"]);
    drain(&db, at("2031-03-29T08:00:00Z")).await;
    assert_eq!(c.states().await, ["simulated", "-"]);
    // The change of clocks makes them 23 hours apart. That is close enough to the plan to keep Sunday's window.
    tick(&db, at("2031-03-30T06:59:59Z")).await;
    assert_eq!(c.states().await, ["simulated", "-"]);
    tick(&db, at("2031-03-30T07:00:00Z")).await;
    assert_eq!(c.states().await, ["simulated", "simulated_accepted"]);
}

#[sqlx::test]
async fn messages_minutes_apart_do_not_bunch_up_when_late(db: PgPool) {
    let c = Case::new(&db, "ok", &[DUE, "2031-03-04T09:20:00Z"], json!({})).await;
    let late = plus(DUE, 3 * 3600);
    tick(&db, late).await;
    tick(&db, late + chrono::Duration::minutes(9)).await;
    assert_eq!(c.states().await, ["simulated", "-"]);
    tick(&db, late + chrono::Duration::minutes(10)).await;
    assert_eq!(c.states().await, ["simulated", "simulated_accepted"]);
}

#[sqlx::test]
async fn nothing_goes_out_at_the_edge_of_a_window_or_after_stop_at(db: PgPool) {
    let c = Case::new(
        &db,
        "ok",
        &["2031-03-04T16:59:45Z"],
        json!({"window_start":"09:00","window_end":"17:00"}),
    )
    .await;
    for t in [
        "2031-03-04T16:59:45Z",
        "2031-03-04T17:00:00Z",
        "2031-03-04T18:00:00Z",
    ] {
        tick(&db, at(t)).await;
        assert_eq!(c.state().await, "-");
    }
    sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
        .execute(&db)
        .await
        .unwrap();
    let c = Case::new(&db, "ok", &[DUE], json!({"stop_at":"2031-03-04T09:00:10Z"})).await;
    tick(&db, at(DUE)).await;
    assert_eq!(
        (c.state().await, c.plan_state().await),
        ("-".into(), json!("active"))
    );
    tick(&db, plus(DUE, 10)).await;
    assert_eq!(
        (c.state().await, c.plan_state().await),
        ("-".into(), json!("stopped"))
    );
}

#[sqlx::test]
async fn an_ended_plan_is_final_and_recorded(db: PgPool) {
    let c = Case::one(&db, "ok").await;
    c.d.own(
        "inbound_record",
        json!({"contact_id":c.contact["id"],"body":"Later"}),
    )
    .await;
    tick(&db, plus(DUE, -86400)).await;
    assert_eq!(c.plan_state().await, "stopped");
    let h =
        c.d.ask("outreach_history", json!({"kind":"plan","id":c.plan["id"]}))
            .await;
    assert_eq!(
        (
            &h["versions"][0]["actor"],
            &h["versions"][0]["snapshot"]["status"]
        ),
        (&json!("Harksome delivery"), &json!("stopped"))
    );
    let resume = json!({"id":c.plan["id"],"version":2,"status":"active"});
    c.d.refused(&c.d.owner, "plan_save", resume).await;
}

#[sqlx::test]
async fn a_draft_is_not_ended_by_a_reply(db: PgPool) {
    let d = Desk::new(&db).await;
    let p = d.person("Robin").await;
    let s = d.sender("email", "desk@example.invalid").await;
    let (_, campaign) = d.campaign(&[&p]).await;
    let plan = d.plan(&campaign, &p, json!([touch(&s, DUE)])).await;
    d.own(
        "inbound_record",
        json!({"contact_id":p["id"],"body":"Hello"}),
    )
    .await;
    tick(&db, at(DUE)).await;
    assert_eq!(d.get(&plan).await["status"], "active");
    let issue = d.ask("delivery_issues", json!({})).await["issues"][0].take();
    assert_eq!(issue["reason"], "approval pending");
}

#[sqlx::test]
async fn simulated_rows_never_look_real_and_other_messages_are_unchanged(db: PgPool) {
    let c = Case::one(&db, "ok").await;
    let one_off =
        c.d.ask(
            "message_send",
            json!({"contact_id":c.contact["id"],"version":1,"subject":"Hi","body":"x"}),
        )
        .await;
    assert_eq!(one_off["status"], "pending");
    // The new states belong to the worker. A one-off message cannot enter them.
    for status in ["dispatching", "simulated_accepted", "failed", "unknown"] {
        let e = sqlx::query("UPDATE actions SET status=$1 WHERE id=$2")
            .bind(status)
            .bind(id(&one_off, "id").unwrap())
            .execute(&db)
            .await
            .unwrap_err();
        assert_eq!(
            e.as_database_error().unwrap().constraint(),
            Some("worker_status")
        );
    }
    // No status claims a real delivery, and no job can name a real provider.
    for status in ["delivered", "accepted", "sent"] {
        sqlx::query("UPDATE actions SET status=$1")
            .bind(status)
            .execute(&db)
            .await
            .unwrap_err();
    }
    tick(&db, at(DUE)).await;
    sqlx::query("UPDATE delivery_jobs SET provider='unipile'")
        .execute(&db)
        .await
        .unwrap_err();
    c.d.own(
        "approval_decide",
        json!({"id":one_off["id"],"approve":true}),
    )
    .await;
    let rows = c.d.ask("delivery_history", json!({})).await;
    for row in rows["deliveries"].as_array().unwrap() {
        assert_eq!(row["provider"], "simulation");
        assert!(row["status"].as_str().unwrap().starts_with("simulated"));
    }
    assert_eq!(
        c.d.ask("identity", json!({})).await["external_delivery"],
        false
    );
}

/// A provider that counts, to show what the loop does around shutdown.
struct Slow(Arc<AtomicUsize>, Arc<AtomicUsize>);
impl Provider for Slow {
    async fn send(&self, _: &Message) -> Answer {
        self.0.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(400)).await;
        self.1.fetch_add(1, Ordering::SeqCst);
        Answer::Accepted
    }
    async fn lookup(&self, _: Uuid) -> Answer {
        Answer::Accepted
    }
}
#[sqlx::test]
async fn stopping_finishes_the_message_in_hand_and_starts_no_other(db: PgPool) {
    let d = Desk::new(&db).await;
    let people = [d.person("Ada").await, d.person("Ben").await];
    let (_, campaign) = d.campaign(&people.iter().collect::<Vec<_>>()).await;
    for (i, p) in people.iter().enumerate() {
        let s = d.sender("email", &format!("desk{i}@example.invalid")).await;
        let plan = d.plan(&campaign, p, json!([touch(&s, DUE)])).await;
        d.approve(&plan).await;
    }
    let (started, finished) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let w = Worker {
        db: db.clone(),
        provider: Slow(started.clone(), finished.clone()),
        now: Some(at(DUE)),
        send_timeout: Duration::from_secs(5),
        health: WorkerHealth::new(),
    };
    let (stop, flag) = watch::channel(false);
    let turn = tokio::spawn(async move { w.tick(&flag).await });
    while started.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    stop.send(true).unwrap();
    turn.await.unwrap().unwrap();
    assert_eq!(
        (
            started.load(Ordering::SeqCst),
            finished.load(Ordering::SeqCst)
        ),
        (1, 1)
    );
    let states: Vec<String> = sqlx::query_scalar("SELECT status FROM actions")
        .fetch_all(&db)
        .await
        .unwrap();
    assert_eq!(states, ["simulated_accepted"]);
    // The loop itself returns promptly when told to stop while idle.
    let (stop, flag) = watch::channel(false);
    let health = WorkerHealth::new();
    let idle = tokio::spawn(work(db.clone(), flag, health.clone()));
    // Wait for the first database poll before timing idle shutdown.
    let deadline = Instant::now() + Duration::from_secs(5);
    while health.snapshot().successful_polls == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let live = health.snapshot();
    assert!(live.healthy && live.running && live.successful_polls >= 1);
    stop.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(2), idle)
        .await
        .unwrap()
        .unwrap();
    let ended = health.snapshot();
    assert!(!ended.healthy && !ended.running && ended.status == "stopped");
}

#[sqlx::test]
async fn delegated_permission_revocation_stops_dispatch(db: PgPool) {
    for change in [json!({"send_mode":"deny"}), json!({"enabled":false})] {
        sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
            .execute(&db)
            .await
            .unwrap();
        let c = Case::one(&db, "ok").await;
        let admin: Actor = sqlx::query_as(
            "INSERT INTO actors(workspace_id,name,key_hash,human,can_write,send_mode) VALUES($1,'Delegate',$2,false,true,'review') RETURNING *",
        )
        .bind(c.w)
        .bind(Uuid::new_v4().as_bytes().to_vec())
        .fetch_one(&db)
        .await
        .unwrap();
        c.d.own(
            "delegation_set",
            json!({"admin_id":admin.id,"agent_id":c.d.agent.id,"active":true}),
        )
        .await;
        let mut args = json!({"id":c.d.agent.id});
        args.as_object_mut()
            .unwrap()
            .extend(change.as_object().unwrap().clone());
        c.d.send(&admin, "agent_admin_set", args).await.unwrap();
        tick(&db, at(DUE)).await;
        assert_eq!((c.state().await.as_str(), c.sent().await), ("-", 0));
        let issue =
            c.d.send(&admin, "delivery_issues", json!({}))
                .await
                .unwrap()["issues"][0]
                .take();
        assert_eq!(issue["reason"], "approval invalidated");
    }
}

#[sqlx::test]
async fn non_email_recipient_change_stops_dispatch(db: PgPool) {
    let d = Desk::new(&db).await;
    let person = d.person("Robin").await;
    let updated = d
        .own(
            "contact_address_set",
            json!({"contact_id":person["id"],"version":1,"channel":"linkedin","address":"robin-1"}),
        )
        .await;
    let sender = d.sender("linkedin", "desk-li").await;
    let (_, campaign) = d.campaign(&[&person]).await;
    let plan = d
        .ask(
            "plan_save",
            json!({"campaign_id":campaign["id"],"contact_id":person["id"],"contact_version":updated["version"],
                "touches":[{"channel":"linkedin","sender_id":sender["id"],"body":"Hello","due_at":DUE}]}),
        )
        .await;
    d.approve(&plan).await;
    d.own(
        "contact_address_set",
        json!({"contact_id":person["id"],"version":updated["version"],"channel":"linkedin","address":"robin-2"}),
    )
    .await;
    tick(&db, at(DUE)).await;
    let state: Option<String> = sqlx::query_scalar("SELECT status FROM actions WHERE plan_id=$1")
        .bind(id(&plan, "id").unwrap())
        .fetch_optional(&db)
        .await
        .unwrap();
    assert_eq!(state, None);
    let issue = d.ask("delivery_issues", json!({})).await["issues"][0].take();
    assert_eq!(issue["reason"], "approval invalidated");
}

#[sqlx::test]
async fn owner_retry_enforces_current_limits_approvals_and_window_edge(db: PgPool) {
    let c = Case::new(
        &db,
        "refuse-once",
        &[DUE],
        json!({"window_start":"09:00","window_end":"17:00"}),
    )
    .await;
    drain(&db, at(DUE)).await;
    assert_eq!(c.state().await, "failed");

    // Known-failed messages cannot be marked delivered; owner must retry or skip.
    let err = c.resolve("delivered").await.unwrap_err().to_string();
    assert!(err.contains("Only an unknown delivery"), "{err}");

    // Daily limit blocks retry until raised (preserving plan approval).
    let lowered = c
        .change("sender_save", &c.sender, json!({"daily_limit":0}))
        .await;
    let err = c.resolve("retry").await.unwrap_err().to_string();
    assert!(err.contains("daily limit"), "{err}");
    c.change("sender_save", &lowered, json!({"daily_limit":5}))
        .await;

    // Paused campaign blocks retry until resumed.
    let paused = c
        .change("campaign_save", &c.campaign, json!({"status":"paused"}))
        .await;
    let err = c.resolve("retry").await.unwrap_err().to_string();
    assert!(err.contains("campaign paused"), "{err}");
    c.change("campaign_save", &paused, json!({"status":"active"}))
        .await;

    // Retrying 10 seconds before window close moves retry_at to the next opening so it is not missed.
    let edge = at("2031-03-04T16:59:50Z");
    let mut conn = db.acquire().await.unwrap();
    let shifted = retry_window(&mut conn, c.w, c.ids().1, edge).await.unwrap();
    assert_eq!(shifted, Some(at("2031-03-05T09:00:00Z")));

    c.resolve("retry").await.unwrap();
    sqlx::query("UPDATE delivery_jobs SET retry_at=$1,check_at=$2 WHERE retry_at IS NOT NULL")
        .bind(shifted)
        .bind(edge)
        .execute(&db)
        .await
        .unwrap();
    // Waiting overnight past 4 hours after edge does NOT mark the retry missed.
    tick(&db, edge).await;
    tick(&db, at("2031-03-04T21:30:00Z")).await;
    assert_eq!(c.state().await, "dispatching");
    drain(&db, at("2031-03-05T09:00:00Z")).await;
    assert_eq!((c.state().await, c.sent().await), ("simulated".into(), 1));
}

#[sqlx::test]
async fn delivery_check_after_tracking_ends_and_later_touches_counts_only_unsent(db: PgPool) {
    let next = "2031-03-05T09:00:00Z";
    let c = Case::new(&db, "unconfirmed", &[DUE, next], json!({})).await;
    drain(&db, at(DUE)).await;
    // Touch 1 is accepted (not confirmed); Touch 2 still goes out on day 2.
    let end = drain(&db, at(next)).await;
    assert_eq!(
        c.states().await,
        ["simulated_accepted", "simulated_accepted"]
    );
    // After 72 hours, tracking stops for both touches and the plan completes.
    for hour in 1..90 {
        tick(&db, end + chrono::Duration::hours(hour)).await;
    }
    assert_eq!(c.plan_state().await, "completed");
    // A late bounce on Touch 1 surfaces via delivery_check, and later_touches is 0 because Touch 2 already went out.
    let first_touch = c.ids().2;
    let first_action: Uuid =
        sqlx::query_scalar("SELECT id FROM actions WHERE workspace_id=$1 AND touch_id=$2")
            .bind(c.w)
            .bind(first_touch)
            .fetch_one(&db)
            .await
            .unwrap();
    sqlx::query("UPDATE simulated_messages SET mode='bounce' WHERE key=$1")
        .bind(first_touch)
        .execute(&db)
        .await
        .unwrap();
    c.d.ask("delivery_check", json!({"id":first_action})).await;
    tick(&db, end + chrono::Duration::hours(100)).await;
    let issue = c.issue().await;
    assert_eq!(
        (&issue["state"], &issue["reason"], &issue["later_touches"]),
        (&json!("failed"), &json!("simulated bounce"), &json!(0))
    );
}

#[sqlx::test]
async fn system_actor_cannot_be_assigned_a_goal(db: PgPool) {
    let c = Case::one(&db, "ok").await;
    tick(&db, at(DUE)).await;
    let ghost: Uuid = sqlx::query_scalar("SELECT actor_id FROM system_actors")
        .fetch_one(&db)
        .await
        .unwrap();
    c.d.refused(
        &c.d.owner,
        "goal_save",
        json!({"actor_id":ghost,"title":"Should fail"}),
    )
    .await;
}

#[sqlx::test]
async fn denied_agent_cannot_trigger_delivery_of_another_agents_paused_plan(db: PgPool) {
    let c = Case::one(&db, "ok").await;
    let denied: Actor = sqlx::query_as(
        "INSERT INTO actors(workspace_id,name,key_hash,human,can_write,send_mode) VALUES($1,'Denied',$2,false,true,'deny') RETURNING *",
    )
    .bind(c.w)
    .bind(Uuid::new_v4().as_bytes().to_vec())
    .fetch_one(&db)
    .await
    .unwrap();
    let paused_plan =
        c.d.ask(
            "plan_save",
            json!({"id":c.plan["id"],"version":c.plan["version"],"status":"paused"}),
        )
        .await;
    let paused_campaign =
        c.d.ask(
            "campaign_save",
            json!({"id":c.campaign["id"],"version":c.campaign["version"],"status":"paused"}),
        )
        .await;
    assert_eq!(
        c.d.refused(
            &denied,
            "plan_save",
            json!({"id":paused_plan["id"],"version":paused_plan["version"],"status":"active"})
        )
        .await,
        "Messaging denied"
    );
    assert_eq!(
        c.d.refused(
            &denied,
            "campaign_save",
            json!({"id":paused_campaign["id"],"version":paused_campaign["version"],"status":"active"})
        )
        .await,
        "Messaging denied"
    );
    tick(&db, at(DUE)).await;
    assert_eq!((c.state().await.as_str(), c.sent().await), ("-", 0));
    // Owner resuming both lets delivery proceed.
    c.change(
        "campaign_save",
        &paused_campaign,
        json!({"status":"active"}),
    )
    .await;
    c.change("plan_save", &paused_plan, json!({"status":"active"}))
        .await;
    tick(&db, at(DUE)).await;
    assert_eq!(
        (c.state().await.as_str(), c.sent().await),
        ("simulated_accepted", 1)
    );
}

#[sqlx::test]
async fn worker_health_tracks_observed_polls_long_turns_failures_and_stop(db: PgPool) {
    // 1. State-machine transitions across startup, long normal processing, transient/persistent failures, stalls and stop.
    let t0 = Instant::now();
    let h = WorkerHealth::new_at(t0);
    let s = h.snapshot_at(t0 + Duration::from_secs(1));
    assert_eq!(
        (s.healthy, s.status, s.successful_polls),
        (true, "starting", 0)
    );
    // Never started past grace -> stopped.
    let s = h.snapshot_at(t0 + STARTUP_GRACE);
    assert_eq!((s.healthy, s.status), (false, "stopped"));

    let guard = h.enter_at(t0);
    h.begin_turn_at(t0);
    assert_eq!(
        (
            h.snapshot_at(t0 + Duration::from_secs(5)).healthy,
            h.snapshot_at(t0 + Duration::from_secs(5)).status
        ),
        (true, "starting")
    );
    h.record_ok_at(t0 + Duration::from_secs(1), at(DUE));
    let s = h.snapshot_at(t0 + Duration::from_secs(2));
    assert_eq!(
        (
            s.healthy,
            s.status,
            s.running,
            s.successful_polls,
            s.consecutive_failures
        ),
        (true, "ok", true, 1, 0)
    );
    assert_eq!(s.last_poll_at, Some(at(DUE)));

    // Long normal processing turn (2+ minutes with per-item progress beats) does NOT flap unhealthy.
    h.begin_turn_at(t0 + Duration::from_secs(10));
    for step in [30_u64, 60, 90, 120] {
        h.beat_at(t0 + Duration::from_secs(step));
        let during = h.snapshot_at(t0 + Duration::from_secs(step + 20));
        assert_eq!((during.healthy, during.status), (true, "ok"), "step {step}");
    }
    // A hung turn that stops making progress past PROGRESS_STALE becomes unhealthy.
    let hung =
        h.snapshot_at(t0 + Duration::from_secs(120) + PROGRESS_STALE + Duration::from_secs(1));
    assert_eq!((hung.healthy, hung.status), (false, "stale"));

    // Recover from a normal poll, then test transient vs persistent failures.
    let t1 = t0 + Duration::from_secs(200);
    h.record_ok_at(t1, at(DUE));
    h.record_failure();
    let one = h.snapshot_at(t1 + Duration::from_secs(10));
    assert_eq!(
        (one.healthy, one.status, one.consecutive_failures),
        (true, "ok", 1)
    );
    h.record_failure();
    h.record_failure();
    let three = h.snapshot_at(t1 + Duration::from_secs(20));
    assert_eq!(
        (three.healthy, three.status, three.consecutive_failures),
        (false, "degraded", 3)
    );
    // A subsequent successful poll clears persistent failure state.
    let t2 = t1 + Duration::from_secs(30);
    h.record_ok_at(t2, at(DUE));
    let recovered = h.snapshot_at(t2 + Duration::from_secs(1));
    assert_eq!(
        (
            recovered.healthy,
            recovered.status,
            recovered.consecutive_failures,
            recovered.successful_polls
        ),
        (true, "ok", 0, 3)
    );
    // Idle stall past IDLE_STALE is detected.
    let idle_stale = h.snapshot_at(t2 + IDLE_STALE + Duration::from_secs(1));
    assert_eq!((idle_stale.healthy, idle_stale.status), (false, "stale"));

    // Dropping the run guard (normal stop, panic, or abort) marks the worker stopped immediately.
    drop(guard);
    let stopped = h.snapshot_at(t2 + Duration::from_secs(2));
    assert_eq!(
        (stopped.healthy, stopped.status, stopped.running),
        (false, "stopped", false)
    );

    // 2. Real spawned idle loop records observed polls and detects an aborted task immediately.
    let (_stop, flag) = watch::channel(false);
    let live_health = WorkerHealth::new();
    let handle = tokio::spawn(work(db.clone(), flag, live_health.clone()));
    let deadline = Instant::now() + Duration::from_secs(5);
    while live_health.snapshot().successful_polls == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let observed = live_health.snapshot();
    assert!(observed.healthy && observed.running && observed.status == "ok");
    assert!(observed.successful_polls >= 1 && observed.last_poll_at.is_some());
    handle.abort();
    let _ = handle.await;
    let crashed = live_health.snapshot();
    assert!(!crashed.healthy && !crashed.running && crashed.status == "stopped");
}

#[sqlx::test]
async fn subscription_opt_out_blocks_pre_plan_revised_plan_and_retries(db: PgPool) {
    // 1. No subscription rows at all is normal for non-newsletter outreach and must send.
    let c = Case::one(&db, "ok").await;
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM subscriptions")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(rows, 0);
    drain(&db, at(DUE)).await;
    assert_eq!((c.state().await, c.sent().await), ("simulated".into(), 1));

    // 2. An active subscription (subscribed = true) also sends normally.
    sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
        .execute(&db)
        .await
        .unwrap();
    let d = Desk::new(&db).await;
    let p = d
        .ask(
            "contact_create",
            json!({"name":"Robin","email":"robin+sim-ok@example.invalid"}),
        )
        .await;
    d.own(
        "subscription_set",
        json!({"contact_id":p["id"],"topic":"news","subscribed":true,"evidence":"Web form"}),
    )
    .await;
    let s = d.sender("email", "desk@example.invalid").await;
    let (_, campaign) = d.campaign(&[&p]).await;
    let plan = d.plan(&campaign, &p, json!([touch(&s, DUE)])).await;
    d.approve(&plan).await;
    drain(&db, at(DUE)).await;
    let status: String = sqlx::query_scalar("SELECT status FROM actions WHERE plan_id=$1")
        .bind(id(&plan, "id").unwrap())
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(status, "simulated");

    // 3. Explicit opt-out recorded BEFORE plan creation must block claim and stop the plan.
    sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
        .execute(&db)
        .await
        .unwrap();
    let d = Desk::new(&db).await;
    let p = d
        .ask(
            "contact_create",
            json!({"name":"Robin","email":"robin+sim-ok@example.invalid"}),
        )
        .await;
    d.ask(
        "subscription_set",
        json!({"contact_id":p["id"],"topic":"news","subscribed":false}),
    )
    .await;
    let s = d.sender("email", "desk@example.invalid").await;
    let (_, campaign) = d.campaign(&[&p]).await;
    let plan = d.plan(&campaign, &p, json!([touch(&s, DUE)])).await;
    // Unapproved draft is not ended early and never bypasses owner approval.
    tick(&db, at(DUE)).await;
    assert_eq!(d.get(&plan).await["status"], "active");
    let plan = d.approve(&plan).await;
    let (w, plan_id, touch_id) = (
        d.owner.workspace_id,
        id(&plan, "id").unwrap(),
        id(&plan["touches"][0], "id").unwrap(),
    );
    assert!(
        worker(&db, at(DUE))
            .claim(w, plan_id, touch_id)
            .await
            .unwrap()
            .is_none()
    );
    tick(&db, at(DUE)).await;
    assert_eq!(d.get(&plan).await["status"], "stopped");
    let sent: i64 = sqlx::query_scalar("SELECT coalesce(sum(sent),0) FROM simulated_messages")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(sent, 0);
    // Re-subscribing later does not auto-resurrect a stopped plan.
    d.own(
        "subscription_set",
        json!({"contact_id":p["id"],"topic":"news","subscribed":true,"evidence":"Later opt-in"}),
    )
    .await;
    tick(&db, plus(DUE, 60)).await;
    assert_eq!(d.get(&plan).await["status"], "stopped");
    d.refused(
        &d.owner,
        "plan_save",
        json!({"id":plan["id"],"version":2,"status":"active"}),
    )
    .await;

    // 4. An opt-out cannot be erased by saving and approving a newer plan version (even if subscribed to another topic).
    sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
        .execute(&db)
        .await
        .unwrap();
    let d = Desk::new(&db).await;
    let p = d
        .ask(
            "contact_create",
            json!({"name":"Robin","email":"robin+sim-ok@example.invalid"}),
        )
        .await;
    let s = d.sender("email", "desk@example.invalid").await;
    let (_, campaign) = d.campaign(&[&p]).await;
    let v1 = d.plan(&campaign, &p, json!([touch(&s, DUE)])).await;
    d.ask(
        "subscription_set",
        json!({"contact_id":p["id"],"topic":"news","subscribed":false}),
    )
    .await;
    d.own(
        "subscription_set",
        json!({"contact_id":p["id"],"topic":"updates","subscribed":true,"evidence":"Web"}),
    )
    .await;
    let v2 = d
        .ask(
            "plan_save",
            json!({"id":v1["id"],"version":1,"contact_version":1,"touches":[touch(&s, DUE)]}),
        )
        .await;
    let v2 = d.approve(&v2).await;
    let (w, plan_id, touch_id) = (
        d.owner.workspace_id,
        id(&v2, "id").unwrap(),
        id(&v2["touches"][0], "id").unwrap(),
    );
    assert!(
        worker(&db, at(DUE))
            .claim(w, plan_id, touch_id)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(d.get(&v2).await["status"], "stopped");
    let sent: i64 = sqlx::query_scalar("SELECT coalesce(sum(sent),0) FROM simulated_messages")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(sent, 0);

    // 5. Re-subscribing after a post-approval opt-out does not auto-resurrect the approved version,
    //    whereas a fresh plan saved and approved AFTER owner re-subscription does send.
    sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
        .execute(&db)
        .await
        .unwrap();
    let c = Case::one(&db, "ok").await;
    c.d.ask(
        "subscription_set",
        json!({"contact_id":c.contact["id"],"topic":"news","subscribed":false}),
    )
    .await;
    c.d.own(
        "subscription_set",
        json!({"contact_id":c.contact["id"],"topic":"news","subscribed":true,"evidence":"Re-opted"}),
    )
    .await;
    tick(&db, at(DUE)).await;
    assert_eq!(
        (c.plan_state().await, c.state().await, c.sent().await),
        (json!("stopped"), "-".into(), 0)
    );
    let (_, fresh_campaign) = c.d.campaign(&[&c.contact]).await;
    let fresh_plan =
        c.d.plan(&fresh_campaign, &c.contact, json!([touch(&c.sender, DUE)]))
            .await;
    c.d.approve(&fresh_plan).await;
    drain(&db, at(DUE)).await;
    assert_eq!(c.sent().await, 1);

    // 6. Opt-out stops automatic retries after a lost send.
    sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
        .execute(&db)
        .await
        .unwrap();
    let c = Case::one(&db, "lost").await;
    tick(&db, at(DUE)).await;
    assert_eq!(c.state().await, "dispatching");
    c.d.ask(
        "subscription_set",
        json!({"contact_id":c.contact["id"],"topic":"news","subscribed":false}),
    )
    .await;
    drain(&db, plus(DUE, 60)).await;
    assert_eq!(
        (c.plan_state().await, c.state().await, c.sent().await),
        (json!("stopped"), "failed".into(), 0)
    );
    assert_eq!(c.issue().await, Value::Null);

    // 7. Opt-out refuses owner retry immediately AND blocks a queued owner retry before resend.
    sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
        .execute(&db)
        .await
        .unwrap();
    let c = Case::one(&db, "refuse-once").await;
    drain(&db, at(DUE)).await;
    assert_eq!(c.state().await, "failed");
    c.d.ask(
        "subscription_set",
        json!({"contact_id":c.contact["id"],"topic":"news","subscribed":false}),
    )
    .await;
    let err = c.resolve("retry").await.unwrap_err().to_string();
    assert!(err.contains("plan stopped"), "{err}");
    assert_eq!(c.sent().await, 0);

    sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
        .execute(&db)
        .await
        .unwrap();
    let c = Case::one(&db, "refuse-once").await;
    let now = drain(&db, at(DUE)).await;
    c.resolve("retry").await.unwrap();
    c.retried(now).await;
    // Contact opts out after the owner queued the retry, before the worker executes it.
    c.d.ask(
        "subscription_set",
        json!({"contact_id":c.contact["id"],"topic":"news","subscribed":false}),
    )
    .await;
    drain(&db, now).await;
    assert_eq!(
        (c.plan_state().await, c.state().await, c.sent().await),
        (json!("stopped"), "failed".into(), 0)
    );
}

#[sqlx::test]
async fn address_change_invalidates_newsletter_without_triggering_opt_out(db: PgPool) {
    let next = "2031-03-05T09:00:00Z";

    // 1. Subscribe to "news", approve 2-touch plan, accept touch 1, correct email:
    //    newsletter opt-in is invalidated, tick keeps plan active with approval invalidated,
    //    and revising + approving v2 sends touch 2 once and completes the plan.
    let c = Case::new(&db, "ok", &[DUE, next], json!({})).await;
    c.d.own(
        "subscription_set",
        json!({"contact_id":c.contact["id"],"topic":"news","subscribed":true,"evidence":"Web form"}),
    )
    .await;
    assert_eq!(
        c.d.ask("newsletter_audience", json!({"topic":"news"}))
            .await["eligible"],
        1
    );
    tick(&db, at(DUE)).await;
    assert_eq!(c.states().await, ["simulated_accepted", "-"]);
    let updated = c
        .change(
            "contact_update",
            &c.contact,
            json!({"email":"robin-corrected+sim-ok@example.invalid"}),
        )
        .await;
    assert_eq!(
        c.d.ask("newsletter_audience", json!({"topic":"news"}))
            .await["eligible"],
        0
    );
    tick(&db, plus(DUE, 31)).await;
    let plan_after_email = c.d.get(&c.plan).await;
    assert_eq!(
        (&plan_after_email["status"], &plan_after_email["approval"]),
        (&json!("active"), &json!("invalidated"))
    );
    assert_eq!(
        (c.states().await, c.sent().await),
        (vec!["simulated".into(), "-".into()], 1)
    );
    let revised =
        c.d.ask(
            "plan_save",
            json!({
                "id": plan_after_email["id"],
                "version": plan_after_email["version"],
                "contact_version": updated["version"],
                "touches": [touch(&c.sender, next)]
            }),
        )
        .await;
    c.d.approve(&revised).await;
    drain(&db, at(next)).await;
    assert_eq!(
        (c.states().await, c.plan_state().await, c.sent().await),
        (
            vec!["simulated".into(), "simulated".into()],
            json!("completed"),
            2
        )
    );
    let history =
        c.d.ask("delivery_history", json!({"plan_id":c.plan["id"]}))
            .await["deliveries"]
            .take();
    let second = history
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["recipient"] == "robin-corrected+sim-ok@example.invalid")
        .unwrap();
    assert_eq!(
        (&second["status"], &second["attempts"]),
        (&json!("simulated"), &json!(1))
    );

    // 2. Prior explicit unsubscribe survives an email change (while positive opt-ins on other topics are removed)
    //    and still stops delivery.
    sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
        .execute(&db)
        .await
        .unwrap();
    let d = Desk::new(&db).await;
    let contact = d
        .ask(
            "contact_create",
            json!({"name":"Robin","email":"robin-old+sim-ok@example.invalid"}),
        )
        .await;
    d.own(
        "subscription_set",
        json!({"contact_id":contact["id"],"topic":"news","subscribed":true,"evidence":"Web form"}),
    )
    .await;
    d.ask(
        "subscription_set",
        json!({"contact_id":contact["id"],"topic":"updates","subscribed":false}),
    )
    .await;
    let updated = d
        .own(
            "contact_update",
            json!({"id":contact["id"],"version":contact["version"],"email":"robin-new+sim-ok@example.invalid"}),
        )
        .await;
    assert_eq!(
        d.ask("newsletter_audience", json!({"topic":"news"})).await["eligible"],
        0
    );
    let sender = d.sender("email", "desk@example.invalid").await;
    let (_, campaign) = d.campaign(&[&updated]).await;
    let plan = d
        .plan(&campaign, &updated, json!([touch(&sender, DUE)]))
        .await;
    d.approve(&plan).await;
    tick(&db, at(DUE)).await;
    assert_eq!(d.get(&plan).await["status"], "stopped");
    let sent: i64 = sqlx::query_scalar("SELECT coalesce(sum(sent),0) FROM simulated_messages")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(sent, 0);

    // 3. Repeating the flow with an explicit unsubscribe after email correction still stops the revised plan.
    sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
        .execute(&db)
        .await
        .unwrap();
    let c = Case::new(&db, "ok", &[DUE, next], json!({})).await;
    c.d.own(
        "subscription_set",
        json!({"contact_id":c.contact["id"],"topic":"news","subscribed":true,"evidence":"Web form"}),
    )
    .await;
    tick(&db, at(DUE)).await;
    let updated = c
        .change(
            "contact_update",
            &c.contact,
            json!({"email":"robin-unsub+sim-ok@example.invalid"}),
        )
        .await;
    c.d.ask(
        "subscription_set",
        json!({"contact_id":c.contact["id"],"topic":"news","subscribed":false}),
    )
    .await;
    tick(&db, plus(DUE, 31)).await;
    let current = c.d.get(&c.plan).await;
    // The explicit opt-out already stopped v1, so touch 2 cannot send.
    assert_eq!(
        (current["status"].clone(), c.states().await, c.sent().await),
        (json!("stopped"), vec!["simulated".into(), "-".into()], 1)
    );
    // Even if a fresh plan is created and approved for the corrected address, the explicit unsubscribe stops it.
    let (_, campaign2) = c.d.campaign(&[&updated]).await;
    let fresh =
        c.d.plan(&campaign2, &updated, json!([touch(&c.sender, next)]))
            .await;
    c.d.approve(&fresh).await;
    tick(&db, at(next)).await;
    assert_eq!(
        (c.d.get(&fresh).await["status"].clone(), c.sent().await),
        (json!("stopped"), 1)
    );

    // 4. Legacy database rows previously reset by `UPDATE subscriptions SET subscribed=false` (without a
    //    `subscription.changed` opt-out event) still keep newsletter opt-in disabled without blocking delivery.
    sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
        .execute(&db)
        .await
        .unwrap();
    let c = Case::new(&db, "ok", &[DUE, next], json!({})).await;
    c.d.own(
        "subscription_set",
        json!({"contact_id":c.contact["id"],"topic":"news","subscribed":true,"evidence":"Web form"}),
    )
    .await;
    tick(&db, at(DUE)).await;
    let updated = c
        .change(
            "contact_update",
            &c.contact,
            json!({"email":"robin-legacy+sim-ok@example.invalid"}),
        )
        .await;
    // Simulate a pre-existing DB row left by the previous release's UPDATE-to-false behavior.
    sqlx::query("INSERT INTO subscriptions(workspace_id,contact_id,topic,subscribed,evidence) VALUES($1,$2,'news',false,'Web form')")
        .bind(c.w)
        .bind(id(&c.contact, "id").unwrap())
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(
        c.d.ask("newsletter_audience", json!({"topic":"news"}))
            .await["eligible"],
        0
    );
    tick(&db, plus(DUE, 31)).await;
    let plan_after_email = c.d.get(&c.plan).await;
    assert_eq!(
        (&plan_after_email["status"], &plan_after_email["approval"]),
        (&json!("active"), &json!("invalidated"))
    );
    let revised =
        c.d.ask(
            "plan_save",
            json!({
                "id": plan_after_email["id"],
                "version": plan_after_email["version"],
                "contact_version": updated["version"],
                "touches": [touch(&c.sender, next)]
            }),
        )
        .await;
    c.d.approve(&revised).await;
    drain(&db, at(next)).await;
    assert_eq!(
        (c.states().await, c.plan_state().await, c.sent().await),
        (
            vec!["simulated".into(), "simulated".into()],
            json!("completed"),
            2
        )
    );
}

/// Custom provider that accepts once and then refuses with an arbitrary non-"bounce" message.
struct AcceptThenRefuse {
    sent: Arc<AtomicUsize>,
    reason: &'static str,
}
impl Provider for AcceptThenRefuse {
    async fn send(&self, _: &Message) -> Answer {
        self.sent.fetch_add(1, Ordering::SeqCst);
        Answer::Accepted
    }
    async fn lookup(&self, _: Uuid) -> Answer {
        Answer::Refused(self.reason.into())
    }
}

#[sqlx::test]
async fn stop_on_bounce_stops_follow_ups_even_after_owner_skip(db: PgPool) {
    let next = "2031-03-05T09:00:00Z";

    // 1. With stop_on: ["bounce"], accepted-then-refused immediately stops the plan and blocks touch 2 even after Skip.
    let c = Case::new(&db, "bounce", &[DUE, next], json!({"stop_on":["bounce"]})).await;
    drain(&db, at(DUE)).await;
    assert_eq!(c.states().await, ["failed", "-"]);
    assert_eq!(c.plan_state().await, "stopped");
    assert_eq!(c.issue().await["reason"], "simulated bounce");
    let events = c.d.ask("events_since", json!({"limit":100})).await;
    let stopped = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "plan.stopped")
        .unwrap();
    assert_eq!(stopped["detail"]["reason"], "bounce");
    // Owner cannot retry a touch on a bounce-stopped plan.
    let err = c.resolve("retry").await.unwrap_err().to_string();
    assert!(err.contains("plan stopped"), "{err}");
    // Owner Skip clears the issue, but follow-up touch 2 still never goes out.
    c.resolve("not_delivered").await.unwrap();
    assert_eq!(c.issue().await, Value::Null);
    drain(&db, at(next)).await;
    assert_eq!(
        (c.states().await, c.plan_state().await, c.sent().await),
        (vec!["failed".into(), "-".into()], json!("stopped"), 1)
    );

    // 2. Even if an owner Skips before OVER runs (overwriting delivery_jobs.reason), bounce events still stop
    //    both a 2-touch plan (blocking touch 2) and a 1-touch plan (stopped as bounce, never completed).
    for dues in [&[DUE, next][..], &[DUE][..]] {
        sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
            .execute(&db)
            .await
            .unwrap();
        let c = Case::new(&db, "bounce", dues, json!({"stop_on":["bounce"]})).await;
        drain(&db, at(DUE)).await;
        // Simulate a pre-settle state where the plan is still active when owner Skips.
        sqlx::query("UPDATE outreach_plans SET status='active' WHERE id=$1")
            .bind(c.ids().1)
            .execute(&db)
            .await
            .unwrap();
        c.resolve("not_delivered").await.unwrap();
        drain(&db, at(next)).await;
        let expected_states: Vec<String> = if dues.len() == 2 {
            vec!["failed".into(), "-".into()]
        } else {
            vec!["failed".into()]
        };
        assert_eq!(
            (c.states().await, c.plan_state().await, c.sent().await),
            (expected_states, json!("stopped"), 1)
        );
    }

    // 3. A custom provider returning Accepted then Refused("550 5.1.1 user unknown") is detected as a bounce.
    sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
        .execute(&db)
        .await
        .unwrap();
    let c = Case::new(&db, "ok", &[DUE, next], json!({"stop_on":["bounce"]})).await;
    let count = Arc::new(AtomicUsize::new(0));
    let (_stop, flag) = watch::channel(false);
    for t in [at(DUE), plus(DUE, 31)] {
        Worker {
            db: db.clone(),
            provider: AcceptThenRefuse {
                sent: count.clone(),
                reason: "550 5.1.1 user unknown",
            },
            now: Some(t),
            send_timeout: Duration::from_secs(1),
            health: WorkerHealth::new(),
        }
        .tick(&flag)
        .await
        .unwrap();
    }
    assert_eq!(
        (c.states().await, c.plan_state().await),
        (vec!["failed".into(), "-".into()], json!("stopped"))
    );
    c.resolve("not_delivered").await.unwrap();
    Worker {
        db: db.clone(),
        provider: AcceptThenRefuse {
            sent: count.clone(),
            reason: "550 5.1.1 user unknown",
        },
        now: Some(at(next)),
        send_timeout: Duration::from_secs(1),
        health: WorkerHealth::new(),
    }
    .tick(&flag)
    .await
    .unwrap();
    assert_eq!(
        (c.states().await, count.load(Ordering::SeqCst)),
        (vec!["failed".into(), "-".into()], 1)
    );

    // 4. Without "bounce" in stop_on, owner Skip lets touch 2 continue.
    sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
        .execute(&db)
        .await
        .unwrap();
    let c = Case::new(&db, "bounce", &[DUE, next], json!({})).await;
    drain(&db, at(DUE)).await;
    assert_eq!(c.plan_state().await, "active");
    c.resolve("not_delivered").await.unwrap();
    tick(&db, at(next)).await;
    assert_eq!(c.states().await, ["failed", "simulated_accepted"]);

    // 5. With stop_on: ["bounce"], an immediate send refusal (never accepted) is not a bounce, so Skip still continues.
    sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
        .execute(&db)
        .await
        .unwrap();
    let c = Case::new(&db, "refuse", &[DUE, next], json!({"stop_on":["bounce"]})).await;
    drain(&db, at(DUE)).await;
    assert_eq!(c.plan_state().await, "active");
    c.resolve("not_delivered").await.unwrap();
    tick(&db, at(next)).await;
    // Touch 2 ran and was immediately refused by the `refuse` simulator (not left unsent "-").
    assert_eq!(c.states().await, ["failed", "failed"]);
    assert_eq!(c.plan_state().await, "active");
}

#[sqlx::test]
async fn earlier_revision_bounce_does_not_restop_or_block_completion_of_revised_plan(db: PgPool) {
    let next = "2031-03-05T09:00:00Z";

    // 1. stop_on: ["bounce"], touch 1 accepted then refused, owner skips it, corrects address, revises active plan
    //    and approves: touch 2 sends to the corrected address and the revised plan completes.
    let c = Case::new(&db, "bounce", &[DUE, next], json!({"stop_on":["bounce"]})).await;
    drain(&db, at(DUE)).await;
    assert_eq!(
        (c.states().await, c.plan_state().await),
        (vec!["failed".into(), "-".into()], json!("stopped"))
    );
    // Simulate revising an active plan (e.g. before settle or reopened active) after skipping the bounced touch 1.
    sqlx::query("UPDATE outreach_plans SET status='active' WHERE id=$1")
        .bind(c.ids().1)
        .execute(&db)
        .await
        .unwrap();
    c.resolve("not_delivered").await.unwrap();
    let updated = c
        .change(
            "contact_update",
            &c.contact,
            json!({"email":"robin+sim-ok@example.invalid"}),
        )
        .await;
    let current = c.d.get(&c.plan).await;
    let revised =
        c.d.ask(
            "plan_save",
            json!({
                "id": current["id"],
                "version": current["version"],
                "contact_version": updated["version"],
                "stop_on": ["bounce"],
                "touches": [touch(&c.sender, next)]
            }),
        )
        .await;
    c.d.approve(&revised).await;
    drain(&db, at(next)).await;
    assert_eq!(
        (c.states().await, c.plan_state().await, c.sent().await),
        (
            vec!["failed".into(), "simulated".into()],
            json!("completed"),
            2
        )
    );

    // 2. Pure API flow: touch 1 accepted under v1 (stop_on: ["bounce"]), address corrected & active plan revised to v2
    //    before v1's async bounce arrives, then owner skips touch 1 and approves v2. v1's late bounce must not stop v2.
    sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
        .execute(&db)
        .await
        .unwrap();
    let c = Case::new(&db, "bounce", &[DUE, next], json!({"stop_on":["bounce"]})).await;
    tick(&db, at(DUE)).await;
    assert_eq!(c.states().await, ["simulated_accepted", "-"]);
    let updated = c
        .change(
            "contact_update",
            &c.contact,
            json!({"email":"robin+sim-ok@example.invalid"}),
        )
        .await;
    let revised =
        c.d.ask(
            "plan_save",
            json!({
                "id": c.plan["id"],
                "version": c.plan["version"],
                "contact_version": updated["version"],
                "stop_on": ["bounce"],
                "touches": [touch(&c.sender, next)]
            }),
        )
        .await;
    // Touch 1's bounce arrives after v2 was saved (while v2 is still pending approval).
    tick(&db, plus(DUE, 31)).await;
    assert_eq!(
        (c.states().await, c.plan_state().await),
        (vec!["failed".into(), "-".into()], json!("active"))
    );
    c.resolve("not_delivered").await.unwrap();
    c.d.approve(&revised).await;
    drain(&db, at(next)).await;
    assert_eq!(
        (c.states().await, c.plan_state().await, c.sent().await),
        (
            vec!["failed".into(), "simulated".into()],
            json!("completed"),
            2
        )
    );

    // 3. Pure API flow: v1 without stop_on bounce bounces, owner skips touch 1, corrects address, revises active plan
    //    adding stop_on: ["bounce"] and approves. Earlier v1 bounce must not stop or block completion of v2.
    sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
        .execute(&db)
        .await
        .unwrap();
    let c = Case::new(&db, "bounce", &[DUE, next], json!({})).await;
    drain(&db, at(DUE)).await;
    assert_eq!(
        (c.states().await, c.plan_state().await),
        (vec!["failed".into(), "-".into()], json!("active"))
    );
    c.resolve("not_delivered").await.unwrap();
    let updated = c
        .change(
            "contact_update",
            &c.contact,
            json!({"email":"robin+sim-ok@example.invalid"}),
        )
        .await;
    let revised =
        c.d.ask(
            "plan_save",
            json!({
                "id": c.plan["id"],
                "version": c.plan["version"],
                "contact_version": updated["version"],
                "stop_on": ["bounce"],
                "touches": [touch(&c.sender, next)]
            }),
        )
        .await;
    c.d.approve(&revised).await;
    drain(&db, at(next)).await;
    assert_eq!(
        (c.states().await, c.plan_state().await, c.sent().await),
        (
            vec!["failed".into(), "simulated".into()],
            json!("completed"),
            2
        )
    );

    // 4. Delayed bounce after revising only touch 2 body (recipient UNCHANGED) MUST stop the plan even after owner Skip.
    sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
        .execute(&db)
        .await
        .unwrap();
    let c = Case::new(&db, "bounce", &[DUE, next], json!({"stop_on":["bounce"]})).await;
    tick(&db, at(DUE)).await;
    assert_eq!(c.states().await, ["simulated_accepted", "-"]);
    // Revise only touch 2's body and re-approve while the recipient address remains unchanged.
    let revised =
        c.d.ask(
            "plan_save",
            json!({
                "id": c.plan["id"],
                "version": c.plan["version"],
                "contact_version": c.contact["version"],
                "stop_on": ["bounce"],
                "touches": [{
                    "channel": "email",
                    "sender_id": c.sender["id"],
                    "subject": "Question",
                    "body": "Edited touch 2 body",
                    "due_at": next
                }]
            }),
        )
        .await;
    c.d.approve(&revised).await;
    // 31s later, touch 1's delayed bounce arrives against the still-unchanged address.
    tick(&db, plus(DUE, 31)).await;
    assert_eq!(
        (c.states().await, c.plan_state().await, c.sent().await),
        (vec!["failed".into(), "-".into()], json!("stopped"), 1)
    );
    // Even if an owner skips touch 1 (both post-settle and pre-settle), touch 2 must not send.
    c.resolve("not_delivered").await.unwrap();
    drain(&db, at(next)).await;
    assert_eq!(
        (c.states().await, c.plan_state().await, c.sent().await),
        (vec!["failed".into(), "-".into()], json!("stopped"), 1)
    );
    // Also verify pre-settle Skip (plan active when Skip happens) still stops rather than sending touch 2.
    sqlx::query("UPDATE outreach_plans SET status='active' WHERE id=$1")
        .bind(c.ids().1)
        .execute(&db)
        .await
        .unwrap();
    drain(&db, at(next)).await;
    assert_eq!(
        (c.states().await, c.plan_state().await, c.sent().await),
        (vec!["failed".into(), "-".into()], json!("stopped"), 1)
    );

    // 5. Cross-plan delayed bounce (plans A and B for the same contact, both stop_on: ["bounce"]):
    //    - Same address: A's bounce stops B.
    //    - Changed address: A's delayed old-address bounce arriving after correcting the email and revising/approving B
    //      leaves B active so B delivers to the corrected address and completes.
    sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
        .execute(&db)
        .await
        .unwrap();
    let d = Desk::new(&db).await;
    let contact = d
        .ask(
            "contact_create",
            json!({"name":"Robin","email":"robin+sim-bounce@example.invalid"}),
        )
        .await;
    let sender = d.sender("email", "desk@example.invalid").await;
    let (_, camp_a) = d.campaign(&[&contact]).await;
    let (_, camp_b) = d.campaign(&[&contact]).await;
    let plan_a = d
        .ask(
            "plan_save",
            json!({"campaign_id":camp_a["id"],"contact_id":contact["id"],"contact_version":1,"stop_on":["bounce"],"touches":[touch(&sender, DUE)]}),
        )
        .await;
    let plan_b = d
        .ask(
            "plan_save",
            json!({"campaign_id":camp_b["id"],"contact_id":contact["id"],"contact_version":1,"stop_on":["bounce"],"touches":[touch(&sender, next)]}),
        )
        .await;
    d.approve(&plan_a).await;
    d.approve(&plan_b).await;
    // Same address: A's touch bounces and stops both A and B.
    drain(&db, at(DUE)).await;
    assert_eq!(
        (
            d.get(&plan_a).await["status"].clone(),
            d.get(&plan_b).await["status"].clone()
        ),
        (json!("stopped"), json!("stopped"))
    );
    drain(&db, at(next)).await;
    let sent: i64 = sqlx::query_scalar("SELECT coalesce(sum(sent),0) FROM simulated_messages")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(sent, 1);

    // Changed address: A's touch is accepted under the old bouncing email; owner corrects email and revises/approves B
    // before A's delayed bounce arrives. A's old-address bounce must not stop B.
    sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
        .execute(&db)
        .await
        .unwrap();
    let d = Desk::new(&db).await;
    let contact = d
        .ask(
            "contact_create",
            json!({"name":"Robin","email":"robin+sim-bounce@example.invalid"}),
        )
        .await;
    let sender = d.sender("email", "desk@example.invalid").await;
    let (_, camp_a) = d.campaign(&[&contact]).await;
    let (_, camp_b) = d.campaign(&[&contact]).await;
    let plan_a = d
        .ask(
            "plan_save",
            json!({"campaign_id":camp_a["id"],"contact_id":contact["id"],"contact_version":1,"stop_on":["bounce"],"touches":[touch(&sender, DUE)]}),
        )
        .await;
    let plan_b = d
        .ask(
            "plan_save",
            json!({"campaign_id":camp_b["id"],"contact_id":contact["id"],"contact_version":1,"stop_on":["bounce"],"touches":[touch(&sender, next)]}),
        )
        .await;
    d.approve(&plan_a).await;
    d.approve(&plan_b).await;
    // A's touch is accepted under the old address.
    tick(&db, at(DUE)).await;
    // Owner fixes email and revises/approves B before A's delayed bounce lands.
    let updated = d
        .own(
            "contact_update",
            json!({"id":contact["id"],"version":1,"email":"robin+sim-ok@example.invalid"}),
        )
        .await;
    let plan_b = d
        .ask(
            "plan_save",
            json!({"id":plan_b["id"],"version":plan_b["version"],"contact_version":updated["version"],"stop_on":["bounce"],"touches":[touch(&sender, next)]}),
        )
        .await;
    d.approve(&plan_b).await;
    // 31s later, A's delayed bounce for the old address arrives. A stops, B stays active.
    tick(&db, plus(DUE, 31)).await;
    assert_eq!(
        (
            d.get(&plan_a).await["status"].clone(),
            d.get(&plan_b).await["status"].clone()
        ),
        (json!("stopped"), json!("active"))
    );
    // At B's due time, B delivers to the corrected address and completes.
    drain(&db, at(next)).await;
    assert_eq!(d.get(&plan_b).await["status"], "completed");
    let sent: i64 = sqlx::query_scalar("SELECT coalesce(sum(sent),0) FROM simulated_messages")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(sent, 2);
}

#[sqlx::test]
async fn closing_boundary_recomputes_next_viable_opening_and_preserves_grace(db: PgPool) {
    let business = json!({"window_start":"09:00","window_end":"17:00","weekdays":[1,2,3,4,5]});

    // 1. 16:59:45 in 09:00-17:00 defers overnight instead of becoming missed (Tue -> Wed).
    let c = Case::new(&db, "ok", &["2031-03-04T16:59:45Z"], business.clone()).await;
    for t in [
        "2031-03-04T16:59:45Z",
        "2031-03-04T17:00:00Z",
        "2031-03-04T22:00:00Z",
        "2031-03-05T08:59:59Z",
    ] {
        tick(&db, at(t)).await;
        assert_eq!(
            (c.state().await, c.issue().await),
            ("-".into(), Value::Null),
            "{t}"
        );
    }
    drain(&db, at("2031-03-05T09:00:00Z")).await;
    assert_eq!((c.state().await, c.sent().await), ("simulated".into(), 1));

    // 2. Friday 16:59:45 -> Monday 09:00:00, with a 4-hour grace window on Monday (not indefinite).
    for (resume, expected) in [
        ("2031-03-10T09:00:00Z", "simulated_accepted"),
        ("2031-03-10T13:00:00Z", "simulated_accepted"),
        ("2031-03-10T13:00:01Z", "-"),
    ] {
        sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
            .execute(&db)
            .await
            .unwrap();
        let c = Case::new(&db, "ok", &["2031-03-07T16:59:45Z"], business.clone()).await;
        for t in [
            "2031-03-07T16:59:45Z",
            "2031-03-08T12:00:00Z",
            "2031-03-09T12:00:00Z",
        ] {
            tick(&db, at(t)).await;
            assert_eq!(
                (c.state().await, c.issue().await),
                ("-".into(), Value::Null),
                "{t}"
            );
        }
        tick(&db, at(resume)).await;
        assert_eq!(c.state().await, expected, "{resume}");
        if expected == "-" {
            assert_eq!(c.issue().await["reason"], "missed");
        }
    }

    // 3. Pacing near Friday close: 3 contacts on one sender due at 16:58:00. Two go out Friday, third waits for Monday.
    sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
        .execute(&db)
        .await
        .unwrap();
    let d = Desk::new(&db).await;
    let s = d.sender("email", "desk@example.invalid").await;
    let people = [
        d.person("Ada").await,
        d.person("Ben").await,
        d.person("Cam").await,
    ];
    let (_, campaign) = d.campaign(&people.iter().collect::<Vec<_>>()).await;
    for p in &people {
        let plan = d
            .ask(
                "plan_save",
                json!({"campaign_id":campaign["id"],"contact_id":p["id"],"contact_version":1,
                    "window_start":"09:00","window_end":"17:00","weekdays":[1,2,3,4,5],
                    "touches":[touch(&s, "2031-03-07T16:58:00Z")]}),
            )
            .await;
        d.approve(&plan).await;
    }
    let count = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM actions WHERE touch_id IS NOT NULL")
            .fetch_one(&db)
            .await
            .unwrap()
    };
    tick(&db, at("2031-03-07T16:58:00Z")).await;
    assert_eq!(count().await, 1);
    tick(&db, at("2031-03-07T16:59:00Z")).await;
    assert_eq!(count().await, 2);
    // Across close and the weekend, the paced third touch is waiting, not missed.
    for t in [
        "2031-03-07T16:59:30Z",
        "2031-03-07T17:00:00Z",
        "2031-03-08T12:00:00Z",
    ] {
        tick(&db, at(t)).await;
        assert_eq!(count().await, 2, "{t}");
        assert_eq!(
            d.ask("delivery_issues", json!({})).await["issues"]
                .as_array()
                .unwrap()
                .len(),
            0,
            "{t}"
        );
    }
    tick(&db, at("2031-03-10T09:00:00Z")).await;
    assert_eq!(count().await, 3);

    // 4. Recovery from downtime across Friday close preserves only unused grace (15:00 -> 16:59:30 used, 2h00m30s left on Mon).
    for (resume, expected) in [
        ("2031-03-10T09:00:00Z", "simulated_accepted"),
        ("2031-03-10T11:00:30Z", "simulated_accepted"),
        ("2031-03-10T11:00:31Z", "-"),
        ("2031-03-11T09:00:00Z", "-"),
    ] {
        sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
            .execute(&db)
            .await
            .unwrap();
        let c = Case::new(&db, "ok", &["2031-03-07T15:00:00Z"], business.clone()).await;
        tick(&db, at(resume)).await;
        assert_eq!(c.state().await, expected, "{resume}");
        if expected == "-" {
            assert_eq!(c.issue().await["reason"], "missed");
        }
    }

    // 5. Short daily window (09:00-09:30) carries over at most once and never accumulates multi-day backlog.
    for (resume, expected) in [
        ("2031-03-05T09:00:00Z", "simulated_accepted"),
        ("2031-03-05T09:29:29Z", "simulated_accepted"),
        ("2031-03-05T09:29:30Z", "-"),
        ("2031-03-06T09:00:00Z", "-"),
    ] {
        sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
            .execute(&db)
            .await
            .unwrap();
        let c = Case::new(
            &db,
            "ok",
            &[DUE],
            json!({"window_start":"09:00","window_end":"09:30"}),
        )
        .await;
        tick(&db, at(resume)).await;
        assert_eq!(c.state().await, expected, "{resume}");
        if expected == "-" {
            assert_eq!(c.issue().await["reason"], "missed");
        }
    }

    // 6. Open-window late/missed jobs (where closing did not interrupt the 4-hour grace) still miss after 4 hours.
    for (resume, expected) in [
        ("2031-03-04T13:00:00Z", "simulated_accepted"),
        ("2031-03-04T13:00:01Z", "-"),
        ("2031-03-05T09:00:00Z", "-"),
    ] {
        sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
            .execute(&db)
            .await
            .unwrap();
        let c = Case::new(&db, "ok", &[DUE], business.clone()).await;
        tick(&db, at(resume)).await;
        assert_eq!(c.state().await, expected, "{resume}");
        if expected == "-" {
            assert_eq!(c.issue().await["reason"], "missed");
        }
    }

    // 7. Recomputing next viable opening never violates stop_at.
    for (stop_at, resume, expected_state, expected_plan) in [
        (
            "2031-03-08T12:00:00Z",
            "2031-03-10T09:00:00Z",
            "-",
            "stopped",
        ),
        (
            "2031-03-10T09:00:15Z",
            "2031-03-10T09:00:00Z",
            "-",
            "active",
        ),
        (
            "2031-03-10T09:01:00Z",
            "2031-03-10T09:00:00Z",
            "simulated_accepted",
            "active",
        ),
    ] {
        sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
            .execute(&db)
            .await
            .unwrap();
        let mut sched = business.clone();
        sched["stop_at"] = json!(stop_at);
        let c = Case::new(&db, "ok", &["2031-03-07T16:59:45Z"], sched).await;
        tick(&db, at("2031-03-07T16:59:45Z")).await;
        assert_eq!(c.state().await, "-");
        tick(&db, at(resume)).await;
        assert_eq!(
            (c.state().await.as_str(), c.plan_state().await),
            (expected_state, json!(expected_plan)),
            "{stop_at} @ {resume}"
        );
    }

    // 8. Non-UTC timezones + DST across Friday -> Monday:
    //    - America/New_York spring-forward (2031-03-09): Fri 16:59:45 EST -> Mon 09:00:00 EDT (13:00:00Z).
    //    - America/New_York fall-back (2031-11-02): Fri 16:59:45 EDT -> Mon 09:00:00 EST (14:00:00Z).
    //    - Asia/Tokyo (+09:00): Fri 17:59:45 JST -> Mon 08:00:00 JST (Sunday 23:00:00Z in UTC).
    for (zone, ws, we, due, before, open) in [
        (
            "America/New_York",
            "09:00",
            "17:00",
            "2031-03-07T21:59:45Z",
            "2031-03-10T12:59:59Z",
            "2031-03-10T13:00:00Z",
        ),
        (
            "America/New_York",
            "09:00",
            "17:00",
            "2031-10-31T20:59:45Z",
            "2031-11-03T13:59:59Z",
            "2031-11-03T14:00:00Z",
        ),
        (
            "Asia/Tokyo",
            "08:00",
            "18:00",
            "2031-03-07T08:59:45Z",
            "2031-03-09T22:59:59Z",
            "2031-03-09T23:00:00Z",
        ),
    ] {
        sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
            .execute(&db)
            .await
            .unwrap();
        let c = Case::new(
            &db,
            "ok",
            &[due],
            json!({"time_zone":zone,"window_start":ws,"window_end":we,"weekdays":[1,2,3,4,5]}),
        )
        .await;
        for t in [due, before] {
            tick(&db, at(t)).await;
            assert_eq!(
                (c.state().await, c.issue().await),
                ("-".into(), Value::Null),
                "{zone} {t}"
            );
        }
        tick(&db, at(open)).await;
        assert_eq!(c.state().await, "simulated_accepted", "{zone} {open}");
    }

    // 8b. A lost attempt right before Friday close waits over the weekend and retries cleanly on Monday.
    sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
        .execute(&db)
        .await
        .unwrap();
    let c = Case::new(&db, "lost", &["2031-03-07T16:59:00Z"], business.clone()).await;
    tick(&db, at("2031-03-07T16:59:00Z")).await;
    assert_eq!(c.state().await, "dispatching");
    for t in ["2031-03-07T17:00:00Z", "2031-03-08T12:00:00Z"] {
        tick(&db, at(t)).await;
        assert_eq!(c.state().await, "dispatching", "{t}");
    }
    drain(&db, at("2031-03-10T09:00:00Z")).await;
    assert_eq!((c.state().await, c.sent().await), ("simulated".into(), 1));

    // 9. Weekday-only schedule (no daily hours) near Friday midnight defers to Monday 00:00:00.
    sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
        .execute(&db)
        .await
        .unwrap();
    let c = Case::new(
        &db,
        "ok",
        &["2031-03-07T23:59:45Z"],
        json!({"weekdays":[1,2,3,4,5]}),
    )
    .await;
    tick(&db, at("2031-03-07T23:59:45Z")).await;
    assert_eq!(
        (c.state().await, c.issue().await),
        ("-".into(), Value::Null)
    );
    tick(&db, at("2031-03-10T00:00:00Z")).await;
    assert_eq!(c.state().await, "simulated_accepted");

    // 10. Windows too narrow to satisfy the 30s send margin (<= 30s) are immediately missed; 1-minute window still works.
    for end in ["09:00:30", "09:00:15"] {
        sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
            .execute(&db)
            .await
            .unwrap();
        let c = Case::new(
            &db,
            "ok",
            &[DUE],
            json!({"window_start":"09:00","window_end":"09:01"}),
        )
        .await;
        sqlx::query("UPDATE outreach_plans SET window_end=$2::time WHERE id=$1")
            .bind(c.ids().1)
            .bind(end)
            .execute(&db)
            .await
            .unwrap();
        tick(&db, at(DUE)).await;
        assert_eq!(c.state().await, "-", "{end}");
        assert_eq!(c.issue().await["reason"], "missed", "{end}");
    }
    sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
        .execute(&db)
        .await
        .unwrap();
    let c = Case::new(
        &db,
        "ok",
        &["2031-03-04T09:00:45Z"],
        json!({"window_start":"09:00","window_end":"09:01"}),
    )
    .await;
    tick(&db, at("2031-03-04T09:00:45Z")).await;
    assert_eq!(
        (c.state().await, c.issue().await),
        ("-".into(), Value::Null)
    );
    tick(&db, at("2031-03-05T09:00:00Z")).await;
    assert_eq!(c.state().await, "simulated_accepted");
}

#[derive(Clone)]
struct Captured {
    key: Uuid,
    sender_id: Uuid,
    channel: String,
    recipient: String,
    subject: String,
    body: String,
}
struct Capture(Arc<Mutex<Vec<Captured>>>);
impl Provider for Capture {
    async fn send(&self, m: &Message) -> Answer {
        self.0.lock().unwrap().push(Captured {
            key: m.key,
            sender_id: m.sender_id,
            channel: m.channel.clone(),
            recipient: m.recipient.clone(),
            subject: m.subject.clone(),
            body: m.body.clone(),
        });
        Answer::Accepted
    }
    async fn lookup(&self, _: Uuid) -> Answer {
        Answer::Delivered
    }
}

#[sqlx::test]
async fn exact_subject_sender_body_and_locked_recipient_are_enforced(db: PgPool) {
    let d = Desk::new(&db).await;
    let mut person = d
        .ask(
            "contact_create",
            json!({"name":"Robin","email":"robin@example.invalid"}),
        )
        .await;
    let sms_addr = d
        .own(
            "contact_address_set",
            json!({"contact_id":person["id"],"version":1,"channel":"sms","address":"+15550100"}),
        )
        .await;
    person["version"] = sms_addr["version"].clone();
    let mail_a = d.sender("email", "alpha@example.invalid").await;
    let mail_b = d.sender("email", "beta@example.invalid").await;
    let sms_a = d.sender("sms", "+15550199").await;
    let (_, campaign) = d.campaign(&[&person]).await;

    // 1. Exact subject, sender, body, channel, and contact-locked recipient reach the provider for email & SMS.
    let plan = d
        .ask(
            "plan_save",
            json!({"campaign_id":campaign["id"],"contact_id":person["id"],"contact_version":person["version"],"touches":[
                {"channel":"email","sender_id":mail_a["id"],"subject":"Exact Subject","body":"Line 1\nLine 2","due_at":DUE},
                {"channel":"sms","sender_id":sms_a["id"],"body":"Short SMS","due_at":"2031-03-04T10:00:00Z"}
            ]}),
        )
        .await;
    let plan = d.approve(&plan).await;
    let email_touch = id(&plan["touches"][0], "id").unwrap();
    let sms_touch = id(&plan["touches"][1], "id").unwrap();
    let log = Arc::new(Mutex::new(vec![]));
    let (_stop, flag) = watch::channel(false);
    for t in [
        at(DUE),
        plus(DUE, 31),
        at("2031-03-04T10:00:00Z"),
        plus("2031-03-04T10:00:00Z", 31),
    ] {
        Worker {
            db: db.clone(),
            provider: Capture(log.clone()),
            now: Some(t),
            send_timeout: Duration::from_secs(1),
            health: WorkerHealth::new(),
        }
        .tick(&flag)
        .await
        .unwrap();
    }
    let sent = log.lock().unwrap().clone();
    assert_eq!(sent.len(), 2);
    assert_eq!(
        (
            sent[0].key,
            sent[0].sender_id,
            sent[0].channel.as_str(),
            sent[0].recipient.as_str(),
            sent[0].subject.as_str(),
            sent[0].body.as_str()
        ),
        (
            email_touch,
            id(&mail_a, "id").unwrap(),
            "email",
            "robin@example.invalid",
            "Exact Subject",
            "Line 1\nLine 2"
        )
    );
    assert_eq!(
        (
            sent[1].key,
            sent[1].sender_id,
            sent[1].channel.as_str(),
            sent[1].recipient.as_str(),
            sent[1].subject.as_str(),
            sent[1].body.as_str()
        ),
        (
            sms_touch,
            id(&sms_a, "id").unwrap(),
            "sms",
            "+15550100",
            "",
            "Short SMS"
        )
    );
    let history = d
        .ask("delivery_history", json!({"plan_id":plan["id"]}))
        .await["deliveries"]
        .take();
    let email_row = history
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["touch_id"] == json!(email_touch))
        .unwrap();
    assert_eq!(
        (
            &email_row["sender_id"],
            &email_row["recipient"],
            &email_row["subject"],
            &email_row["body"]
        ),
        (
            &mail_a["id"],
            &json!("robin@example.invalid"),
            &json!("Exact Subject"),
            &json!("Line 1\nLine 2")
        )
    );

    // 2. Changing subject, body, or sender invalidates approval; only the newly approved exact values are delivered.
    let (_, campaign2) = d.campaign(&[&person]).await;
    let p2 = d
        .ask(
            "plan_save",
            json!({"campaign_id":campaign2["id"],"contact_id":person["id"],"contact_version":person["version"],"touches":[
                {"channel":"email","sender_id":mail_a["id"],"subject":"Draft 1","body":"Body 1","due_at":DUE}
            ]}),
        )
        .await;
    let p2 = d.approve(&p2).await;
    let p2 = d
        .ask(
            "plan_save",
            json!({"id":p2["id"],"version":p2["version"],"contact_version":person["version"],"touches":[
                {"channel":"email","sender_id":mail_b["id"],"subject":"Revised Subject","body":"Revised Body","due_at":DUE}
            ]}),
        )
        .await;
    log.lock().unwrap().clear();
    Worker {
        db: db.clone(),
        provider: Capture(log.clone()),
        now: Some(at(DUE)),
        send_timeout: Duration::from_secs(1),
        health: WorkerHealth::new(),
    }
    .tick(&flag)
    .await
    .unwrap();
    assert!(log.lock().unwrap().is_empty());
    let p2 = d.approve(&p2).await;
    Worker {
        db: db.clone(),
        provider: Capture(log.clone()),
        now: Some(at(DUE)),
        send_timeout: Duration::from_secs(1),
        health: WorkerHealth::new(),
    }
    .tick(&flag)
    .await
    .unwrap();
    let sent = log.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        (
            sent[0].sender_id,
            sent[0].recipient.as_str(),
            sent[0].subject.as_str(),
            sent[0].body.as_str()
        ),
        (
            id(&mail_b, "id").unwrap(),
            "robin@example.invalid",
            "Revised Subject",
            "Revised Body"
        )
    );
    let _ = p2;

    // 3. Recipient lock: non-email address change blocks dispatch, and direct recipient drift triggers 'recipient changed' on claim and retry.
    sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
        .execute(&db)
        .await
        .unwrap();
    let d = Desk::new(&db).await;
    let mut person = d.person("Robin").await;
    let sms_addr = d
        .own(
            "contact_address_set",
            json!({"contact_id":person["id"],"version":1,"channel":"sms","address":"+15550100"}),
        )
        .await;
    person["version"] = sms_addr["version"].clone();
    let sms = d.sender("sms", "+15550199").await;
    let (_, campaign) = d.campaign(&[&person]).await;
    let plan = d
        .ask(
            "plan_save",
            json!({"campaign_id":campaign["id"],"contact_id":person["id"],"contact_version":person["version"],"touches":[
                {"channel":"sms","sender_id":sms["id"],"body":"Locked SMS","due_at":DUE}
            ]}),
        )
        .await;
    d.approve(&plan).await;
    // Direct address drift (even without bumping contact.version) must trigger GATE's recipient lock on claim.
    sqlx::query(
        "UPDATE contact_addresses SET address='+15550222' WHERE contact_id=$1 AND channel='sms'",
    )
    .bind(id(&person, "id").unwrap())
    .execute(&db)
    .await
    .unwrap();
    tick(&db, at(DUE)).await;
    assert_eq!(
        d.ask("delivery_issues", json!({})).await["issues"][0]["reason"],
        "recipient changed"
    );
    // And changing the email after a lost send blocks the retry with zero deliveries.
    sqlx::query("TRUNCATE workspaces,simulated_messages CASCADE")
        .execute(&db)
        .await
        .unwrap();
    let c = Case::one(&db, "lost").await;
    tick(&db, at(DUE)).await;
    assert_eq!(c.state().await, "dispatching");
    sqlx::query("UPDATE contacts SET email='redirected+sim-ok@example.invalid' WHERE id=$1")
        .bind(id(&c.contact, "id").unwrap())
        .execute(&db)
        .await
        .unwrap();
    let now = drain(&db, plus(DUE, 60)).await;
    assert_eq!(c.sent().await, 0);
    let reason: String = sqlx::query_scalar("SELECT reason FROM delivery_jobs")
        .fetch_one(&db)
        .await
        .unwrap();
    assert!(reason.contains("recipient changed"), "{reason}");
    let _ = now;

    // 4. Simulation rejects any reuse of a touch key with altered sender/recipient/subject/body.
    let key = Uuid::new_v4();
    let sim = Simulation(db.clone());
    let first = Message {
        workspace_id: Uuid::new_v4(),
        action_id: Uuid::new_v4(),
        key,
        sender_id: id(&c.sender, "id").unwrap(),
        channel: "email".into(),
        recipient: "robin+sim-ok@example.invalid".into(),
        subject: "Original".into(),
        body: "Original body".into(),
    };
    assert_eq!(sim.send(&first).await, Answer::Accepted);
    let altered = Message {
        subject: "Tampered".into(),
        ..first
    };
    assert!(matches!(sim.send(&altered).await, Answer::Refused(_)));
}

#[sqlx::test]
async fn waiting_on_workspace_lock_does_not_age_claim_freshness_window(db: PgPool) {
    let c = Case::one(&db, "refuse-once").await;
    let (w, plan, touch) = c.ids();
    let work = worker(&db, at(DUE));

    let mut hold = db.begin().await.unwrap();
    fence(&mut hold, w).await.unwrap();
    let claim = work.claim(w, plan, touch);
    tokio::pin!(claim);
    let ready = tokio::select! {
        biased;
        _ = &mut claim => true,
        _ = std::future::ready(()) => false,
    };
    assert!(!ready);
    let lower_bound = Instant::now();
    hold.rollback().await.unwrap();
    let claim = claim.await.unwrap().unwrap();
    assert!(claim.since >= lower_bound);

    // Owner retry claim returned from record() also starts its freshness window after fence().
    work.attempt(claim).await.unwrap();
    assert_eq!(c.state().await, "failed");
    let retry_now = plus(DUE, 120);
    c.resolve("retry").await.unwrap();
    c.retried(retry_now).await;
    let retry_work = worker(&db, retry_now);
    let action = c.action().await;
    let lease = retry_work.take(w, action).await.unwrap().unwrap();
    let answer = retry_work.provider.lookup(touch).await;

    let mut hold = db.begin().await.unwrap();
    fence(&mut hold, w).await.unwrap();
    let retry_claim = retry_work.record(w, action, lease, Asked::Lookup, answer);
    tokio::pin!(retry_claim);
    let ready = tokio::select! {
        biased;
        _ = &mut retry_claim => true,
        _ = std::future::ready(()) => false,
    };
    assert!(!ready);
    let retry_lower_bound = Instant::now();
    hold.rollback().await.unwrap();
    let retry_claim = retry_claim.await.unwrap().unwrap();
    assert!(retry_claim.since >= retry_lower_bound);
}

#[sqlx::test]
async fn checked_holds_rotate_behind_other_workspaces(db: PgPool) {
    let old = Case::one(&db, "ok").await;
    let _waiting = Case::new(
        &db,
        "ok",
        &[DUE],
        json!({"window_start":"10:00","window_end":"16:00"}),
    )
    .await;
    let fresh = Case::new(&db, "ok", &["2031-03-04T09:00:01Z"], json!({})).await;
    let now = plus(DUE, 2);
    let mut conn = db.acquire().await.unwrap();
    worker(&db, now)
        .hold(
            &mut conn,
            now,
            old.w,
            old.ids().2,
            Some("grant daily new contacts limit"),
        )
        .await
        .unwrap();
    let first:Uuid=sqlx::query_scalar(AssertSqlSafe(format!("SELECT touch_id FROM ({GATE}) g WHERE due_at<=$1 ORDER BY wait,selection_time,due_at,touch_id LIMIT 1")))
        .bind(now).fetch_one(&mut *conn).await.unwrap();
    assert_eq!(first, fresh.ids().2);
}
