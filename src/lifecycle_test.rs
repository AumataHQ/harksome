//! Owner holds, previews, listing and delegated administration.
use super::*;

const CAMPAIGN_HOLD: &str = "An owner paused this campaign. Only an owner can resume it.";
const PLAN_HOLD: &str = "An owner paused this plan. Only an owner can resume it.";
const STALE: &str = "Record unavailable or version changed. Refresh and retry.";

/// Save a status and return the new version.
async fn status(d: &Desk, a: &Actor, name: &str, target: &Value, to: &str) -> Value {
    d.send(
        a,
        name,
        json!({"id":target["id"],"version":target["version"],"status":to}),
    )
    .await
    .unwrap()
}
async fn try_status(d: &Desk, name: &str, target: &Value, to: &str) -> String {
    d.refused(
        &d.agent,
        name,
        json!({"id":target["id"],"version":target["version"],"status":to}),
    )
    .await
}
async fn count(db: &PgPool, table: &str) -> i64 {
    sqlx::query_scalar(AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
        .fetch_one(db)
        .await
        .unwrap()
}

#[sqlx::test]
async fn only_an_owner_lifts_an_owner_pause(db: PgPool) {
    let d = Desk::new(&db).await;
    let (_, _, _, plan) = d.approved().await;
    let campaign = d
        .ask("campaign_get", json!({"id":plan["campaign_id"]}))
        .await;
    for (name, get, first, hold) in [
        // The plan goes first: nothing in a cancelled campaign can change.
        ("plan_save", "plan_get", plan, PLAN_HOLD),
        ("campaign_save", "campaign_get", campaign, CAMPAIGN_HOLD),
    ] {
        // Agents undo their own pause.
        let x = status(&d, &d.agent, name, &first, "paused").await;
        assert_eq!(d.ask(get, json!({"id":x["id"]})).await["owner_hold"], false);
        let x = status(&d, &d.agent, name, &x, "active").await;
        // An owner's pause holds, and an agent saving it as paused again does not take it over.
        let x = status(&d, &d.owner, name, &x, "paused").await;
        assert_eq!(d.ask(get, json!({"id":x["id"]})).await["owner_hold"], true);
        assert_eq!(try_status(&d, name, &x, "active").await, hold);
        let x = status(&d, &d.agent, name, &x, "paused").await;
        assert_eq!(try_status(&d, name, &x, "active").await, hold);
        let x = status(&d, &d.owner, name, &x, "active").await;
        // An owner who pauses what an agent already paused takes the hold.
        let x = status(&d, &d.agent, name, &x, "paused").await;
        let x = status(&d, &d.owner, name, &x, "paused").await;
        assert_eq!(try_status(&d, name, &x, "active").await, hold);
        // Stopping for good is always allowed.
        assert_eq!(
            status(&d, &d.agent, name, &x, "cancelled").await["status"],
            "cancelled"
        );
    }
}

#[sqlx::test]
async fn a_hold_has_no_side_door(db: PgPool) {
    let d = Desk::new(&db).await;
    let (c, s, _, plan) = d.approved().await;
    let campaign = d
        .ask("campaign_get", json!({"id":plan["campaign_id"]}))
        .await;
    let held = status(&d, &d.owner, "campaign_save", &campaign, "paused").await;
    assert_eq!(
        try_status(&d, "campaign_save", &held, "draft").await,
        CAMPAIGN_HOLD
    );
    let held = status(&d, &d.owner, "plan_save", &plan, "paused").await;
    let edit = |version: &Value| json!({"id":plan["id"],"version":version,"contact_version":c["version"],"touches":[mail(&s, "New")]});
    let mut resume = edit(&held["version"]);
    resume["status"] = json!("active");
    assert_eq!(d.refused(&d.agent, "plan_save", resume).await, PLAN_HOLD);
    // A content edit leaves the plan paused and held.
    let edited = d.ask("plan_save", edit(&held["version"])).await;
    assert_eq!(edited["status"], "paused");
    assert_eq!(
        try_status(&d, "plan_save", &edited, "active").await,
        PLAN_HOLD
    );
}

#[sqlx::test]
async fn an_owner_edit_alone_does_not_hold_but_old_history_does(db: PgPool) {
    let d = Desk::new(&db).await;
    let (_, campaign) = d.campaign(&[]).await;
    let x = status(&d, &d.agent, "campaign_save", &campaign, "paused").await;
    let x = d
        .own(
            "campaign_save",
            json!({"id":x["id"],"version":x["version"],"brief":"Owner note"}),
        )
        .await;
    let x = status(&d, &d.agent, "campaign_save", &x, "active").await;
    // The previous release saved a pause without requested_status.
    let v = x["version"].as_i64().unwrap() + 1;
    sqlx::query("UPDATE campaigns SET status='paused',version=$2 WHERE id=$1")
        .bind(id(&x, "id").unwrap())
        .bind(v)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO campaign_versions(workspace_id,id,version,actor_id,snapshot) SELECT workspace_id,id,version,$2,to_jsonb(campaigns)-'workspace_id' FROM campaigns WHERE id=$1")
        .bind(id(&x, "id").unwrap()).bind(d.owner.id).execute(&db).await.unwrap();
    let x = json!({"id":x["id"],"version":v});
    assert_eq!(
        try_status(&d, "campaign_save", &x, "active").await,
        CAMPAIGN_HOLD
    );
}

#[sqlx::test]
async fn preview_matches_save_and_stores_nothing(db: PgPool) {
    let d = Desk::new(&db).await;
    let c = d.person("Robin").await;
    let s = d.sender("email", "desk@example.invalid").await;
    let (_, campaign) = d.campaign(&[&c]).await;
    let mut late = mail(&s, "Late");
    late["due_at"] = json!("2031-03-08T23:30:00Z");
    let mut past = mail(&s, "Past");
    past["due_at"] = json!("2020-01-06T10:00:00Z");
    let draft = json!({"campaign_id":campaign["id"],"contact_id":c["id"],"contact_version":c["version"],"time_zone":"Europe/Lisbon",
        "window_start":"09:00","window_end":"17:00","weekdays":[1,2,3,4,5],"stop_at":"2031-03-05T00:00:00Z","touches":[mail(&s, "Hello"), late, past]});
    let tables = [
        "outreach_plans",
        "plan_touches",
        "plan_versions",
        "events",
        "commands",
    ];
    let mut before = vec![];
    for t in tables {
        before.push(count(&db, t).await);
    }
    let seen = d.ask("plan_preview", draft.clone()).await;
    for (t, was) in tables.into_iter().zip(before) {
        assert_eq!(count(&db, t).await, was, "{t}");
    }
    assert_eq!(
        (&seen["saved"], &seen["id"], &seen["approval"]),
        (&json!(false), &Value::Null, &json!("pending"))
    );
    let [first, second, third] = seen["touches"].as_array().unwrap().as_slice() else {
        panic!("{seen}")
    };
    assert_eq!(first["warnings"], json!(["due in the past"]));
    assert_eq!(
        (
            &second["local_time"],
            &second["warnings"],
            &second["recipient"]
        ),
        (
            &json!("2031-03-04 08:00"),
            &json!(["outside the sending window"]),
            &c["email"]
        )
    );
    assert_eq!(
        third["warnings"],
        json!([
            "outside the sending window",
            "on an excluded weekday",
            "after stop_at"
        ])
    );
    let saved = d.ask("plan_save", draft.clone()).await;
    for k in ["time_zone", "window_start", "stop_on", "approval", "status"] {
        assert_eq!(saved[k], seen[k], "{k}");
    }
    // It refuses exactly what a save refuses.
    let stale = json!({"id":saved["id"],"version":9,"status":"paused"});
    assert_eq!(d.refused(&d.agent, "plan_preview", stale).await, STALE);
    d.own(
        "agent_set",
        json!({"id":d.agent.id,"enabled":true,"can_write":false,"send_mode":"review"}),
    )
    .await;
    assert_eq!(
        d.refused(&d.agent, "plan_preview", draft).await,
        "Write access denied"
    );
}

#[sqlx::test]
async fn pages_cover_every_row_once(db: PgPool) {
    let d = Desk::new(&db).await;
    let (c, _, _, _) = d.approved().await;
    for i in 0..4 {
        d.sender("sms", &format!("fictional-{i}")).await;
        d.campaign(&[&c]).await;
        d.ask("goal_save", json!({"title":format!("Goal {i}")}))
            .await;
        for topic in ["news", "tips"] {
            let who = d.person("Reader").await;
            d.own(
                "subscription_set",
                json!({"contact_id":who["id"],"topic":topic,"subscribed":true,"evidence":"Test"}),
            )
            .await;
        }
        d.own(
            "inbound_record",
            json!({"contact_id":c["id"],"body":format!("Reply {i}")}),
        )
        .await;
    }
    // An edition writes several rows with one timestamp, which a timestamp cursor alone would skip.
    d.own("agent_set", json!({"id":d.agent.id,"enabled":true,"can_write":true,"send_mode":"allow","can_publish":true})).await;
    d.ask(
        "newsletter_publish",
        json!({"topic":"news","subject":"S","body":"B","max_recipients":9}),
    )
    .await;
    for (name, rows, out, back, args, total) in [
        (
            "sender_list",
            "senders",
            "after_id",
            "after_id",
            json!({}),
            5,
        ),
        (
            "campaign_list",
            "campaigns",
            "after_id",
            "after_id",
            json!({}),
            5,
        ),
        (
            "audience_list",
            "audiences",
            "after_id",
            "after_id",
            json!({}),
            5,
        ),
        ("goal_list", "goals", "before_id", "before_id", json!({}), 4),
        (
            "delivery_history",
            "deliveries",
            "before_id",
            "before_id",
            json!({}),
            4,
        ),
        ("reply_list", "replies", "cursor", "after", json!({}), 4),
        (
            "subscription_list",
            "subscriptions",
            "after",
            "after",
            json!({"topic":"news"}),
            4,
        ),
    ] {
        let mut args = args;
        args["limit"] = json!(2);
        let mut seen = std::collections::BTreeSet::new();
        let mut rounds = 0;
        loop {
            let page = d.ask(name, args.clone()).await;
            let list = page[rows].as_array().unwrap();
            if list.is_empty() {
                break;
            }
            for row in list {
                assert!(seen.insert(row.to_string()), "{name} repeated {row}");
            }
            args[back] = page[out].clone();
            rounds += 1;
            assert!(rounds < 9, "{name} does not end");
        }
        assert_eq!(seen.len(), total, "{name}");
    }
}

#[sqlx::test]
async fn senders_and_replies_report_only_what_exists(db: PgPool) {
    let d = Desk::new(&db).await;
    let empty = d.ask("reply_list", json!({})).await;
    assert_eq!(
        empty,
        json!({"cursor":0,"replies":[],"ingestion":"not_connected"})
    );
    let c = d.person("Robin").await;
    let s = d.own("sender_save", json!({"name":"Live","channel":"linkedin","address":"fictional","provider":"unipile","credential_ref":"env:SENDER_KEY"})).await;
    d.sender("email", "desk@example.invalid").await;
    let page = d.ask("sender_list", json!({})).await;
    assert_eq!(
        (&page["live_senders"], &page["external_delivery"]),
        (&json!(0), &json!(false))
    );
    let mut states: Vec<_> = page["senders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["availability"].as_str().unwrap())
        .collect();
    states.sort_unstable();
    assert_eq!(states, ["disabled", "simulation_only"]);
    // Agents do not need to know which server variable holds a credential.
    let history = json!({"kind":"sender","id":s["id"]});
    let seen = d.ask("outreach_history", history.clone()).await;
    assert!(!(page.to_string() + &seen.to_string()).contains("SENDER_KEY"));
    assert!(
        d.own("outreach_history", history)
            .await
            .to_string()
            .contains("SENDER_KEY")
    );
    d.own(
        "inbound_record",
        json!({"contact_id":c["id"],"body":"Next month"}),
    )
    .await;
    let page = d.ask("reply_list", json!({"contact_id":c["id"]})).await;
    assert_eq!(
        (&page["replies"][0]["body"], &page["replies"][0]["source"]),
        (&json!("Next month"), &json!("owner simulation"))
    );
}

struct Admin {
    d: Desk,
    /// The agent under administration.
    member: Actor,
}
impl Admin {
    async fn new(db: &PgPool) -> Self {
        let d = Desk::new(db).await;
        let member = actor(db, d.owner.workspace_id, "Member", false).await;
        Self { d, member }
    }
    async fn grant(&self, active: bool) -> Value {
        self.d
            .own(
                "delegation_set",
                json!({"admin_id":self.d.agent.id,"agent_id":self.member.id,"active":active}),
            )
            .await
    }
    async fn owner_sets(&self, who: Uuid, v: Value) {
        let mut all = json!({"id":who,"enabled":true,"can_write":true,"can_publish":false,"send_mode":"review"});
        all.as_object_mut()
            .unwrap()
            .extend(v.as_object().unwrap().clone());
        self.d.own("agent_set", all).await;
    }
    fn args(&self, mut v: Value) -> Value {
        v["id"] = json!(self.member.id);
        v
    }
    async fn set(&self, v: Value) -> Value {
        self.d.ask("agent_admin_set", self.args(v)).await
    }
    async fn no(&self, v: Value) -> String {
        self.d
            .refused(&self.d.agent, "agent_admin_set", self.args(v))
            .await
    }
}

#[sqlx::test]
async fn delegates_stay_within_their_grant_and_their_own_authority(db: PgPool) {
    let x = Admin::new(&db).await;
    let d = &x.d;
    let none = "An owner has not delegated this agent to you";
    assert_eq!(x.no(json!({"enabled":false})).await, none);
    let grant = json!({"admin_id":d.agent.id,"agent_id":x.member.id,"active":true});
    assert_eq!(
        d.refused(&d.agent, "delegation_set", grant).await,
        "Human authority required"
    );
    x.grant(true).await;
    assert_eq!(
        d.ask("identity", json!({})).await["administers"],
        json!([x.member.id])
    );
    // Lowering works, and so does raising back to what the delegate holds.
    assert_eq!(
        x.set(json!({"send_mode":"deny"})).await["send_mode"],
        "deny"
    );
    assert_eq!(
        x.set(json!({"send_mode":"review"})).await["send_mode"],
        "review"
    );
    for (v, k) in [
        (json!({"send_mode":"allow"}), "send_mode"),
        (json!({"can_publish":true}), "can_publish"),
        (json!({"enabled":false,"can_publish":true}), "can_publish"),
    ] {
        assert_eq!(
            x.no(v).await,
            format!("You cannot grant more {k} than you hold")
        );
    }
    // Not itself, not an owner, not an agent it was not given, not another workspace.
    let own = json!({"id":d.agent.id,"send_mode":"allow"});
    assert_eq!(
        d.refused(&d.agent, "agent_admin_set", own).await,
        "An agent cannot change its own permissions"
    );
    let other = Desk::new(&db).await;
    let peer = actor(&db, d.owner.workspace_id, "Peer", false).await;
    for target in [d.owner.id, peer.id, other.agent.id] {
        let v = json!({"id":target,"enabled":false});
        assert_eq!(d.refused(&d.agent, "agent_admin_set", v).await, none);
    }
    // The delegate cannot pass the grant on or approve plans, and the member gets no power back.
    assert_eq!(
        d.refused(
            &x.member,
            "agent_admin_set",
            json!({"id":d.agent.id,"enabled":false})
        )
        .await,
        none
    );
    let (_, _, _, p) = d.approved().await;
    let decide = json!({"id":p["id"],"version":1,"approve":true});
    assert_eq!(
        d.refused(&d.agent, "plan_decide", decide).await,
        "Human authority required"
    );
    x.grant(false).await;
    assert_eq!(x.no(json!({"enabled":false})).await, none);
    // Every step is in the activity log with its author.
    let log: Vec<(String, String)> = sqlx::query_as("SELECT e.kind,a.name FROM events e JOIN actors a ON a.id=e.actor_id WHERE e.kind LIKE 'agent.%' ORDER BY e.id")
        .fetch_all(&db).await.unwrap();
    let expected = [
        ("agent.delegated", "Owner"),
        ("agent.permissions", "Planner"),
        ("agent.permissions", "Planner"),
        ("agent.delegation_revoked", "Owner"),
    ]
    .map(|(a, b)| (a.to_owned(), b.to_owned()));
    assert_eq!(log, expected);
}

#[sqlx::test]
async fn an_owner_decision_outranks_a_delegate(db: PgPool) {
    let x = Admin::new(&db).await;
    let d = &x.d;
    x.grant(true).await;
    x.owner_sets(x.member.id, json!({"enabled":false,"send_mode":"deny"}))
        .await;
    let limited =
        |k: &str| format!("An owner limited {k} for this agent. Only an owner can raise it.");
    assert_eq!(x.no(json!({"enabled":true})).await, limited("enabled"));
    x.owner_sets(x.member.id, json!({"send_mode":"deny"})).await;
    assert_eq!(
        x.no(json!({"send_mode":"review"})).await,
        limited("send_mode")
    );
    // Within the owner's limit the delegate can still stop and restart the agent.
    x.set(json!({"enabled":false})).await;
    assert_eq!(x.set(json!({"enabled":true})).await["enabled"], true);
    // Granting again is a fresh decision.
    x.grant(true).await;
    x.set(json!({"send_mode":"review"})).await;
    // Enabling is a grant of everything the agent holds.
    x.owner_sets(x.member.id, json!({"send_mode":"allow"}))
        .await;
    x.set(json!({"enabled":false})).await;
    assert_eq!(
        x.no(json!({"enabled":true})).await,
        "You cannot grant more send_mode than you hold"
    );
    // A delegate that loses authority loses the power to grant it.
    x.set(json!({"send_mode":"deny"})).await;
    x.owner_sets(d.agent.id, json!({"send_mode":"deny"})).await;
    assert_eq!(
        x.no(json!({"send_mode":"review"})).await,
        "You cannot grant more send_mode than you hold"
    );
    x.owner_sets(d.agent.id, json!({"can_write":false})).await;
    assert_eq!(x.no(json!({"enabled":false})).await, "Write access denied");
}

#[sqlx::test]
async fn delegation_cannot_form_a_loop_or_cross_workspaces(db: PgPool) {
    let x = Admin::new(&db).await;
    let d = &x.d;
    x.grant(true).await;
    let third = actor(&db, d.owner.workspace_id, "Third", false).await;
    let grant = |admin: Uuid, agent: Uuid| json!({"admin_id":admin,"agent_id":agent,"active":true});
    let chained = "A delegate cannot be administered by another agent";
    for v in [
        grant(x.member.id, d.agent.id),
        grant(x.member.id, third.id),
        grant(third.id, d.agent.id),
    ] {
        assert_eq!(d.refused(&d.owner, "delegation_set", v).await, chained);
    }
    assert_eq!(
        d.refused(&d.owner, "delegation_set", grant(third.id, third.id))
            .await,
        "An agent cannot administer itself"
    );
    let other = Desk::new(&db).await;
    for v in [
        grant(third.id, other.agent.id),
        grant(other.agent.id, third.id),
        grant(d.owner.id, third.id),
        grant(third.id, d.owner.id),
    ] {
        assert_eq!(d.refused(&d.owner, "delegation_set", v).await, STALE);
    }
    let mut revoke = grant(d.agent.id, x.member.id);
    revoke["active"] = json!(false);
    assert_eq!(
        other.refused(&other.owner, "delegation_set", revoke).await,
        STALE
    );
    let e = sqlx::query("UPDATE agent_delegations SET agent_id=$1")
        .bind(other.agent.id)
        .execute(&db)
        .await
        .unwrap_err();
    assert!(e.as_database_error().unwrap().is_foreign_key_violation());
}

#[sqlx::test]
async fn delegated_permission_saves_preserve_valid_and_keep_invalid_approvals(db: PgPool) {
    let x = Admin::new(&db).await;
    let d = &x.d;
    x.owner_sets(d.agent.id, json!({"can_publish":true,"send_mode":"allow"}))
        .await;
    x.owner_sets(x.member.id, json!({"can_publish":true,"send_mode":"allow"}))
        .await;
    x.grant(true).await;

    let c = d.person("Robin").await;
    let s = d.sender("email", "desk@example.invalid").await;
    let (_, campaign) = d.campaign(&[&c]).await;
    let p = d
        .send(
            &x.member,
            "plan_save",
            json!({"campaign_id":campaign["id"],"contact_id":c["id"],"contact_version":c["version"],"touches":[mail(&s, "Hello")]}),
        )
        .await
        .unwrap();
    let p = d.approve(&p).await;
    assert_eq!(p["approval"], "approved");

    // No-op, publish/write changes, and allow<->review changes through agent_admin_set keep approval.
    for change in [
        json!({}),
        json!({"can_publish":false}),
        json!({"can_write":false}),
        json!({"can_write":true,"can_publish":true}),
        json!({"send_mode":"review"}),
        json!({"send_mode":"allow"}),
    ] {
        x.set(change).await;
        assert_eq!(d.get(&p).await["approval"], "approved");
    }

    // Revoking via delegate voids approval, and raising back does not reinstate it.
    x.set(json!({"send_mode":"deny"})).await;
    assert_eq!(d.get(&p).await["approval"], "invalidated");
    x.set(json!({"send_mode":"allow"})).await;
    assert_eq!(d.get(&p).await["approval"], "invalidated");

    // Re-enabling after an unaware writer disabled the target also does not reinstate approval.
    assert_eq!(d.approve(&p).await["approval"], "approved");
    sqlx::query("UPDATE actors SET enabled=false WHERE id=$1")
        .bind(x.member.id)
        .execute(&db)
        .await
        .unwrap();
    x.set(json!({"enabled":true})).await;
    let after = d.get(&p).await;
    assert_eq!(after["approval"], "invalidated");
    assert!(!after["decisions"][0]["invalidated_at"].is_null());

    // A delegate with review mode editing another field on an allow-mode member preserves approval.
    assert_eq!(d.approve(&p).await["approval"], "approved");
    x.owner_sets(d.agent.id, json!({"send_mode":"review"}))
        .await;
    x.set(json!({"can_write":false})).await;
    assert_eq!(d.get(&p).await["approval"], "approved");
}

#[sqlx::test]
async fn denied_agent_cannot_resume_or_activate_other_agents_approved_outreach(db: PgPool) {
    let x = Admin::new(&db).await;
    let d = &x.d;
    // member has write access but send_mode=deny.
    x.owner_sets(x.member.id, json!({"can_write":true,"send_mode":"deny"}))
        .await;
    let (_, _, _, plan) = d.approved().await;
    let campaign = d
        .ask("campaign_get", json!({"id":plan["campaign_id"]}))
        .await;

    // Agent-paused plan: denied agent cannot resume via status-only, preview, or content edit+status.
    let paused_plan = status(d, &d.agent, "plan_save", &plan, "paused").await;
    assert_eq!(
        d.refused(
            &x.member,
            "plan_save",
            json!({"id":paused_plan["id"],"version":paused_plan["version"],"status":"active"})
        )
        .await,
        "Messaging denied"
    );
    assert_eq!(
        d.refused(
            &x.member,
            "plan_preview",
            json!({"id":paused_plan["id"],"version":paused_plan["version"],"status":"active"})
        )
        .await,
        "Messaging denied"
    );
    let s = d.sender("email", "other@example.invalid").await;
    assert_eq!(
        d.refused(
            &x.member,
            "plan_save",
            json!({"id":paused_plan["id"],"version":paused_plan["version"],"contact_version":1,"status":"active","touches":[mail(&s, "Hi")]})
        )
        .await,
        "Messaging denied"
    );
    assert_eq!(d.get(&paused_plan).await["status"], "paused");

    // Owner-paused plan still enforces owner hold message first, and owner can still resume.
    let held_plan = status(d, &d.owner, "plan_save", &paused_plan, "paused").await;
    assert_eq!(
        d.refused(
            &x.member,
            "plan_save",
            json!({"id":held_plan["id"],"version":held_plan["version"],"status":"active"})
        )
        .await,
        PLAN_HOLD
    );
    let resumed_plan = status(d, &d.owner, "plan_save", &held_plan, "active").await;
    assert_eq!(resumed_plan["status"], "active");

    // Draft and agent-paused campaigns: denied agent cannot activate/resume, but can pause/edit/draft.
    let paused_campaign = status(d, &d.agent, "campaign_save", &campaign, "paused").await;
    assert_eq!(
        d.refused(
            &x.member,
            "campaign_save",
            json!({"id":paused_campaign["id"],"version":paused_campaign["version"],"status":"active"})
        )
        .await,
        "Messaging denied"
    );
    let draft_campaign = d
        .send(
            &x.member,
            "campaign_save",
            json!({"name":"Draft","audience_id":campaign["audience_id"]}),
        )
        .await
        .unwrap();
    assert_eq!(draft_campaign["status"], "draft");
    assert_eq!(
        d.refused(
            &x.member,
            "campaign_save",
            json!({"id":draft_campaign["id"],"version":draft_campaign["version"],"status":"active"})
        )
        .await,
        "Messaging denied"
    );
    assert_eq!(
        d.refused(
            &x.member,
            "campaign_save",
            json!({"name":"Active","audience_id":campaign["audience_id"],"status":"active"})
        )
        .await,
        "Messaging denied"
    );
    let edited = d
        .send(
            &x.member,
            "campaign_save",
            json!({"id":draft_campaign["id"],"version":draft_campaign["version"],"brief":"Notes"}),
        )
        .await
        .unwrap();
    assert_eq!(edited["brief"], "Notes");
    // Owner hold takes precedence on owner-paused campaigns too.
    let held_campaign = status(d, &d.owner, "campaign_save", &paused_campaign, "paused").await;
    assert_eq!(
        d.refused(
            &x.member,
            "campaign_save",
            json!({"id":held_campaign["id"],"version":held_campaign["version"],"status":"active"})
        )
        .await,
        CAMPAIGN_HOLD
    );
    // Denied agent with write access can still pause or cancel.
    let cancelled = status(d, &x.member, "plan_save", &resumed_plan, "cancelled").await;
    assert_eq!(cancelled["status"], "cancelled");
}

#[sqlx::test]
async fn invalid_event_and_reply_cursors_are_rejected(db: PgPool) {
    let d = Desk::new(&db).await;
    let c = d.person("Robin").await;
    d.own(
        "inbound_record",
        json!({"contact_id":c["id"],"body":"Reply one"}),
    )
    .await;

    for tool in ["events_since", "reply_list"] {
        assert!(!d.ask(tool, json!({})).await.is_null());
        assert!(!d.ask(tool, json!({"after":0})).await.is_null());
        for bad in [
            json!("0"),
            json!("42"),
            json!("abc"),
            json!(""),
            json!(-1),
            json!(-100),
            Value::Null,
            json!(true),
            json!(1.5),
            json!([]),
            json!({}),
            json!(u64::MAX),
        ] {
            assert_eq!(
                d.refused(&d.agent, tool, json!({"after":bad})).await,
                "after must be a non-negative integer",
                "{tool} accepted {bad}"
            );
        }
    }
}

#[sqlx::test]
async fn delegated_admin_respects_autonomy_mode_boundaries(db: PgPool) {
    let x = Admin::new(&db).await;
    let d = &x.d;
    x.owner_sets(d.agent.id, json!({"send_mode": "allow"}))
        .await;
    x.owner_sets(
        x.member.id,
        json!({"send_mode": "allow", "autonomy_mode": "autonomous"}),
    )
    .await;
    x.grant(true).await;

    // agent_list and identity surface autonomy_mode accurately.
    let ident = d.ask("identity", json!({})).await;
    assert_eq!(
        (&ident["send_mode"], &ident["autonomy_mode"]),
        (&json!("allow"), &json!("campaign"))
    );
    let listed = d.ask("agent_list", json!({})).await;
    let member_row = listed["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == json!(x.member.id))
        .unwrap();
    assert_eq!(
        (&member_row["send_mode"], &member_row["autonomy_mode"]),
        (&json!("allow"), &json!("autonomous"))
    );

    // Delegates cannot set autonomy_mode via agent_admin_set or call human-only agent_set.
    assert_eq!(
        x.no(json!({"autonomy_mode": "autonomous"})).await,
        "Unknown argument"
    );
    assert_eq!(
        d.refused(
            &d.agent,
            "agent_set",
            json!({
                "id": x.member.id,
                "enabled": true,
                "can_write": true,
                "autonomy_mode": "autonomous"
            })
        )
        .await,
        "Human authority required"
    );

    // A campaign delegate can disable an autonomous member, cannot re-enable it as autonomous,
    // and can re-enable it only by explicitly dropping send_mode to allow (campaign).
    let disabled = x.set(json!({"enabled": false})).await;
    assert_eq!(
        (&disabled["enabled"], &disabled["autonomy_mode"]),
        (&json!(false), &json!("autonomous"))
    );
    assert_eq!(
        x.no(json!({"enabled": true})).await,
        "You cannot grant more autonomy_mode than you hold"
    );
    let downgraded = x.set(json!({"enabled": true, "send_mode": "allow"})).await;
    assert_eq!(
        (
            &downgraded["enabled"],
            &downgraded["send_mode"],
            &downgraded["autonomy_mode"]
        ),
        (&json!(true), &json!("allow"), &json!("campaign"))
    );
}
