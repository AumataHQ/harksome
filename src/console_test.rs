//! Disposable PostgreSQL tests for owner console bindings (`src/console.rs`).
//! All contacts, companies, and addresses are fictional.
use super::*;

struct ConsoleDesk {
    db: PgPool,
    owner: Actor,
    agent: Actor,
    second: Actor,
}

async fn make_actor(db: &PgPool, w: Uuid, name: &str, human: bool) -> Actor {
    sqlx::query_as(
        "INSERT INTO actors(workspace_id,name,key_hash,human,can_write,send_mode) VALUES($1,$2,$3,$4,true,$5) RETURNING *",
    )
    .bind(w)
    .bind(name)
    .bind(Uuid::new_v4().as_bytes().to_vec())
    .bind(human)
    .bind(if human { "deny" } else { "review" })
    .fetch_one(db)
    .await
    .unwrap()
}

impl ConsoleDesk {
    async fn new(db: &PgPool) -> Self {
        let w = sqlx::query_scalar(
            "INSERT INTO workspaces(name) VALUES('Fictional Console Workspace') RETURNING id",
        )
        .fetch_one(db)
        .await
        .unwrap();
        Self {
            db: db.clone(),
            owner: make_actor(db, w, "Owner", true).await,
            agent: make_actor(db, w, "Codex", false).await,
            second: make_actor(db, w, "Helper", false).await,
        }
    }

    async fn send(&self, a: &Actor, name: &str, mut v: Value) -> Result<Value> {
        let key = Uuid::new_v4().to_string();
        if !a.human {
            v["request_id"] = json!(key);
        }
        crm::run(&self.db, a, name, v, Some(&key)).await
    }

    async fn own(&self, name: &str, v: Value) -> Value {
        self.send(&self.owner, name, v).await.unwrap()
    }

    async fn ask(&self, name: &str, v: Value) -> Value {
        self.send(&self.agent, name, v).await.unwrap()
    }

    async fn person(&self, name: &str) -> Value {
        self.ask(
            "contact_create",
            json!({
                "name": name,
                "email": format!("{}@example.invalid", Uuid::new_v4()),
                "company": "Fictional Co",
                "notes": "Fictional notes"
            }),
        )
        .await
    }
}

#[sqlx::test]
async fn snapshot_returns_real_state_across_all_six_screens_and_isolates_workspaces(db: PgPool) {
    let d = ConsoleDesk::new(&db).await;
    let other = ConsoleDesk::new(&db).await;

    let priya = d.person("Priya Shah").await;
    let priya_addr = d
        .own(
            "contact_address_set",
            json!({"contact_id": priya["id"], "version": priya["version"], "channel": "linkedin", "address": "fictional-priya"}),
        )
        .await;
    let priya_ver = priya_addr["version"].as_i64().unwrap();

    d.own(
        "subscription_set",
        json!({"contact_id": priya["id"], "topic": "product notes", "subscribed": true, "evidence": "Opted in on signup form"}),
    )
    .await;
    d.own(
        "inbound_record",
        json!({"contact_id": priya["id"], "body": "Could you send a one-page onboarding plan?"}),
    )
    .await;
    let priya_ver = priya_ver + 1;

    d.ask(
        "memory_add",
        json!({"contact_id": priya["id"], "category": "preference", "text": "Prefers concise emails", "source": "Call notes"}),
    )
    .await;

    let company = d
        .ask("record_save", json!({"kind": "company", "title": "Juniper Works", "stage": "Prospect", "contact_ids": [priya["id"]]}))
        .await;
    let deal = d
        .ask(
            "record_save",
            json!({"kind": "deal", "title": "Juniper onboarding", "stage": "In discussion", "parent_id": company["id"], "contact_ids": [priya["id"]], "properties": {"seats": 25}}),
        )
        .await;

    let goal = d
        .own(
            "goal_save",
            json!({"actor_id": d.agent.id, "title": "Help new teams get started", "notes": "Keep replies concise"}),
        )
        .await;

    d.own(
        "delegation_set",
        json!({"admin_id": d.agent.id, "agent_id": d.second.id, "active": true}),
    )
    .await;

    let sim_sender = d
        .own(
            "sender_save",
            json!({"name": "Desk", "channel": "email", "address": "desk@example.invalid"}),
        )
        .await;
    let unipile_sender = d
        .own(
            "sender_save",
            json!({"name": "Unipile LinkedIn", "channel": "linkedin", "address": "fictional-desk", "provider": "unipile", "credential_ref": "env:UNIPILE_KEY", "enabled": false}),
        )
        .await;

    let audience = d
        .ask(
            "audience_save",
            json!({"name": "Spring pilot", "contact_ids": [priya["id"]]}),
        )
        .await;
    let campaign = d
        .ask(
            "campaign_save",
            json!({"name": "Onboarding", "audience_id": audience["id"], "brief": "Warm follow-up", "status": "active"}),
        )
        .await;
    let campaign = d
        .own(
            "campaign_save",
            json!({"id": campaign["id"], "version": campaign["version"], "status": "paused"}),
        )
        .await;

    let plan = d
        .ask(
            "plan_save",
            json!({
                "campaign_id": campaign["id"],
                "contact_id": priya["id"],
                "contact_version": priya_ver,
                "time_zone": "America/New_York",
                "window_start": "09:00",
                "window_end": "17:00",
                "weekdays": [1, 2, 3, 4, 5],
                "touches": [{
                    "channel": "email",
                    "sender_id": sim_sender["id"],
                    "subject": "Your first week",
                    "body": "Here is the one-page plan.",
                    "due_at": "2031-03-04T15:00:00Z"
                }]
            }),
        )
        .await;

    let msg = d
        .ask(
            "message_send",
            json!({"contact_id": priya["id"], "version": priya_ver, "subject": "Quick plan", "body": "Hi Priya"}),
        )
        .await;

    // Agent cannot read console snapshot.
    assert_eq!(
        snapshot(&db, &d.agent).await.unwrap_err().to_string(),
        "Human access required"
    );

    let state = snapshot(&db, &d.owner).await.unwrap();
    assert_eq!(state["workspace"], "Fictional Console Workspace");
    assert_eq!(state["simulation"]["external_delivery"], false);
    assert_eq!(state["simulation"]["live_senders"], 0);
    assert_eq!(state["simulation"]["reply_ingestion"], "not_connected");

    // Contacts include consent evidence and non-email addresses.
    let c0 = &state["contacts"][0];
    assert_eq!(c0["id"], priya["id"]);
    assert_eq!(c0["addresses"]["linkedin"], "fictional-priya");
    assert_eq!(c0["subscriptions"][0]["topic"], "product notes");
    assert_eq!(
        c0["subscriptions"][0]["evidence"],
        "Opted in on signup form"
    );

    // Prompts include latest inbound reply and latest memory.
    let pr = &state["prompts"][0];
    assert_eq!(pr["contact_id"], priya["id"]);
    assert_eq!(
        pr["latest_reply"]["body"],
        "Could you send a one-page onboarding plan?"
    );
    assert_eq!(pr["latest_memory"]["source"], "Call notes");

    // Pipeline records, goals, agents (with delegations + external availability), senders.
    assert!(
        state["records"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == deal["id"] && r["parent_id"] == company["id"])
    );
    assert_eq!(state["goals"][0]["id"], goal["id"]);

    let codex = state["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == json!(d.agent.id))
        .unwrap();
    assert_eq!(codex["availability"], "external");
    assert_eq!(codex["send_mode"], "review");
    assert_eq!(codex["autonomy_mode"], "review");
    assert!(!codex["last_active_at"].is_null());
    assert_eq!(codex["administers"], json!([d.second.id]));

    let uni = state["senders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == unipile_sender["id"])
        .unwrap();
    assert_eq!(uni["provider"], "unipile");
    assert_eq!(uni["availability"], "disabled");
    assert_eq!(uni["credential_ref"], "env:UNIPILE_KEY");

    // Campaigns show owner_hold and plans show formatted window + touches.
    assert_eq!(state["campaigns"][0]["owner_hold"], true);
    let p0 = &state["plans"][0];
    assert_eq!(p0["id"], plan["id"]);
    assert_eq!(p0["window_start"], "09:00");
    assert_eq!(p0["window_end"], "17:00");
    assert_eq!(p0["touches"][0]["subject"], "Your first week");

    // Pending one-off message present.
    assert_eq!(state["actions"][0]["id"], msg["id"]);
    assert_eq!(state["actions"][0]["source"], "one_off");

    // Other workspace sees none of these IDs.
    let foreign_state = snapshot(&db, &other.owner).await.unwrap();
    let foreign_dump = foreign_state.to_string();
    for secret_id in [
        priya["id"].as_str().unwrap(),
        deal["id"].as_str().unwrap(),
        campaign["id"].as_str().unwrap(),
        plan["id"].as_str().unwrap(),
        msg["id"].as_str().unwrap(),
    ] {
        assert!(!foreign_dump.contains(secret_id), "leaked {secret_id}");
    }
}

#[sqlx::test]
async fn revision_requests_close_pending_work_and_emit_mcp_visible_feedback(db: PgPool) {
    let d = ConsoleDesk::new(&db).await;
    let other = ConsoleDesk::new(&db).await;

    let c1 = d.person("Jamie Chen").await;
    let c2 = d.person("Sam Rivera").await;

    // 1. One-off action revision request
    let draft = d
        .ask(
            "message_send",
            json!({"contact_id": c1["id"], "version": c1["version"], "subject": "Quote", "body": "Here is pricing."}),
        )
        .await;
    let key = Uuid::new_v4().to_string();
    let req = json!({"kind": "action", "id": draft["id"], "feedback": "Do not quote prices yet; ask seat count first."});
    let res = run_revision(&db, &d.owner, req.clone(), Some(&key))
        .await
        .unwrap();
    assert_eq!(res["status"], "rejected");
    // Exact replay returns the same result; conflicting intent fails.
    assert_eq!(
        run_revision(&db, &d.owner, req, Some(&key)).await.unwrap(),
        res
    );
    assert_eq!(
        run_revision(
            &db,
            &d.owner,
            json!({"kind": "action", "id": draft["id"], "feedback": "Different note"}),
            Some(&key)
        )
        .await
        .unwrap_err()
        .to_string(),
        "Idempotency key belongs to a different intent"
    );
    // MCP immediately sees rejected status and feedback event.
    assert_eq!(
        d.ask("message_status", json!({"id": draft["id"]})).await["status"],
        "rejected"
    );
    let ctx = d.ask("contact_context", json!({"id": c1["id"]})).await;
    assert!(ctx["events"].as_array().unwrap().iter().any(|e| {
        e["kind"] == "message.revision_requested"
            && e["detail"]["feedback"] == "Do not quote prices yet; ask seat count first."
    }));

    // 2. Newsletter edition revision request
    d.own(
        "agent_set",
        json!({"id": d.agent.id, "enabled": true, "can_write": true, "can_publish": true, "send_mode": "review"}),
    )
    .await;
    for c in [&c1, &c2] {
        d.own(
            "subscription_set",
            json!({"contact_id": c["id"], "topic": "product notes", "subscribed": true, "evidence": "Test opt-in"}),
        )
        .await;
    }
    let edition = d
        .ask(
            "newsletter_publish",
            json!({"topic": "product notes", "subject": "March update", "body": "Long body", "max_recipients": 10}),
        )
        .await;
    let ed_rev = run_revision(
        &db,
        &d.owner,
        json!({"kind": "edition", "id": edition["id"], "feedback": "Shorten intro paragraph."}),
        Some(&Uuid::new_v4().to_string()),
    )
    .await
    .unwrap();
    assert_eq!(ed_rev["rejected"], 2);
    let st = d
        .ask("newsletter_status", json!({"id": edition["id"]}))
        .await;
    assert_eq!((&st["pending"], &st["rejected"]), (&json!(0), &json!(2)));

    // 3. Outreach plan revision request
    let sender = d
        .own(
            "sender_save",
            json!({"name": "Desk", "channel": "email", "address": "desk@example.invalid"}),
        )
        .await;
    let aud = d
        .ask(
            "audience_save",
            json!({"name": "Pilot", "contact_ids": [c1["id"]]}),
        )
        .await;
    let camp = d
        .ask(
            "campaign_save",
            json!({"name": "Spring", "audience_id": aud["id"], "status": "active"}),
        )
        .await;
    let plan = d
        .ask(
            "plan_save",
            json!({
                "campaign_id": camp["id"],
                "contact_id": c1["id"],
                "contact_version": c1["version"],
                "touches": [{"channel": "email", "sender_id": sender["id"], "subject": "Hi", "body": "Touch 1", "due_at": "2031-03-04T10:00:00Z"}]
            }),
        )
        .await;

    // Cross-workspace and agent attempts are refused.
    assert!(
        run_revision(
            &db,
            &other.owner,
            json!({"kind": "plan", "id": plan["id"], "version": 1, "feedback": "Foreign"}),
            Some(&Uuid::new_v4().to_string()),
        )
        .await
        .is_err()
    );
    assert_eq!(
        run_revision(
            &db,
            &d.agent,
            json!({"kind": "plan", "id": plan["id"], "version": 1, "feedback": "Agent"}),
            Some(&Uuid::new_v4().to_string()),
        )
        .await
        .unwrap_err()
        .to_string(),
        "Human authority required"
    );

    let plan_rev = run_revision(
        &db,
        &d.owner,
        json!({"kind": "plan", "id": plan["id"], "version": 1, "feedback": "Delay touch by one week."}),
        Some(&Uuid::new_v4().to_string()),
    )
    .await
    .unwrap();
    assert_eq!(plan_rev["approval"], "rejected");
    assert_eq!(
        d.ask("plan_get", json!({"id": plan["id"]})).await["approval"],
        "rejected"
    );

    // Console snapshot surfaces revision feedback on action, edition, and plan.
    let snap = snapshot(&db, &d.owner).await.unwrap();
    assert_eq!(
        snap["actions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == draft["id"])
            .unwrap()["revision_feedback"]["feedback"],
        "Do not quote prices yet; ask seat count first."
    );
    assert_eq!(
        snap["editions"][0]["revision_feedback"]["feedback"],
        "Shorten intro paragraph."
    );
    assert_eq!(
        snap["plans"][0]["revision_feedback"]["feedback"],
        "Delay touch by one week."
    );
}

#[sqlx::test]
async fn edition_decide_approves_and_declines_with_same_guards_as_crm(db: PgPool) {
    let d = ConsoleDesk::new(&db).await;
    let other = ConsoleDesk::new(&db).await;
    let (c1, c2) = (d.person("Ada").await, d.person("Ben").await);

    d.own(
        "agent_set",
        json!({"id": d.agent.id, "enabled": true, "can_write": true, "can_publish": true, "send_mode": "review"}),
    )
    .await;
    for c in [&c1, &c2] {
        d.own(
            "subscription_set",
            json!({"contact_id": c["id"], "topic": "digest", "subscribed": true, "evidence": "Signup checkbox"}),
        )
        .await;
    }

    let ed1 = d
        .ask(
            "newsletter_publish",
            json!({"topic": "digest", "subject": "Issue 1", "body": "Body 1", "max_recipients": 10}),
        )
        .await;
    // Cross-workspace refused.
    assert!(
        run_edition_decide(
            &db,
            &other.owner,
            json!({"id": ed1["id"], "approve": true}),
            Some(&Uuid::new_v4().to_string()),
        )
        .await
        .is_err()
    );

    let key = Uuid::new_v4().to_string();
    let approved = run_edition_decide(
        &db,
        &d.owner,
        json!({"id": ed1["id"], "approve": true}),
        Some(&key),
    )
    .await
    .unwrap();
    assert_eq!(
        (&approved["updated"], &approved["skipped"]),
        (&json!(2), &json!(0))
    );
    // Idempotent replay succeeds with identical payload.
    assert_eq!(
        run_edition_decide(
            &db,
            &d.owner,
            json!({"id": ed1["id"], "approve": true}),
            Some(&key),
        )
        .await
        .unwrap(),
        approved
    );
    let st1 = d.ask("newsletter_status", json!({"id": ed1["id"]})).await;
    assert_eq!((&st1["pending"], &st1["simulated"]), (&json!(0), &json!(2)));

    // Second edition declined atomically.
    let ed2 = d
        .ask(
            "newsletter_publish",
            json!({"topic": "digest", "subject": "Issue 2", "body": "Body 2", "max_recipients": 10}),
        )
        .await;
    let declined = run_edition_decide(
        &db,
        &d.owner,
        json!({"id": ed2["id"], "approve": false}),
        Some(&Uuid::new_v4().to_string()),
    )
    .await
    .unwrap();
    assert_eq!(declined["updated"], 2);
    let st2 = d.ask("newsletter_status", json!({"id": ed2["id"]})).await;
    assert_eq!((&st2["pending"], &st2["rejected"]), (&json!(0), &json!(2)));
}

#[sqlx::test]
async fn snapshot_includes_referenced_contacts_beyond_cap_and_contact_detail_isolates_workspaces(
    db: PgPool,
) {
    let d = ConsoleDesk::new(&db).await;
    let other = ConsoleDesk::new(&db).await;

    let old_contact = d.person("Old Contact").await;
    let old_contact_id = id(&old_contact, "id").unwrap();
    let old_company = d
        .ask(
            "record_save",
            json!({"kind": "company", "title": "Old Company", "stage": "Archive"}),
        )
        .await;

    // Seed 501 newer contacts and 201 newer tasks so old_contact and old_company fall outside bounded slices.
    sqlx::query(
        r#"INSERT INTO contacts(workspace_id, name, email, company, updated_at)
           SELECT $1, 'Filler ' || g, 'filler-' || g || '@example.invalid', 'Filler Co', now() + (g || ' seconds')::interval
           FROM generate_series(1, 501) g"#,
    )
    .bind(d.owner.workspace_id)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO records(workspace_id, kind, title, updated_at)
           SELECT $1, 'task', 'Filler Task ' || g, now() + (g || ' seconds')::interval
           FROM generate_series(1, 201) g"#,
    )
    .bind(d.owner.workspace_id)
    .execute(&db)
    .await
    .unwrap();

    // Link a recent deal, audience, campaign plan, and one-off pending draft to the evicted contact/company.
    let deal = d
        .ask(
            "record_save",
            json!({
                "kind": "deal",
                "title": "Recent Deal",
                "parent_id": old_company["id"],
                "contact_ids": [old_contact["id"]]
            }),
        )
        .await;
    sqlx::query("UPDATE records SET updated_at=now() + interval '10 minutes' WHERE id=$1")
        .bind(id(&deal, "id").unwrap())
        .execute(&db)
        .await
        .unwrap();

    let sender = d
        .own(
            "sender_save",
            json!({"name": "Desk", "channel": "email", "address": "desk@example.invalid"}),
        )
        .await;
    let audience = d
        .ask(
            "audience_save",
            json!({"name": "Bounded Audience", "contact_ids": [old_contact["id"]]}),
        )
        .await;
    let campaign = d
        .ask(
            "campaign_save",
            json!({"name": "Bounded Campaign", "audience_id": audience["id"], "brief": "Reach older contacts", "status": "active"}),
        )
        .await;
    let plan = d
        .ask(
            "plan_save",
            json!({
                "campaign_id": campaign["id"],
                "contact_id": old_contact["id"],
                "contact_version": old_contact["version"],
                "touches": [{"channel": "email", "sender_id": sender["id"], "subject": "Check in", "body": "Hello", "due_at": "2031-03-04T15:00:00Z"}]
            }),
        )
        .await;
    let draft = d
        .ask(
            "message_send",
            json!({"contact_id": old_contact["id"], "version": old_contact["version"], "subject": "Hello again", "body": "Checking in"}),
        )
        .await;

    let state = snapshot(&db, &d.owner).await.unwrap();
    let contacts = state["contacts"].as_array().unwrap();
    let records = state["records"].as_array().unwrap();
    assert_eq!(contacts.len(), 500);
    assert_eq!(records.len(), 200);
    assert!(!contacts.iter().any(|c| c["id"] == old_contact["id"]));
    assert!(!records.iter().any(|r| r["id"] == old_company["id"]));

    // Referenced contact & campaign metadata stay available on plans and actions beyond the 500 cap.
    let plan_row = state["plans"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == plan["id"])
        .unwrap();
    assert_eq!(plan_row["contact"]["id"], old_contact["id"]);
    assert_eq!(plan_row["contact"]["name"], "Old Contact");
    assert_eq!(plan_row["contact"]["suppressed"], false);
    assert_eq!(plan_row["audience_member_active"], true);
    assert_eq!(plan_row["campaign_name"], "Bounded Campaign");

    let action_row = state["actions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == draft["id"])
        .unwrap();
    assert_eq!(action_row["contact"]["id"], old_contact["id"]);
    assert_eq!(action_row["contact"]["name"], "Old Contact");

    // Recent deal includes unloaded parent title & kind.
    let deal_row = records.iter().find(|r| r["id"] == deal["id"]).unwrap();
    assert_eq!(deal_row["parent_id"], old_company["id"]);
    assert_eq!(deal_row["parent_title"], "Old Company");
    assert_eq!(deal_row["parent_kind"], "company");

    // On-demand owner contact detail works for evicted contacts and enforces auth & workspace isolation.
    let detail = contact_detail(&db, &d.owner, old_contact_id).await.unwrap();
    assert_eq!(detail["contact"]["name"], "Old Contact");
    assert!(
        detail["records"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == deal["id"])
    );
    assert_eq!(
        contact_detail(&db, &d.agent, old_contact_id)
            .await
            .unwrap_err()
            .to_string(),
        "Human access required"
    );
    assert!(
        contact_detail(&db, &other.owner, old_contact_id)
            .await
            .is_err()
    );
}

#[sqlx::test]
async fn snapshot_exposes_delivery_issues_daily_limits_unipile_readiness_and_hides_system_actors(
    db: PgPool,
) {
    let d = ConsoleDesk::new(&db).await;
    let other = ConsoleDesk::new(&db).await;

    // Seed a worker system actor and ensure console::snapshot hides it from agents.
    let sys_actor_id: Uuid = sqlx::query_scalar(
        "INSERT INTO actors(workspace_id,name,key_hash,enabled) VALUES($1,'Harksome delivery',$2,false) RETURNING id",
    )
    .bind(d.owner.workspace_id)
    .bind(Uuid::new_v4().as_bytes().to_vec())
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO system_actors(workspace_id,actor_id) VALUES($1,$2)")
        .bind(d.owner.workspace_id)
        .bind(sys_actor_id)
        .execute(&db)
        .await
        .unwrap();

    // Create simulation sender with custom daily_limit and disabled Unipile sender.
    let sim = d
        .own(
            "sender_save",
            json!({"name": "Desk", "channel": "email", "address": "desk@example.invalid", "daily_limit": 15}),
        )
        .await;
    let uni = d
        .own(
            "sender_save",
            json!({
                "name": "Unipile LinkedIn",
                "channel": "linkedin",
                "address": "fictional-li",
                "provider": "unipile",
                "credential_ref": "env:UNIPILE_CONSOLE_TEST",
                "enabled": false,
                "daily_limit": 25
            }),
        )
        .await;
    let uni_id: Uuid = uni["id"].as_str().unwrap().parse().unwrap();

    // Seed a Unipile account binding in credentials_required state with an error + open session.
    sqlx::query(
        "INSERT INTO unipile_accounts(workspace_id,sender_id,provider_account_id,provider_type,status,provider_status,last_error_code,last_error_detail)
         VALUES($1,$2,'acc_console_err','LINKEDIN','credentials_required','CREDENTIALS','errors/account_restricted','Checkpoint required')",
    )
    .bind(d.owner.workspace_id)
    .bind(uni_id)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO unipile_connect_sessions(workspace_id,sender_id,actor_id,flow_type,state_hash,target_provider_account_id,expires_at)
         VALUES($1,$2,$3,'reconnect',$4,'acc_console_err',now()+interval '30 minutes')",
    )
    .bind(d.owner.workspace_id)
    .bind(uni_id)
    .bind(d.owner.id)
    .bind(vec![7u8; 32])
    .execute(&db)
    .await
    .unwrap();

    // Seed an approved plan with two touches, mark touch 1 unknown + unresolved delivery_job, and hold touch 2.
    let person = d.person("Noor Harris").await;
    let aud = d
        .ask(
            "audience_save",
            json!({"name": "Issue cohort", "contact_ids": [person["id"]]}),
        )
        .await;
    let camp = d
        .ask(
            "campaign_save",
            json!({"name": "Follow-up", "audience_id": aud["id"], "status": "active"}),
        )
        .await;
    let plan = d
        .ask(
            "plan_save",
            json!({
                "campaign_id": camp["id"],
                "contact_id": person["id"],
                "contact_version": person["version"],
                "touches": [
                    {"channel": "email", "sender_id": sim["id"], "subject": "Touch 1", "body": "First note", "due_at": "2031-03-04T10:00:00Z"},
                    {"channel": "email", "sender_id": sim["id"], "subject": "Touch 2", "body": "Second note", "due_at": "2031-03-06T10:00:00Z"}
                ]
            }),
        )
        .await;
    d.own(
        "plan_decide",
        json!({"id": plan["id"], "version": 1, "approve": true}),
    )
    .await;

    let plan_id: Uuid = plan["id"].as_str().unwrap().parse().unwrap();
    let contact_id: Uuid = person["id"].as_str().unwrap().parse().unwrap();
    let sim_id: Uuid = sim["id"].as_str().unwrap().parse().unwrap();
    let touch1_id: Uuid = plan["touches"][0]["id"].as_str().unwrap().parse().unwrap();
    let touch2_id: Uuid = plan["touches"][1]["id"].as_str().unwrap().parse().unwrap();

    let action_id: Uuid = sqlx::query_scalar(
        "INSERT INTO actions(workspace_id,actor_id,contact_id,contact_version,recipient,subject,body,status,channel,sender_id,plan_id,plan_version,touch_id,decided_at)
         VALUES($1,$2,$3,1,$4,'Touch 1','First note','unknown','email',$5,$6,1,$7,now()) RETURNING id",
    )
    .bind(d.owner.workspace_id)
    .bind(d.agent.id)
    .bind(contact_id)
    .bind(person["email"].as_str().unwrap())
    .bind(sim_id)
    .bind(plan_id)
    .bind(touch1_id)
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO delivery_jobs(workspace_id,action_id,provider,attempts,last_attempt_at,resend,reason)
         VALUES($1,$2,'simulation',1,now(),false,'no answer from provider')",
    )
    .bind(d.owner.workspace_id)
    .bind(action_id)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO touch_holds(workspace_id,touch_id,reason,since) VALUES($1,$2,'daily limit',now())",
    )
    .bind(d.owner.workspace_id)
    .bind(touch2_id)
    .execute(&db)
    .await
    .unwrap();

    // Updating daily_limit alone preserves plan approval.
    d.own(
        "sender_save",
        json!({"id": sim["id"], "version": 1, "daily_limit": 20}),
    )
    .await;
    assert_eq!(
        d.ask("plan_get", json!({"id": plan["id"]})).await["approval"],
        "approved"
    );

    let state = snapshot(&db, &d.owner).await.unwrap();

    // System actor is excluded from console agents.
    assert!(
        !state["agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["id"] == json!(sys_actor_id))
    );

    // Senders expose daily_limit, Unipile binding/errors, readiness, and open_connect_sessions.
    let sim_row = state["senders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == sim["id"])
        .unwrap();
    assert_eq!(sim_row["daily_limit"], 20);
    assert_eq!(sim_row["readiness"]["connection_status"], "simulation_only");

    let uni_row = state["senders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == uni["id"])
        .unwrap();
    assert_eq!(uni_row["daily_limit"], 25);
    assert_eq!(uni_row["availability"], "disabled");
    assert_eq!(uni_row["open_connect_sessions"], 1);
    assert_eq!(
        uni_row["unipile_account"]["provider_account_id"],
        "acc_console_err"
    );
    assert_eq!(
        uni_row["unipile_account"]["last_error_code"],
        "errors/account_restricted"
    );
    assert_eq!(
        uni_row["unipile_account"]["last_error_detail"],
        "Checkpoint required"
    );
    assert_eq!(
        uni_row["readiness"]["connection_status"],
        "reconnect_required"
    );
    assert_eq!(uni_row["readiness"]["account_ready"], false);
    assert_eq!(uni_row["readiness"]["ready_for_delivery"], false);
    let blockers = uni_row["readiness"]["blockers"].as_array().unwrap();
    assert!(blockers.contains(&json!("live_providers_disabled")));
    assert!(blockers.contains(&json!("account_credentials_required")));

    // Plans expose touch hold reason; delivery_issues surfaces both unknown delivery and held touch.
    let p0 = &state["plans"][0];
    assert_eq!(p0["touches"][1]["hold"], "daily limit");
    let issues = state["delivery_issues"].as_array().unwrap();
    assert_eq!(issues.len(), 2);
    let unknown_issue = issues.iter().find(|x| x["id"] == json!(touch1_id)).unwrap();
    assert_eq!(unknown_issue["delivery_id"], json!(action_id));
    assert_eq!(unknown_issue["state"], "unknown");
    assert_eq!(unknown_issue["later_touches"], 1);
    let held_issue = issues.iter().find(|x| x["id"] == json!(touch2_id)).unwrap();
    assert_eq!(held_issue["state"], "not_sent");
    assert_eq!(held_issue["reason"], "daily limit");

    // Agent cannot authorize delivery_resolve; owner can resolve unknown -> delivered.
    assert_eq!(
        d.send(
            &d.agent,
            "delivery_resolve",
            json!({"id": action_id, "outcome": "delivered"})
        )
        .await
        .unwrap_err()
        .to_string(),
        "Human authority required"
    );
    let resolved = d
        .own(
            "delivery_resolve",
            json!({"id": action_id, "outcome": "delivered"}),
        )
        .await;
    assert_eq!(resolved["status"], "simulated");
    let state_after = snapshot(&db, &d.owner).await.unwrap();
    assert!(
        !state_after["delivery_issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x["delivery_id"] == json!(action_id))
    );

    // Other workspace cannot see delivery issues or Unipile account details.
    let foreign = snapshot(&db, &other.owner).await.unwrap().to_string();
    assert!(!foreign.contains("acc_console_err"));
    assert!(!foreign.contains(&action_id.to_string()));
}

#[sqlx::test]
async fn snapshot_distinguishes_worker_delivery_states_reasons_and_unknown_resolution(db: PgPool) {
    let d = ConsoleDesk::new(&db).await;

    let sim = d
        .own(
            "sender_save",
            json!({"name": "Desk", "channel": "email", "address": "desk@example.invalid"}),
        )
        .await;
    let person = d.person("Casey State").await;
    let aud = d
        .ask(
            "audience_save",
            json!({"name": "States cohort", "contact_ids": [person["id"]]}),
        )
        .await;
    let camp = d
        .ask(
            "campaign_save",
            json!({"name": "States campaign", "audience_id": aud["id"], "status": "active"}),
        )
        .await;
    let plan = d
        .ask(
            "plan_save",
            json!({
                "campaign_id": camp["id"],
                "contact_id": person["id"],
                "contact_version": person["version"],
                "touches": [
                    {"channel": "email", "sender_id": sim["id"], "subject": "T1 confirmed", "body": "Body 1", "due_at": "2031-03-04T10:00:00Z"},
                    {"channel": "email", "sender_id": sim["id"], "subject": "T2 accepted", "body": "Body 2", "due_at": "2031-03-05T10:00:00Z"},
                    {"channel": "email", "sender_id": sim["id"], "subject": "T3 dispatching", "body": "Body 3", "due_at": "2031-03-06T10:00:00Z"},
                    {"channel": "email", "sender_id": sim["id"], "subject": "T4 unknown", "body": "Body 4", "due_at": "2031-03-07T10:00:00Z"},
                    {"channel": "email", "sender_id": sim["id"], "subject": "T5 failed", "body": "Body 5", "due_at": "2031-03-08T10:00:00Z"}
                ]
            }),
        )
        .await;
    d.own(
        "plan_decide",
        json!({"id": plan["id"], "version": 1, "approve": true}),
    )
    .await;

    let plan_id: Uuid = plan["id"].as_str().unwrap().parse().unwrap();
    let contact_id: Uuid = person["id"].as_str().unwrap().parse().unwrap();
    let sim_id: Uuid = sim["id"].as_str().unwrap().parse().unwrap();

    let specs = [
        ("simulated", None, true),
        ("simulated_accepted", None, true),
        ("dispatching", None, true),
        ("unknown", Some("no answer from provider"), false),
        ("failed", Some("simulated refusal"), false),
    ];
    let mut action_ids = Vec::new();
    for (idx, (status, reason, resend)) in specs.into_iter().enumerate() {
        let touch_id: Uuid = plan["touches"][idx]["id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let subj = plan["touches"][idx]["subject"].as_str().unwrap();
        let action_id: Uuid = sqlx::query_scalar(
            "INSERT INTO actions(workspace_id,actor_id,contact_id,contact_version,recipient,subject,body,status,channel,sender_id,plan_id,plan_version,touch_id,decided_at)
             VALUES($1,$2,$3,1,$4,$5,'Body',$6,'email',$7,$8,1,$9,now()) RETURNING id",
        )
        .bind(d.owner.workspace_id)
        .bind(d.agent.id)
        .bind(contact_id)
        .bind(person["email"].as_str().unwrap())
        .bind(subj)
        .bind(status)
        .bind(sim_id)
        .bind(plan_id)
        .bind(touch_id)
        .fetch_one(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO delivery_jobs(workspace_id,action_id,provider,attempts,last_attempt_at,resend,reason)
             VALUES($1,$2,'simulation',1,now(),$3,$4)",
        )
        .bind(d.owner.workspace_id)
        .bind(action_id)
        .bind(resend)
        .bind(reason)
        .execute(&db)
        .await
        .unwrap();
        action_ids.push(action_id);
    }

    // Snapshot touches and actions carry exact worker status + delivery_reason + delivery_checking.
    let state = snapshot(&db, &d.owner).await.unwrap();
    let touches = state["plans"][0]["touches"].as_array().unwrap();
    assert_eq!(touches[0]["delivery_status"], "simulated");
    assert_eq!(touches[1]["delivery_status"], "simulated_accepted");
    assert_eq!(touches[2]["delivery_status"], "dispatching");
    assert_eq!(touches[3]["delivery_status"], "unknown");
    assert_eq!(touches[3]["delivery_reason"], "no answer from provider");
    assert_eq!(touches[3]["delivery_checking"], false);
    assert_eq!(touches[4]["delivery_status"], "failed");
    assert_eq!(touches[4]["delivery_reason"], "simulated refusal");

    // Matches MCP plan_list worker counts: only simulated (1) is delivered; accepted+dispatching+unknown (3) are unconfirmed.
    let listed = d.ask("plan_list", json!({"campaign_id": camp["id"]})).await;
    assert_eq!(listed["plans"][0]["delivered"], 1);
    assert_eq!(listed["plans"][0]["unconfirmed"], 3);

    // delivery_check is authorized for simulated_accepted and unknown, refused for failed and simulated.
    let checked_acc = d.own("delivery_check", json!({"id": action_ids[1]})).await;
    assert_eq!(checked_acc["checking"], true);
    let checked_unk = d.own("delivery_check", json!({"id": action_ids[3]})).await;
    assert_eq!(checked_unk["checking"], true);
    assert!(
        d.send(&d.owner, "delivery_check", json!({"id": action_ids[4]}))
            .await
            .is_err()
    );
    assert!(
        d.send(&d.owner, "delivery_check", json!({"id": action_ids[0]}))
            .await
            .is_err()
    );

    let after_check = snapshot(&db, &d.owner).await.unwrap();
    assert_eq!(
        after_check["plans"][0]["touches"][3]["delivery_checking"],
        true
    );

    // Agent cannot resolve unknown delivery; owner can resolve unknown -> not_delivered (and retry/delivered).
    assert_eq!(
        d.send(
            &d.agent,
            "delivery_resolve",
            json!({"id": action_ids[3], "outcome": "not_delivered"})
        )
        .await
        .unwrap_err()
        .to_string(),
        "Human authority required"
    );
    let skipped_unknown = d
        .own(
            "delivery_resolve",
            json!({"id": action_ids[3], "outcome": "not_delivered"}),
        )
        .await;
    assert_eq!(skipped_unknown["status"], "failed");

    let after_resolve = snapshot(&db, &d.owner).await.unwrap();
    let t4 = &after_resolve["plans"][0]["touches"][3];
    assert_eq!(t4["delivery_status"], "failed");
    assert_eq!(t4["delivery_reason"], "owner: not delivered");
    assert!(!t4["delivery_resolved_at"].is_null());
    assert!(
        !after_resolve["delivery_issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x["delivery_id"] == json!(action_ids[3]))
    );
}

#[sqlx::test]
async fn snapshot_exposes_agent_autonomy_modes_across_transitions(db: PgPool) {
    let d = ConsoleDesk::new(&db).await;

    let agent_row = |state: &Value| {
        state["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == json!(d.agent.id))
            .unwrap()
            .clone()
    };

    let initial = snapshot(&db, &d.owner).await.unwrap();
    let row = agent_row(&initial);
    assert_eq!(
        (&row["send_mode"], &row["autonomy_mode"]),
        (&json!("review"), &json!("review"))
    );

    // Legacy allow maps to campaign.
    d.own(
        "agent_set",
        json!({"id": d.agent.id, "enabled": true, "can_write": true, "send_mode": "allow"}),
    )
    .await;
    let state = snapshot(&db, &d.owner).await.unwrap();
    let row = agent_row(&state);
    assert_eq!(
        (&row["send_mode"], &row["autonomy_mode"]),
        (&json!("allow"), &json!("campaign"))
    );

    // Autonomous mode surfaces in console snapshot.
    d.own(
        "agent_set",
        json!({
            "id": d.agent.id,
            "enabled": true,
            "can_write": true,
            "send_mode": "allow",
            "autonomy_mode": "autonomous"
        }),
    )
    .await;
    let state = snapshot(&db, &d.owner).await.unwrap();
    let row = agent_row(&state);
    assert_eq!(
        (&row["send_mode"], &row["autonomy_mode"]),
        (&json!("allow"), &json!("autonomous"))
    );

    // Independent blocked deny retains the previous autonomy preference.
    d.own(
        "agent_set",
        json!({"id": d.agent.id, "enabled": true, "can_write": true, "send_mode": "deny"}),
    )
    .await;
    let state = snapshot(&db, &d.owner).await.unwrap();
    let row = agent_row(&state);
    assert_eq!(
        (&row["send_mode"], &row["autonomy_mode"]),
        (&json!("deny"), &json!("autonomous"))
    );
}

#[sqlx::test]
async fn console_relabels_only_legacy_delivery_system_actors_without_mutating_db(db: PgPool) {
    let d = ConsoleDesk::new(&db).await;
    let suffixed = ConsoleDesk::new(&db).await;
    let custom = ConsoleDesk::new(&db).await;

    // 1. Exact "Comet delivery" system actor in workspace `d`, alongside an ordinary agent
    //    named "Comet delivery <uuid>".
    let sys_exact: Uuid = sqlx::query_scalar(
        "INSERT INTO actors(workspace_id,name,key_hash,enabled) VALUES($1,'Comet delivery',$2,false) RETURNING id",
    )
    .bind(d.owner.workspace_id)
    .bind(Uuid::new_v4().as_bytes().to_vec())
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO system_actors(workspace_id,actor_id) VALUES($1,$2)")
        .bind(d.owner.workspace_id)
        .bind(sys_exact)
        .execute(&db)
        .await
        .unwrap();

    let ordinary_uuid_name = format!("Comet delivery {}", Uuid::new_v4());
    let ordinary_uuid_agent =
        make_actor(&db, d.owner.workspace_id, &ordinary_uuid_name, false).await;

    let person_d = d.person("Mira Lin").await;
    let person_d_id = id(&person_d, "id").unwrap();
    let sim = d
        .own(
            "sender_save",
            json!({"name": "Desk", "channel": "email", "address": "desk@example.invalid"}),
        )
        .await;
    let aud = d
        .ask(
            "audience_save",
            json!({"name": "Label cohort", "contact_ids": [person_d["id"]]}),
        )
        .await;
    let camp = d
        .ask(
            "campaign_save",
            json!({"name": "Label campaign", "audience_id": aud["id"], "status": "active"}),
        )
        .await;
    let plan = d
        .ask(
            "plan_save",
            json!({
                "campaign_id": camp["id"],
                "contact_id": person_d["id"],
                "contact_version": person_d["version"],
                "touches": [{"channel": "email", "sender_id": sim["id"], "subject": "Hi", "body": "Body", "due_at": "2031-03-04T10:00:00Z"}]
            }),
        )
        .await;
    let plan_id = id(&plan, "id").unwrap();

    sqlx::query(
        "INSERT INTO events(workspace_id,actor_id,kind,contact_id,detail) VALUES($1,$2,'delivery.confirmed',$3,'{}'::jsonb)",
    )
    .bind(d.owner.workspace_id)
    .bind(sys_exact)
    .bind(person_d_id)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO events(workspace_id,actor_id,kind,contact_id,detail) VALUES($1,$2,'plan.revision_requested',$3,$4)",
    )
    .bind(d.owner.workspace_id)
    .bind(sys_exact)
    .bind(person_d_id)
    .bind(json!({"id": plan_id, "version": 1, "feedback": "Legacy worker note"}))
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO plan_decisions(workspace_id,plan_id,plan_version,actor_id,approved) VALUES($1,$2,1,$3,true)",
    )
    .bind(d.owner.workspace_id)
    .bind(plan_id)
    .bind(sys_exact)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO events(workspace_id,actor_id,kind,contact_id,detail) VALUES($1,$2,'memory.added',$3,'{\"text\":\"Ordinary agent note\"}'::jsonb)",
    )
    .bind(d.owner.workspace_id)
    .bind(ordinary_uuid_agent.id)
    .bind(person_d_id)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO plan_versions(workspace_id,id,version,actor_id,snapshot) VALUES($1,$2,2,$3,'{\"status\":\"stopped\"}'::jsonb),($1,$2,3,$4,'{\"status\":\"paused\"}'::jsonb)",
    )
    .bind(d.owner.workspace_id)
    .bind(plan_id)
    .bind(sys_exact)
    .bind(ordinary_uuid_agent.id)
    .execute(&db)
    .await
    .unwrap();

    let state_d = snapshot(&db, &d.owner).await.unwrap();
    let events_d = state_d["events"].as_array().unwrap();
    assert_eq!(
        events_d
            .iter()
            .find(|e| e["actor_id"] == json!(sys_exact) && e["kind"] == "delivery.confirmed")
            .unwrap()["actor"],
        "Harksome delivery"
    );
    assert_eq!(
        events_d
            .iter()
            .find(|e| e["actor_id"] == json!(ordinary_uuid_agent.id))
            .unwrap()["actor"],
        ordinary_uuid_name
    );
    assert_eq!(
        events_d
            .iter()
            .find(|e| e["actor_id"] == json!(d.agent.id))
            .unwrap()["actor"],
        "Codex"
    );
    assert_eq!(
        state_d["plans"][0]["latest_decision"]["actor"],
        "Harksome delivery"
    );
    assert_eq!(
        state_d["plans"][0]["revision_feedback"]["actor"],
        "Harksome delivery"
    );

    let detail_d = contact_detail(&db, &d.owner, person_d_id).await.unwrap();
    let history_d = detail_d["events"].as_array().unwrap();
    assert_eq!(
        history_d
            .iter()
            .find(|e| e["actor_id"] == json!(sys_exact) && e["kind"] == "delivery.confirmed")
            .unwrap()["actor"],
        "Harksome delivery"
    );
    assert_eq!(
        history_d
            .iter()
            .find(|e| e["actor_id"] == json!(ordinary_uuid_agent.id))
            .unwrap()["actor"],
        ordinary_uuid_name
    );

    let owner_plan_history = d
        .own(
            "outreach_history",
            json!({"kind": "plan", "id": plan["id"]}),
        )
        .await;
    let owner_plan_versions = owner_plan_history["versions"].as_array().unwrap();
    assert_eq!(owner_plan_versions[0]["actor"], ordinary_uuid_name);
    assert_eq!(owner_plan_versions[1]["actor"], "Harksome delivery");
    assert_eq!(owner_plan_versions[2]["actor"], "Codex");
    let agent_plan_history = d
        .ask(
            "outreach_history",
            json!({"kind": "plan", "id": plan["id"]}),
        )
        .await;
    assert_eq!(agent_plan_history["versions"][1]["actor"], "Comet delivery");

    // 2. UUID-suffixed "Comet delivery <uuid>" system actor preserves its suffix, while an
    //    ordinary agent named exact "Comet delivery" in the same workspace is untouched.
    let suffix = Uuid::new_v4();
    let legacy_suffixed = format!("Comet delivery {suffix}");
    let expected_suffixed = format!("Harksome delivery {suffix}");
    let sys_suffixed: Uuid = sqlx::query_scalar(
        "INSERT INTO actors(workspace_id,name,key_hash,enabled) VALUES($1,$2,$3,false) RETURNING id",
    )
    .bind(suffixed.owner.workspace_id)
    .bind(&legacy_suffixed)
    .bind(Uuid::new_v4().as_bytes().to_vec())
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO system_actors(workspace_id,actor_id) VALUES($1,$2)")
        .bind(suffixed.owner.workspace_id)
        .bind(sys_suffixed)
        .execute(&db)
        .await
        .unwrap();
    let ordinary_exact =
        make_actor(&db, suffixed.owner.workspace_id, "Comet delivery", false).await;

    let person_s = suffixed.person("Omar Patel").await;
    let person_s_id = id(&person_s, "id").unwrap();
    sqlx::query(
        "INSERT INTO events(workspace_id,actor_id,kind,contact_id,detail) VALUES($1,$2,'delivery.confirmed',$3,'{}'::jsonb)",
    )
    .bind(suffixed.owner.workspace_id)
    .bind(sys_suffixed)
    .bind(person_s_id)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO events(workspace_id,actor_id,kind,contact_id,detail) VALUES($1,$2,'memory.added',$3,'{\"text\":\"Named Comet delivery\"}'::jsonb)",
    )
    .bind(suffixed.owner.workspace_id)
    .bind(ordinary_exact.id)
    .bind(person_s_id)
    .execute(&db)
    .await
    .unwrap();

    let state_s = snapshot(&db, &suffixed.owner).await.unwrap();
    let events_s = state_s["events"].as_array().unwrap();
    assert_eq!(
        events_s
            .iter()
            .find(|e| e["actor_id"] == json!(sys_suffixed))
            .unwrap()["actor"],
        expected_suffixed
    );
    assert_eq!(
        events_s
            .iter()
            .find(|e| e["actor_id"] == json!(ordinary_exact.id))
            .unwrap()["actor"],
        "Comet delivery"
    );
    assert_eq!(
        state_s["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == json!(ordinary_exact.id))
            .unwrap()["name"],
        "Comet delivery"
    );

    let detail_s = contact_detail(&db, &suffixed.owner, person_s_id)
        .await
        .unwrap();
    let history_s = detail_s["events"].as_array().unwrap();
    assert_eq!(
        history_s
            .iter()
            .find(|e| e["actor_id"] == json!(sys_suffixed))
            .unwrap()["actor"],
        expected_suffixed
    );
    assert_eq!(
        history_s
            .iter()
            .find(|e| e["actor_id"] == json!(ordinary_exact.id))
            .unwrap()["actor"],
        "Comet delivery"
    );

    let sender_s = suffixed
        .own(
            "sender_save",
            json!({"name": "Desk", "channel": "email", "address": "desk@example.invalid"}),
        )
        .await;
    let sender_s_id = id(&sender_s, "id").unwrap();
    sqlx::query(
        "INSERT INTO sender_versions(workspace_id,id,version,actor_id,snapshot) VALUES($1,$2,2,$3,'{}'::jsonb),($1,$2,3,$4,'{}'::jsonb)",
    )
    .bind(suffixed.owner.workspace_id)
    .bind(sender_s_id)
    .bind(sys_suffixed)
    .bind(ordinary_exact.id)
    .execute(&db)
    .await
    .unwrap();
    let owner_sender_history = suffixed
        .own(
            "outreach_history",
            json!({"kind": "sender", "id": sender_s["id"]}),
        )
        .await;
    let owner_sender_versions = owner_sender_history["versions"].as_array().unwrap();
    assert_eq!(owner_sender_versions[0]["actor"], "Comet delivery");
    assert_eq!(owner_sender_versions[1]["actor"], expected_suffixed);
    let agent_sender_history = suffixed
        .ask(
            "outreach_history",
            json!({"kind": "sender", "id": sender_s["id"]}),
        )
        .await;
    assert_eq!(
        agent_sender_history["versions"][1]["actor"],
        legacy_suffixed
    );

    // 3. System actor with a non-UUID suffix stays untouched.
    let sys_custom: Uuid = sqlx::query_scalar(
        "INSERT INTO actors(workspace_id,name,key_hash,enabled) VALUES($1,'Comet delivery custom',$2,false) RETURNING id",
    )
    .bind(custom.owner.workspace_id)
    .bind(Uuid::new_v4().as_bytes().to_vec())
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO system_actors(workspace_id,actor_id) VALUES($1,$2)")
        .bind(custom.owner.workspace_id)
        .bind(sys_custom)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO events(workspace_id,actor_id,kind,contact_id,detail) VALUES($1,$2,'delivery.confirmed',NULL,'{}'::jsonb)",
    )
    .bind(custom.owner.workspace_id)
    .bind(sys_custom)
    .execute(&db)
    .await
    .unwrap();

    let state_c = snapshot(&db, &custom.owner).await.unwrap();
    assert_eq!(
        state_c["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["actor_id"] == json!(sys_custom))
            .unwrap()["actor"],
        "Comet delivery custom"
    );

    // Underlying database rows are never rewritten.
    let stored_exact: String = sqlx::query_scalar("SELECT name FROM actors WHERE id=$1")
        .bind(sys_exact)
        .fetch_one(&db)
        .await
        .unwrap();
    let stored_suffixed: String = sqlx::query_scalar("SELECT name FROM actors WHERE id=$1")
        .bind(sys_suffixed)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(stored_exact, "Comet delivery");
    assert_eq!(stored_suffixed, legacy_suffixed);
}
