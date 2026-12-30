//! Each test gets its own disposable database from DATABASE_URL. All people and addresses are fictional.
use super::*;
#[path = "lifecycle_test.rs"]
mod lifecycle_tests;

pub(in crate::crm) struct Desk {
    pub(in crate::crm) db: PgPool,
    pub(in crate::crm) owner: Actor,
    pub(in crate::crm) agent: Actor,
}
impl Desk {
    pub(in crate::crm) async fn new(db: &PgPool) -> Self {
        let w = sqlx::query_scalar("INSERT INTO workspaces(name) VALUES('Fictional') RETURNING id")
            .fetch_one(db)
            .await
            .unwrap();
        Self {
            db: db.clone(),
            owner: actor(db, w, "Owner", true).await,
            agent: actor(db, w, "Planner", false).await,
        }
    }
    pub(in crate::crm) async fn send(&self, a: &Actor, name: &str, mut v: Value) -> Result<Value> {
        let key = Uuid::new_v4().to_string();
        if !a.human {
            v["request_id"] = json!(key);
        }
        run(&self.db, a, name, v, Some(&key)).await
    }
    pub(in crate::crm) async fn own(&self, name: &str, v: Value) -> Value {
        self.send(&self.owner, name, v).await.unwrap()
    }
    pub(in crate::crm) async fn ask(&self, name: &str, v: Value) -> Value {
        self.send(&self.agent, name, v).await.unwrap()
    }
    /// The refusal text a caller would see.
    pub(in crate::crm) async fn refused(&self, a: &Actor, name: &str, v: Value) -> String {
        public_error(&self.send(a, name, v).await.expect_err(name))
    }
    pub(in crate::crm) async fn person(&self, name: &str) -> Value {
        self.ask(
            "contact_create",
            json!({"name":name,"email":format!("{}@example.invalid", Uuid::new_v4())}),
        )
        .await
    }
    pub(in crate::crm) async fn sender(&self, channel: &str, address: &str) -> Value {
        self.own(
            "sender_save",
            json!({"name":channel,"channel":channel,"address":address}),
        )
        .await
    }
    pub(in crate::crm) async fn campaign(&self, contacts: &[&Value]) -> (Value, Value) {
        let ids: Vec<_> = contacts.iter().map(|c| &c["id"]).collect();
        let audience = self
            .ask("audience_save", json!({"name":"Pilot","contact_ids":ids}))
            .await;
        let campaign = self
            .ask(
                "campaign_save",
                json!({"name":"Spring","audience_id":audience["id"],"status":"active"}),
            )
            .await;
        (audience, campaign)
    }
    pub(in crate::crm) async fn plan(
        &self,
        campaign: &Value,
        contact: &Value,
        touches: Value,
    ) -> Value {
        self.ask("plan_save", json!({"campaign_id":campaign["id"],"contact_id":contact["id"],"contact_version":contact["version"],"touches":touches})).await
    }
    pub(in crate::crm) async fn approve(&self, plan: &Value) -> Value {
        self.own(
            "plan_decide",
            json!({"id":plan["id"],"version":plan["version"],"approve":true}),
        )
        .await
    }
    pub(in crate::crm) async fn get(&self, plan: &Value) -> Value {
        self.ask("plan_get", json!({"id":plan["id"]})).await
    }
    /// One contact with an approved single-touch plan.
    pub(in crate::crm) async fn approved(&self) -> (Value, Value, Value, Value) {
        let c = self.person("Robin").await;
        let s = self.sender("email", "desk@example.invalid").await;
        let (audience, campaign) = self.campaign(&[&c]).await;
        let p = self.plan(&campaign, &c, json!([mail(&s, "Hello")])).await;
        assert_eq!(p["approval"], "pending");
        let p = self.approve(&p).await;
        assert_eq!(p["approval"], "approved");
        (c, s, audience, p)
    }
}
async fn actor(db: &PgPool, w: Uuid, name: &str, human: bool) -> Actor {
    sqlx::query_as("INSERT INTO actors(workspace_id,name,key_hash,human,can_write,send_mode) VALUES($1,$2,$3,$4,true,$5) RETURNING *")
        .bind(w).bind(name).bind(Uuid::new_v4().as_bytes().to_vec()).bind(human).bind(if human { "deny" } else { "review" })
        .fetch_one(db).await.unwrap()
}
fn mail(sender: &Value, body: &str) -> Value {
    json!({"channel":"email","sender_id":sender["id"],"subject":"Question","body":body,"due_at":"2031-03-04T09:00:00+01:00"})
}
/// Insert the delivery a future worker would record.
async fn deliver(db: &PgPool, plan: &Value, touch: &Value) -> sqlx::Result<Uuid> {
    sqlx::query_scalar("INSERT INTO actions(workspace_id,actor_id,contact_id,contact_version,recipient,subject,body,status,channel,sender_id,plan_id,plan_version,touch_id) SELECT p.workspace_id,p.actor_id,p.contact_id,p.contact_version,t.recipient,t.subject,t.body,'simulated',t.channel,t.sender_id,p.id,p.version,t.id FROM outreach_plans p JOIN plan_touches t ON t.workspace_id=p.workspace_id AND t.plan_id=p.id WHERE p.id=$1 AND t.id=$2 RETURNING id")
        .bind(id(plan, "id").unwrap()).bind(id(touch, "id").unwrap()).fetch_one(db).await
}
fn constraint(e: sqlx::Error) -> String {
    e.as_database_error()
        .unwrap()
        .constraint()
        .unwrap_or("")
        .into()
}

#[sqlx::test]
async fn two_contacts_in_one_campaign_have_different_plans(db: PgPool) {
    let d = Desk::new(&db).await;
    let (a, b) = (d.person("Ada").await, d.person("Ben").await);
    let post = d.sender("email", "desk@example.invalid").await;
    let social = d.sender("linkedin", "fictional-desk").await;
    let b = d.own("contact_address_set", json!({"contact_id":b["id"],"version":b["version"],"channel":"linkedin","address":"fictional-ben"})).await;
    let b = json!({"id":b["contact_id"],"version":b["version"]});
    let (_, campaign) = d.campaign(&[&a, &b]).await;
    let first = d
        .plan(&campaign, &a, json!([mail(&post, "Ada only")]))
        .await;
    let second = d.ask("plan_save", json!({"campaign_id":campaign["id"],"contact_id":b["id"],"contact_version":b["version"],
        "time_zone":"Europe/Lisbon","window_start":"09:30","window_end":"17:00","weekdays":[2,1],"stop_on":["meeting"],"stop_at":"2031-06-01T00:00:00Z",
        "touches":[{"channel":"linkedin","sender_id":social["id"],"body":"Ben one","due_at":"2031-03-01T10:00:00Z"},
            {"channel":"linkedin","sender_id":social["id"],"body":"Ben two","due_at":"2031-03-09T15:00:00Z"}, mail(&post, "Ben three")]})).await;
    assert_eq!(first["touches"].as_array().unwrap().len(), 1);
    assert_eq!(first["touches"][0]["recipient"], a["email"]);
    assert_eq!(first["stop_on"], json!(["reply", "opt_out", "suppressed"]));
    let touches = second["touches"].as_array().unwrap();
    let order: Vec<_> = touches
        .iter()
        .map(|x| x["body"].as_str().unwrap())
        .collect();
    assert_eq!(order, ["Ben one", "Ben three", "Ben two"]);
    assert_eq!(touches[0]["recipient"], "fictional-ben");
    assert_eq!(second["weekdays"], json!([1, 2]));
    assert_eq!(
        second["stop_on"],
        json!(["reply", "opt_out", "suppressed", "meeting"])
    );
    // Editing one plan leaves the other exactly as it was.
    d.ask("plan_save", json!({"id":second["id"],"version":1,"contact_version":b["version"],"touches":[mail(&post, "Ben again")]})).await;
    let mut unchanged = d.get(&first).await;
    // plan_get adds these two to what plan_save returned.
    for k in ["decisions", "owner_hold"] {
        unchanged.as_object_mut().unwrap().remove(k);
    }
    assert_eq!(unchanged, first);
    // One plan per contact in a campaign, and only for people in its audience.
    let again = json!({"campaign_id":campaign["id"],"contact_id":a["id"],"contact_version":a["version"],"touches":[mail(&post, "x")]});
    assert_eq!(
        d.refused(&d.agent, "plan_save", again.clone()).await,
        "A matching record already exists."
    );
    let outsider = d.person("Cleo").await;
    let mut other = again;
    other["contact_id"] = outsider["id"].clone();
    assert!(
        d.refused(&d.agent, "plan_save", other)
            .await
            .starts_with("Contact suppressed, outside")
    );
}

#[sqlx::test]
async fn stale_edits_are_rejected_and_change_nothing(db: PgPool) {
    let d = Desk::new(&db).await;
    let c = d.person("Robin").await;
    let s = d.sender("email", "desk@example.invalid").await;
    let (audience, campaign) = d.campaign(&[&c]).await;
    let p = d.plan(&campaign, &c, json!([mail(&s, "One")])).await;
    let edit = json!({"id":p["id"],"version":1,"contact_version":1,"touches":[mail(&s, "Two")]});
    d.ask("plan_save", edit.clone()).await;
    let stale = "Record unavailable or version changed. Refresh and retry.";
    assert_eq!(d.refused(&d.agent, "plan_save", edit).await, stale);
    d.ask(
        "campaign_save",
        json!({"id":campaign["id"],"version":1,"brief":"B"}),
    )
    .await;
    d.ask(
        "audience_save",
        json!({"id":audience["id"],"version":1,"name":"Next"}),
    )
    .await;
    d.own(
        "sender_save",
        json!({"id":s["id"],"version":1,"name":"Next"}),
    )
    .await;
    for (name, target) in [
        ("campaign_save", &campaign),
        ("audience_save", &audience),
        ("sender_save", &s),
    ] {
        let v = json!({"id":target["id"],"version":1,"name":"Lost update"});
        assert_eq!(d.refused(&d.owner, name, v).await, stale);
    }
    assert_eq!(
        d.refused(
            &d.owner,
            "plan_decide",
            json!({"id":p["id"],"version":1,"approve":true})
        )
        .await,
        stale
    );
    // A plan written against an old view of the person is stale too.
    d.own(
        "contact_update",
        json!({"id":c["id"],"version":1,"notes":"Changed"}),
    )
    .await;
    let old = json!({"id":p["id"],"version":2,"contact_version":1,"touches":[mail(&s, "Three")]});
    assert!(
        d.refused(&d.agent, "plan_save", old)
            .await
            .starts_with("Contact suppressed")
    );
    let now = d.get(&p).await;
    assert_eq!(
        (&now["version"], &now["touches"][0]["body"]),
        (&json!(2), &json!("Two"))
    );
    let history = d
        .ask("outreach_history", json!({"kind":"plan","id":p["id"]}))
        .await;
    assert_eq!(history["versions"].as_array().unwrap().len(), 2);
}

#[sqlx::test]
async fn changed_content_invalidates_approval(db: PgPool) {
    let d = Desk::new(&db).await;
    let (c, s, _, p) = d.approved().await;
    // Pausing and resuming changes nothing the owner approved.
    let paused = d
        .ask(
            "plan_save",
            json!({"id":p["id"],"version":1,"status":"paused"}),
        )
        .await;
    assert_eq!(
        (&paused["approval"], &paused["status"]),
        (&json!("approved"), &json!("paused"))
    );
    let p = d
        .ask(
            "plan_save",
            json!({"id":p["id"],"version":2,"status":"active"}),
        )
        .await;
    assert_eq!(p["approval"], "approved");
    let touch = &p["touches"][0];
    let mut body = mail(&s, "Different words");
    body["id"] = touch["id"].clone();
    let mut p = d
        .ask(
            "plan_save",
            json!({"id":p["id"],"version":3,"contact_version":c["version"],"touches":[body]}),
        )
        .await;
    assert_eq!(p["approval"], "invalidated");
    assert_eq!(p["touches"][0]["id"], touch["id"]);
    let seen = d.get(&p).await;
    assert_eq!(
        seen["decisions"][0]["invalidated_reason"],
        "content changed"
    );
    // Schedule and stop conditions are part of what was approved.
    for change in [
        json!({"time_zone":"Asia/Tokyo"}),
        json!({"window_start":"08:00","window_end":"09:00"}),
        json!({"stop_on":["bounce"]}),
        json!({"touches":[]}),
    ] {
        assert_eq!(d.approve(&p).await["approval"], "approved");
        let mut v = json!({"id":p["id"],"version":p["version"],"contact_version":c["version"]});
        v.as_object_mut()
            .unwrap()
            .extend(change.as_object().unwrap().clone());
        p = d.ask("plan_save", v).await;
        assert_eq!(p["approval"], "invalidated", "{change}");
    }
    assert!(
        d.refused(
            &d.owner,
            "plan_decide",
            json!({"id":p["id"],"version":p["version"],"approve":true})
        )
        .await
        .contains("Save the plan again")
    );
}

#[sqlx::test]
async fn changed_recipients_invalidate_approval(db: PgPool) {
    let d = Desk::new(&db).await;
    let (c, _, audience, p) = d.approved().await;
    let changed = "11@example.invalid";
    let now = d
        .own(
            "contact_update",
            json!({"id":c["id"],"version":c["version"],"email":changed}),
        )
        .await;
    assert_eq!(d.get(&p).await["approval"], "invalidated");
    // Restoring the old address does not restore the approval.
    let now = d
        .own(
            "contact_update",
            json!({"id":c["id"],"version":now["version"],"email":c["email"]}),
        )
        .await;
    let seen = d.get(&p).await;
    assert_eq!(
        (
            &seen["approval"],
            &seen["decisions"][0]["invalidated_reason"]
        ),
        (&json!("invalidated"), &json!("contact changed"))
    );
    let decide = json!({"id":p["id"],"version":p["version"],"approve":true});
    assert!(
        d.refused(&d.owner, "plan_decide", decide)
            .await
            .contains("Save the plan again")
    );
    let now = d
        .own(
            "contact_update",
            json!({"id":c["id"],"version":now["version"],"email":changed}),
        )
        .await;
    let p = d
        .ask(
            "plan_save",
            json!({"id":p["id"],"version":1,"contact_version":now["version"]}),
        )
        .await;
    assert_eq!(p["touches"][0]["recipient"], changed);
    d.approve(&p).await;
    // Leaving the audience voids it, and rejoining does not bring it back.
    d.ask(
        "audience_save",
        json!({"id":audience["id"],"version":1,"contact_ids":[]}),
    )
    .await;
    assert_eq!(d.get(&p).await["approval"], "invalidated");
    d.ask(
        "audience_save",
        json!({"id":audience["id"],"version":2,"contact_ids":[c["id"]]}),
    )
    .await;
    assert_eq!(d.get(&p).await["approval"], "invalidated");
    let events = d.ask("events_since", json!({"after":0,"limit":100})).await;
    let voided = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "plan.approval_invalidated")
        .count();
    assert_eq!(voided, 2);
}

#[sqlx::test]
async fn sender_authority_and_unaware_writers_invalidate_approval(db: PgPool) {
    let d = Desk::new(&db).await;
    let (c, s, _, p) = d.approved().await;
    d.own(
        "sender_save",
        json!({"id":s["id"],"version":1,"name":"New label"}),
    )
    .await;
    assert_eq!(d.get(&p).await["approval"], "approved");
    d.own(
        "sender_save",
        json!({"id":s["id"],"version":2,"address":"other@example.invalid"}),
    )
    .await;
    assert_eq!(d.get(&p).await["approval"], "invalidated");
    d.approve(&p).await;
    d.own(
        "agent_set",
        json!({"id":d.agent.id,"enabled":true,"can_write":true,"send_mode":"deny"}),
    )
    .await;
    assert_eq!(d.get(&p).await["approval"], "invalidated");
    d.own(
        "agent_set",
        json!({"id":d.agent.id,"enabled":true,"can_write":true,"send_mode":"review"}),
    )
    .await;
    d.approve(&p).await;
    // The previous app version updates contacts without touching plan tables.
    sqlx::query("UPDATE contacts SET email='22@example.invalid',version=version+1 WHERE id=$1")
        .bind(id(&c, "id").unwrap())
        .execute(&db)
        .await
        .unwrap();
    let seen = d.get(&p).await;
    assert_eq!(
        (&seen["approval"], &seen["decisions"][0]["invalidated_at"]),
        (&json!("invalidated"), &Value::Null)
    );
}

#[sqlx::test]
async fn earlier_versions_and_actors_stay_readable(db: PgPool) {
    let d = Desk::new(&db).await;
    let c = d.person("Robin").await;
    let s = d.sender("email", "desk@example.invalid").await;
    let (audience, campaign) = d.campaign(&[&c]).await;
    let p = d
        .plan(&campaign, &c, json!([mail(&s, "First words")]))
        .await;
    d.own("plan_save", json!({"id":p["id"],"version":1,"contact_version":1,"time_zone":"Asia/Tokyo","touches":[mail(&s, "Second words")]})).await;
    let h = d
        .ask("outreach_history", json!({"kind":"plan","id":p["id"]}))
        .await;
    let [new, old] = h["versions"].as_array().unwrap().as_slice() else {
        panic!("{h}")
    };
    assert_eq!(
        (&new["version"], &new["actor"]),
        (&json!(2), &json!("Owner"))
    );
    assert_eq!(
        (&old["version"], &old["actor"]),
        (&json!(1), &json!("Planner"))
    );
    assert_eq!(old["snapshot"]["touches"], p["touches"]);
    assert_eq!(old["snapshot"]["time_zone"], "UTC");
    assert_eq!(new["snapshot"]["touches"][0]["body"], "Second words");
    d.own(
        "audience_save",
        json!({"id":audience["id"],"version":1,"contact_ids":[]}),
    )
    .await;
    d.own(
        "campaign_save",
        json!({"id":campaign["id"],"version":1,"name":"Autumn"}),
    )
    .await;
    d.own(
        "sender_save",
        json!({"id":s["id"],"version":1,"address":"new@example.invalid"}),
    )
    .await;
    for (kind, target, field, was) in [
        ("audience", &audience, "contact_ids", json!([c["id"]])),
        ("campaign", &campaign, "name", json!("Spring")),
        ("sender", &s, "address", json!("desk@example.invalid")),
    ] {
        let page = d
            .ask(
                "outreach_history",
                json!({"kind":kind,"id":target["id"],"before":2}),
            )
            .await;
        assert_eq!(page["versions"][0]["snapshot"][field], was);
    }
    for sql in [
        "UPDATE plan_versions SET snapshot='{}'",
        "DELETE FROM campaign_versions",
    ] {
        let e = sqlx::query(sql).execute(&db).await.unwrap_err().to_string();
        assert!(e.contains("append-only"), "{e}");
    }
}

#[sqlx::test]
async fn workspaces_cannot_reach_each_other(db: PgPool) {
    let (d, x) = (Desk::new(&db).await, Desk::new(&db).await);
    let (c, s, audience, p) = d.approved().await;
    let campaign = json!({"id":p["campaign_id"]});
    let (xc, xs, xa, xp) = x.approved().await;
    let gone = "Record unavailable or version changed. Refresh and retry.";
    for (name, v) in [
        ("plan_get", json!({"id":p["id"]})),
        ("outreach_history", json!({"kind":"plan","id":p["id"]})),
        (
            "plan_save",
            json!({"id":p["id"],"version":1,"status":"cancelled"}),
        ),
        (
            "plan_decide",
            json!({"id":p["id"],"version":1,"approve":false}),
        ),
        (
            "campaign_save",
            json!({"id":campaign["id"],"version":1,"name":"x"}),
        ),
        (
            "campaign_save",
            json!({"name":"x","audience_id":audience["id"]}),
        ),
        (
            "audience_save",
            json!({"id":audience["id"],"version":1,"name":"x"}),
        ),
        ("sender_save", json!({"id":s["id"],"version":1,"name":"x"})),
        (
            "contact_address_set",
            json!({"contact_id":c["id"],"version":1,"channel":"sms","address":"x"}),
        ),
    ] {
        assert_eq!(x.refused(&x.owner, name, v).await, gone, "{name}");
    }
    let foreign = json!({"name":"x","contact_ids":[c["id"]]});
    assert_eq!(
        x.refused(&x.owner, "audience_save", foreign).await,
        "Missing or duplicate contact"
    );
    let foreign = json!({"id":xp["id"],"version":1,"contact_version":xc["version"],"touches":[mail(&s, "x")]});
    assert_eq!(
        x.refused(&x.owner, "plan_save", foreign).await,
        "No enabled email sender with that id"
    );
    assert_eq!(
        x.ask("delivery_history", json!({"contact_id":c["id"]}))
            .await["deliveries"],
        json!([])
    );
    // Even a direct write cannot join rows from two workspaces.
    let uuid = |v: &Value| id(v, "id").unwrap();
    for (sql, target, foreign) in [
        (
            "UPDATE campaigns SET audience_id=$2 WHERE id=$1",
            uuid(&json!({"id":xp["campaign_id"]})),
            uuid(&audience),
        ),
        (
            "UPDATE audience_members SET contact_id=$2 WHERE audience_id=$1",
            uuid(&xa),
            uuid(&c),
        ),
        (
            "UPDATE outreach_plans SET campaign_id=$2 WHERE id=$1",
            uuid(&xp),
            uuid(&campaign),
        ),
        (
            "UPDATE outreach_plans SET contact_id=$2 WHERE id=$1",
            uuid(&xp),
            uuid(&c),
        ),
        (
            "UPDATE outreach_plans SET actor_id=$2 WHERE id=$1",
            uuid(&xp),
            d.agent.id,
        ),
        (
            "UPDATE plan_touches SET sender_id=$2 WHERE plan_id=$1",
            uuid(&xp),
            uuid(&s),
        ),
        (
            "UPDATE plan_touches SET plan_id=$2 WHERE plan_id=$1",
            uuid(&xp),
            uuid(&p),
        ),
        (
            "UPDATE plan_decisions SET plan_id=$2 WHERE plan_id=$1",
            uuid(&xp),
            uuid(&p),
        ),
        (
            "UPDATE plan_decisions SET actor_id=$2 WHERE plan_id=$1",
            uuid(&xp),
            d.owner.id,
        ),
        (
            "INSERT INTO contact_addresses(workspace_id,contact_id,channel,address) SELECT workspace_id,$2,'sms','x' FROM sender_accounts WHERE id=$1",
            uuid(&xs),
            uuid(&c),
        ),
        (
            "INSERT INTO plan_versions(workspace_id,id,version,actor_id,snapshot) SELECT workspace_id,$2,9,actor_id,'{}' FROM outreach_plans WHERE id=$1",
            uuid(&xp),
            uuid(&p),
        ),
        (
            "INSERT INTO campaign_versions(workspace_id,id,version,actor_id,snapshot) SELECT workspace_id,campaign_id,9,$2,'{}' FROM outreach_plans WHERE id=$1",
            uuid(&xp),
            d.agent.id,
        ),
    ] {
        let e = sqlx::query(sql)
            .bind(target)
            .bind(foreign)
            .execute(&db)
            .await
            .expect_err(sql);
        assert!(
            e.as_database_error().unwrap().is_foreign_key_violation(),
            "{sql}: {e}"
        );
    }
    // A delivery cannot cite another workspace's plan either.
    deliver(&db, &xp, &xp["touches"][0]).await.unwrap();
    let e = sqlx::query("UPDATE actions SET plan_id=$1,touch_id=$2")
        .bind(uuid(&p))
        .bind(uuid(&p["touches"][0]))
        .execute(&db)
        .await
        .unwrap_err();
    assert!(e.as_database_error().unwrap().is_foreign_key_violation());
}

#[sqlx::test]
async fn one_delivery_history_holds_every_kind_of_message(db: PgPool) {
    let d = Desk::new(&db).await;
    let (c, s, _, p) = d.approved().await;
    let set = json!({"id":d.agent.id,"enabled":true,"can_write":true,"send_mode":"allow","can_publish":true});
    d.own("agent_set", set).await;
    d.ask(
        "message_send",
        json!({"contact_id":c["id"],"version":c["version"],"subject":"One","body":"Off"}),
    )
    .await;
    d.own(
        "subscription_set",
        json!({"contact_id":c["id"],"topic":"news","subscribed":true,"evidence":"Test"}),
    )
    .await;
    d.ask(
        "newsletter_publish",
        json!({"topic":"news","subject":"Edition","body":"News","max_recipients":5}),
    )
    .await;
    let p = d.ask("plan_save", json!({"id":p["id"],"version":1,"contact_version":c["version"],"touches":[mail(&s, "Sent"), mail(&s, "Later")]})).await;
    let sent = p["touches"][0].clone();
    deliver(&db, &p, &sent).await.unwrap();
    let rows = d
        .ask("delivery_history", json!({"contact_id":c["id"]}))
        .await;
    let mut kinds: Vec<_> = rows["deliveries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["source"].as_str().unwrap())
        .collect();
    kinds.sort_unstable();
    assert_eq!(kinds, ["campaign", "edition", "one_off"]);
    // A touch is delivered at most once, and never waits in the per-message approval queue.
    assert_eq!(
        constraint(deliver(&db, &p, &sent).await.unwrap_err()),
        "one_action_per_touch"
    );
    let e = sqlx::query("UPDATE actions SET status='pending' WHERE touch_id IS NOT NULL")
        .execute(&db)
        .await
        .unwrap_err();
    assert_eq!(constraint(e), "campaign_delivery");
    // Later edits keep the delivered touch as it was sent.
    let edit = json!({"id":p["id"],"version":2,"contact_version":c["version"],"touches":[sent]});
    assert!(
        d.refused(&d.agent, "plan_save", edit)
            .await
            .contains("already delivered")
    );
    let p = d
        .ask(
            "plan_save",
            json!({"id":p["id"],"version":2,"contact_version":c["version"],"touches":[]}),
        )
        .await;
    assert_eq!(p["touches"].as_array().unwrap().len(), 1);
    assert_eq!(p["touches"][0]["id"], sent["id"]);
}

#[sqlx::test]
async fn agents_cannot_grant_authority_and_secrets_are_refused(db: PgPool) {
    let d = Desk::new(&db).await;
    let (c, s, _, p) = d.approved().await;
    for (name, v) in [
        (
            "plan_decide",
            json!({"id":p["id"],"version":1,"approve":true}),
        ),
        (
            "sender_save",
            json!({"name":"x","channel":"email","address":"x@example.invalid"}),
        ),
        (
            "contact_address_set",
            json!({"contact_id":c["id"],"version":1,"channel":"sms","address":"x"}),
        ),
    ] {
        assert_eq!(
            d.refused(&d.agent, name, v).await,
            "Human authority required"
        );
    }
    let base =
        json!({"name":"Live","channel":"linkedin","address":"fictional","provider":"unipile"});
    let with = |k: &str, x: Value| {
        let mut v = base.clone();
        v[k] = x;
        v
    };
    assert!(
        d.refused(
            &d.owner,
            "sender_save",
            with("credential_ref", json!("sk_live_fictional"))
        )
        .await
        .contains("Never supply the secret")
    );
    assert!(
        d.refused(&d.owner, "sender_save", with("enabled", json!(true)))
            .await
            .starts_with("Live providers are disabled")
    );
    let live = d
        .own(
            "sender_save",
            with("credential_ref", json!("env:SENDER_KEY")),
        )
        .await;
    assert_eq!(live["enabled"], false);
    let e = sqlx::query("UPDATE sender_accounts SET enabled=true")
        .execute(&db)
        .await
        .unwrap_err();
    assert_eq!(constraint(e), "live_providers_disabled");
    let e = sqlx::query("UPDATE sender_accounts SET credential_ref='sk_live_fictional'")
        .execute(&db)
        .await
        .unwrap_err();
    assert_eq!(constraint(e), "sender_accounts_credential_ref_check");
    assert!(
        d.refused(
            &d.owner,
            "sender_save",
            json!({"id":s["id"],"version":1,"provider":"unipile"})
        )
        .await
        .starts_with("Live providers are disabled")
    );
    let short = json!({"id":p["id"],"version":1,"contact_version":1,"window_start":"09:00"});
    assert!(
        d.refused(&d.agent, "plan_save", short)
            .await
            .starts_with("Set both")
    );
    // An exact retry returns the first result and saves nothing twice.
    let retry = json!({"request_id":"same","name":"Retry","contact_ids":[c["id"]]});
    let first = run(&db, &d.agent, "audience_save", retry.clone(), None)
        .await
        .unwrap();
    assert_eq!(
        run(&db, &d.agent, "audience_save", retry, None)
            .await
            .unwrap(),
        first
    );
}

/// Every table main had before campaigns, with the columns it had then.
async fn before_campaigns(
    db: &PgPool,
    columns: &[(String, String)],
) -> Vec<(String, String, Value)> {
    let mut out = vec![];
    for (table, columns) in columns {
        let rows = sqlx::query_scalar(AssertSqlSafe(format!("SELECT coalesce(jsonb_agg(to_jsonb(x) ORDER BY to_jsonb(x)::text),'[]') FROM (SELECT {columns} FROM {table}) x")))
            .fetch_one(db).await.unwrap();
        out.push((table.clone(), columns.clone(), rows));
    }
    out
}

#[sqlx::test(migrations = false)]
async fn existing_data_survives_migration(db: PgPool) {
    let all = sqlx::migrate!();
    all.run_to(3, &db).await.unwrap();
    sqlx::raw_sql(include_str!("../tests/before_campaigns.sql"))
        .execute(&db)
        .await
        .unwrap();
    let columns: Vec<(String, String)> = sqlx::query_as("SELECT c.table_name::text,string_agg(quote_ident(c.column_name),',' ORDER BY c.ordinal_position) FROM information_schema.columns c WHERE table_schema='public' AND table_name<>'_sqlx_migrations' GROUP BY 1 ORDER BY 1")
        .fetch_all(&db).await.unwrap();
    let before = before_campaigns(&db, &columns).await;
    for (table, _, rows) in &before {
        assert!(
            !rows.as_array().unwrap().is_empty(),
            "No fixture rows in {table}"
        );
    }
    let shape = "SELECT jsonb_agg(jsonb_build_array(table_name,column_name,data_type,is_nullable,column_default) ORDER BY table_name,ordinal_position) FROM information_schema.columns WHERE table_schema='public' AND table_name=ANY($1) AND NOT (table_name='actions' AND column_name IN ('channel','sender_id','plan_id','plan_version','touch_id')) AND NOT (table_name='actors' AND column_name='autonomy_mode') AND NOT (table_name='workspaces' AND column_name IN ('brand','organization_id','created_at'))";
    let tables: Vec<_> = columns.iter().map(|x| x.0.clone()).collect();
    let old_shape: Value = sqlx::query_scalar(shape)
        .bind(&tables)
        .fetch_one(&db)
        .await
        .unwrap();

    all.run(&db).await.unwrap();

    assert_eq!(before_campaigns(&db, &columns).await, before);
    let new_shape: Value = sqlx::query_scalar(shape)
        .bind(&tables)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(new_shape, old_shape);
    // Legacy allow backfills to campaign (never autonomous); review and deny backfill to review.
    let migrated_modes: Vec<(String, String, String)> =
        sqlx::query_as("SELECT name, send_mode, autonomy_mode FROM actors ORDER BY id")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(
        migrated_modes,
        vec![
            ("Old owner".into(), "deny".into(), "review".into()),
            ("Old agent".into(), "review".into(), "review".into()),
            ("Other agent".into(), "allow".into(), "campaign".into()),
        ]
    );
    // Each earlier send appears exactly once in the shared history, with its own status.
    let compare: (i64, i64, i64) = sqlx::query_as("SELECT (SELECT count(*) FROM actions),(SELECT count(*) FROM delivery_history),(SELECT count(*) FROM actions m JOIN delivery_history h ON h.id=m.id AND h.workspace_id=m.workspace_id AND h.status=m.status AND h.recipient=m.recipient AND h.edition_id IS NOT DISTINCT FROM m.edition_id AND h.channel='email' AND h.source=CASE WHEN m.edition_id IS NULL THEN 'one_off' ELSE 'edition' END)")
        .fetch_one(&db).await.unwrap();
    assert_eq!(compare, (6, 6, 6));

    // The migrated workspace keeps working from where it stopped.
    let find = |name: &'static str| {
        sqlx::query_as::<_, Actor>("SELECT * FROM actors WHERE name=$1")
            .bind(name)
            .fetch_one(&db)
    };
    let d = Desk {
        db: db.clone(),
        owner: find("Old owner").await.unwrap(),
        agent: find("Old agent").await.unwrap(),
    };
    let cursor = 2;
    let page = d.ask("events_since", json!({"after":cursor})).await;
    let ids: Vec<_> = page["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_i64().unwrap())
        .collect();
    assert_eq!((ids, &page["cursor"]), (vec![3, 5], &json!(5)));
    let pending = "a0000000-0000-0000-0000-000000000001";
    let done = d
        .own("approval_decide", json!({"id":pending,"approve":true}))
        .await;
    assert_eq!(done["status"], "simulated");
    let next = d.ask("events_since", json!({"after":5})).await;
    assert!(next["cursor"].as_i64().unwrap() > 5);
    let edition = d
        .ask(
            "newsletter_status",
            json!({"id":"e0000000-0000-0000-0000-000000000001"}),
        )
        .await;
    assert_eq!(
        (
            &edition["recipients"],
            &edition["simulated"],
            &edition["cancelled"]
        ),
        (&json!(2), &json!(1), &json!(1))
    );
}

#[sqlx::test]
async fn a_rejected_plan_needs_new_content(db: PgPool) {
    let d = Desk::new(&db).await;
    let (c, _, _, p) = d.approved().await;
    let v = json!({"id":p["id"],"version":1,"approve":false});
    assert_eq!(d.own("plan_decide", v).await["approval"], "rejected");
    // Pausing moves the version but gives the owner nothing new to consider.
    let p = d
        .ask(
            "plan_save",
            json!({"id":p["id"],"version":1,"status":"paused"}),
        )
        .await;
    let v = json!({"id":p["id"],"version":2,"approve":true});
    assert_eq!(
        d.refused(&d.owner, "plan_decide", v).await,
        "This plan version is already rejected"
    );
    let p = d.ask("plan_save", json!({"id":p["id"],"version":2,"contact_version":c["version"],"time_zone":"Asia/Tokyo"})).await;
    assert_eq!(p["approval"], "pending");
    assert_eq!(d.approve(&p).await["approval"], "approved");
}

#[sqlx::test]
async fn permission_saves_compare_authority_without_voiding_or_reinstating(db: PgPool) {
    let d = Desk::new(&db).await;
    let invalidations = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM events WHERE kind='plan.approval_invalidated'",
        )
        .fetch_one(&db)
        .await
        .unwrap()
    };
    let set = |enabled: bool, can_write: bool, can_publish: bool, mode: &str| json!({"id":d.agent.id,"enabled":enabled,"can_write":can_write,"can_publish":can_publish,"send_mode":mode});

    // Start in allow mode and approve a plan.
    d.own("agent_set", set(true, true, false, "allow")).await;
    let (c, _, _, p) = d.approved().await;

    // No-op and non-revoking edits in allow mode must keep valid approvals intact.
    for v in [
        set(true, true, false, "allow"),
        set(true, true, true, "allow"),
        set(true, true, false, "allow"),
        set(true, false, false, "allow"),
        set(true, true, false, "allow"),
        set(true, true, false, "review"),
    ] {
        d.own("agent_set", v).await;
        assert_eq!(d.get(&p).await["approval"], "approved");
        assert_eq!(invalidations().await, 0);
    }

    // Switching review -> allow cancels pending one-off messages but keeps approved plans.
    let pending = d
        .ask(
            "message_send",
            json!({"contact_id":c["id"],"version":c["version"],"subject":"One","body":"Off"}),
        )
        .await;
    assert_eq!(pending["status"], "pending");
    d.own("agent_set", set(true, true, false, "allow")).await;
    assert_eq!(
        d.ask("message_status", json!({"id":pending["id"]})).await["status"],
        "cancelled"
    );
    assert_eq!(d.get(&p).await["approval"], "approved");
    assert_eq!(invalidations().await, 0);

    // Revoking messaging voids the approval; no-op and restoring authority never reinstate it.
    d.own("agent_set", set(true, true, false, "deny")).await;
    assert_eq!(d.get(&p).await["approval"], "invalidated");
    assert_eq!(invalidations().await, 1);
    d.own("agent_set", set(true, true, false, "deny")).await;
    d.own("agent_set", set(true, true, false, "allow")).await;
    assert_eq!(d.get(&p).await["approval"], "invalidated");
    assert_eq!(invalidations().await, 1);

    // Disabling voids the approval; re-enabling does not reinstate it.
    assert_eq!(d.approve(&p).await["approval"], "approved");
    d.own("agent_set", set(false, true, false, "allow")).await;
    assert_eq!(
        d.own("plan_get", json!({"id":p["id"]})).await["approval"],
        "invalidated"
    );
    assert_eq!(invalidations().await, 2);
    d.own("agent_set", set(true, true, false, "allow")).await;
    assert_eq!(d.get(&p).await["approval"], "invalidated");
    assert_eq!(invalidations().await, 2);

    // Unaware writers revoking authority leave invalidated_at NULL; restoring via agent_set
    // must permanently void instead of reinstating.
    for sql in [
        "UPDATE actors SET send_mode='deny' WHERE id=$1",
        "UPDATE actors SET enabled=false WHERE id=$1",
    ] {
        assert_eq!(d.approve(&p).await["approval"], "approved");
        sqlx::query(sql)
            .bind(d.agent.id)
            .execute(&db)
            .await
            .unwrap();
        let before = d.own("plan_get", json!({"id":p["id"]})).await;
        assert_eq!(
            (
                &before["approval"],
                &before["decisions"][0]["invalidated_at"]
            ),
            (&json!("invalidated"), &Value::Null),
            "{sql}"
        );
        d.own("agent_set", set(true, true, false, "allow")).await;
        let after = d.get(&p).await;
        assert_eq!(after["approval"], "invalidated", "{sql}");
        assert!(!after["decisions"][0]["invalidated_at"].is_null(), "{sql}");
    }

    // A plan invalidated for another reason stays invalidated across no-op allow saves.
    assert_eq!(d.approve(&p).await["approval"], "approved");
    d.own(
        "contact_update",
        json!({"id":c["id"],"version":c["version"],"notes":"Changed"}),
    )
    .await;
    assert_eq!(d.get(&p).await["approval"], "invalidated");
    d.own("agent_set", set(true, true, false, "allow")).await;
    assert_eq!(d.get(&p).await["approval"], "invalidated");
}

#[sqlx::test]
async fn touch_validation_rejects_unknown_fields_bad_channel_and_non_objects(db: PgPool) {
    let d = Desk::new(&db).await;
    let c = d.person("Robin").await;
    let s = d.sender("email", "desk@example.invalid").await;
    let (_, campaign) = d.campaign(&[&c]).await;
    let make = |touches: Value| json!({"campaign_id":campaign["id"],"contact_id":c["id"],"contact_version":c["version"],"touches":touches});

    let mut spoofed = mail(&s, "Hello");
    spoofed["recipient"] = json!("other@example.invalid");
    for name in ["plan_preview", "plan_save"] {
        assert_eq!(
            d.refused(&d.agent, name, make(json!([spoofed]))).await,
            "Unknown argument"
        );
        assert_eq!(
            d.refused(&d.agent, name, make(json!(["not an object"])))
                .await,
            "Each touch must be an object"
        );
        let mut bad_channel = mail(&s, "Hello");
        bad_channel["channel"] = json!("fax");
        assert_eq!(
            d.refused(&d.agent, name, make(json!([bad_channel]))).await,
            "Unknown channel"
        );
    }
}

#[sqlx::test]
async fn agent_set_autonomy_modes_validate_preserve_legacy_and_surface_across_apis(db: PgPool) {
    let d = Desk::new(&db).await;

    let check_surfaces = |expected_send: &str, expected_autonomy: &str| {
        let d_ref = &d;
        let db_ref = &db;
        let exp_s = expected_send.to_owned();
        let exp_a = expected_autonomy.to_owned();
        async move {
            let ident = d_ref.ask("identity", json!({})).await;
            assert_eq!(ident["send_mode"], exp_s);
            assert_eq!(ident["autonomy_mode"], exp_a);

            let status = d_ref.ask("outreach_status", json!({})).await;
            assert_eq!(status["send_mode"], exp_s);
            assert_eq!(status["autonomy_mode"], exp_a);

            let listed = d_ref.ask("agent_list", json!({})).await;
            let row = listed["agents"]
                .as_array()
                .unwrap()
                .iter()
                .find(|a| a["id"] == json!(d_ref.agent.id))
                .unwrap();
            assert_eq!(row["send_mode"], exp_s);
            assert_eq!(row["autonomy_mode"], exp_a);

            let ov = overview(db_ref, &d_ref.owner).await.unwrap();
            let ov_row = ov["agents"]
                .as_array()
                .unwrap()
                .iter()
                .find(|a| a["id"] == json!(d_ref.agent.id))
                .unwrap();
            assert_eq!(ov_row["send_mode"], exp_s);
            assert_eq!(ov_row["autonomy_mode"], exp_a);
        }
    };

    // Default newly created agent is review / review.
    check_surfaces("review", "review").await;

    // agent_set remains human-only, including when specifying autonomy_mode.
    assert_eq!(
        d.refused(
            &d.agent,
            "agent_set",
            json!({
                "id": d.agent.id,
                "enabled": true,
                "can_write": true,
                "send_mode": "allow",
                "autonomy_mode": "autonomous"
            })
        )
        .await,
        "Human authority required"
    );

    // Legacy send_mode=allow without autonomy_mode preserves Campaign and never auto-upgrades.
    let saved = d
        .own(
            "agent_set",
            json!({"id": d.agent.id, "enabled": true, "can_write": true, "send_mode": "allow"}),
        )
        .await;
    assert_eq!(
        (&saved["send_mode"], &saved["autonomy_mode"]),
        (&json!("allow"), &json!("campaign"))
    );
    check_surfaces("allow", "campaign").await;

    // Explicit autonomous mode maps to send_mode=allow, autonomy_mode=autonomous.
    let saved = d
        .own(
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
    assert_eq!(
        (&saved["send_mode"], &saved["autonomy_mode"]),
        (&json!("allow"), &json!("autonomous"))
    );
    check_surfaces("allow", "autonomous").await;

    // Legacy send_mode=allow without autonomy_mode downgrades autonomous -> campaign (never retains autonomous).
    let saved = d
        .own(
            "agent_set",
            json!({"id": d.agent.id, "enabled": true, "can_write": true, "send_mode": "allow"}),
        )
        .await;
    assert_eq!(
        (&saved["send_mode"], &saved["autonomy_mode"]),
        (&json!("allow"), &json!("campaign"))
    );
    check_surfaces("allow", "campaign").await;

    // Autonomy-mode-only payloads derive send_mode canonically: review=>review, campaign/autonomous=>allow.
    for (autonomy, expected_send) in [
        ("autonomous", "allow"),
        ("review", "review"),
        ("campaign", "allow"),
    ] {
        let saved = d
            .own(
                "agent_set",
                json!({
                    "id": d.agent.id,
                    "enabled": true,
                    "can_write": true,
                    "autonomy_mode": autonomy
                }),
            )
            .await;
        assert_eq!(
            (&saved["send_mode"], &saved["autonomy_mode"]),
            (&json!(expected_send), &json!(autonomy))
        );
        check_surfaces(expected_send, autonomy).await;
    }

    // send_mode=deny pauses messaging and retains the prior choice.
    let denied = d
        .own(
            "agent_set",
            json!({"id": d.agent.id, "enabled": true, "can_write": true, "send_mode": "deny"}),
        )
        .await;
    assert_eq!(
        (&denied["send_mode"], &denied["autonomy_mode"]),
        (&json!("deny"), &json!("campaign"))
    );
    check_surfaces("deny", "campaign").await;

    let denied_explicit = d
        .own(
            "agent_set",
            json!({
                "id": d.agent.id,
                "enabled": true,
                "can_write": true,
                "send_mode": "deny",
                "autonomy_mode": "review"
            }),
        )
        .await;
    assert_eq!(
        (
            &denied_explicit["send_mode"],
            &denied_explicit["autonomy_mode"]
        ),
        (&json!("deny"), &json!("campaign"))
    );

    // Every inconsistent, unknown, or malformed payload fails closed without mutating the actor.
    for (payload, expected_err) in [
        (
            json!({"id": d.agent.id, "enabled": true, "can_write": true, "send_mode": "review", "autonomy_mode": "campaign"}),
            "Inconsistent send_mode and autonomy_mode",
        ),
        (
            json!({"id": d.agent.id, "enabled": true, "can_write": true, "send_mode": "review", "autonomy_mode": "autonomous"}),
            "Inconsistent send_mode and autonomy_mode",
        ),
        (
            json!({"id": d.agent.id, "enabled": true, "can_write": true, "send_mode": "allow", "autonomy_mode": "review"}),
            "Inconsistent send_mode and autonomy_mode",
        ),
        (
            json!({"id": d.agent.id, "enabled": true, "can_write": true, "send_mode": "deny", "autonomy_mode": "campaign"}),
            "Inconsistent send_mode and autonomy_mode",
        ),
        (
            json!({"id": d.agent.id, "enabled": true, "can_write": true, "send_mode": "deny", "autonomy_mode": "autonomous"}),
            "Inconsistent send_mode and autonomy_mode",
        ),
        (
            json!({"id": d.agent.id, "enabled": true, "can_write": true, "send_mode": "allow", "autonomy_mode": "deny"}),
            "Unknown autonomy_mode",
        ),
        (
            json!({"id": d.agent.id, "enabled": true, "can_write": true, "send_mode": "allow", "autonomy_mode": "Campaign"}),
            "Unknown autonomy_mode",
        ),
        (
            json!({"id": d.agent.id, "enabled": true, "can_write": true, "send_mode": "allow", "autonomy_mode": "standing"}),
            "Unknown autonomy_mode",
        ),
        (
            json!({"id": d.agent.id, "enabled": true, "can_write": true, "send_mode": "allow", "autonomy_mode": Value::Null}),
            "Missing string: autonomy_mode",
        ),
        (
            json!({"id": d.agent.id, "enabled": true, "can_write": true, "send_mode": "allow", "autonomy_mode": 42}),
            "Missing string: autonomy_mode",
        ),
        (
            json!({"id": d.agent.id, "enabled": true, "can_write": true}),
            "Missing string: send_mode",
        ),
        (
            json!({"id": d.agent.id, "enabled": true, "can_write": true, "send_mode": "allow", "autonomyMode": "autonomous"}),
            "Unknown argument",
        ),
    ] {
        assert_eq!(
            d.refused(&d.owner, "agent_set", payload.clone()).await,
            expected_err,
            "{payload}"
        );
    }
    // State stayed unchanged after all rejected attempts.
    check_surfaces("deny", "campaign").await;

    // DB constraints fail closed on direct inconsistent writes, while legacy allow INSERT defaults to campaign.
    let legacy_allow: Actor = sqlx::query_as(
        "INSERT INTO actors(workspace_id,name,key_hash,human,can_write,send_mode) VALUES($1,'LegacyAllow',$2,false,true,'allow') RETURNING *",
    )
    .bind(d.owner.workspace_id)
    .bind(Uuid::new_v4().as_bytes().to_vec())
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(legacy_allow.send_mode, "allow");
    assert_eq!(legacy_allow.autonomy_mode, "campaign");

    for (send_m, auto_m) in [
        ("review", "campaign"),
        ("review", "autonomous"),
        ("allow", "review"),
    ] {
        let err = sqlx::query(
            "INSERT INTO actors(workspace_id,name,key_hash,human,can_write,send_mode,autonomy_mode) VALUES($1,$2,$3,false,true,$4,$5)",
        )
        .bind(d.owner.workspace_id)
        .bind(format!("Bad-{send_m}-{auto_m}"))
        .bind(Uuid::new_v4().as_bytes().to_vec())
        .bind(send_m)
        .bind(auto_m)
        .execute(&db)
        .await
        .unwrap_err();
        assert_eq!(
            constraint(err),
            "actors_send_autonomy_mode_check",
            "{send_m}/{auto_m}"
        );
    }
    let bad_update = sqlx::query("UPDATE actors SET autonomy_mode='review' WHERE id=$1")
        .bind(legacy_allow.id)
        .execute(&db)
        .await
        .unwrap_err();
    assert_eq!(constraint(bad_update), "actors_send_autonomy_mode_check");

    // Audit trail records autonomy_mode on every agent.permissions event.
    let latest_event: Value = sqlx::query_scalar(
        "SELECT detail FROM events WHERE workspace_id=$1 AND kind='agent.permissions' ORDER BY id DESC LIMIT 1",
    )
    .bind(d.owner.workspace_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(latest_event["send_mode"], "deny");
    assert_eq!(latest_event["autonomy_mode"], "campaign");
}

#[sqlx::test]
async fn agent_mode_downgrades_and_permission_changes_invalidate_delegated_work_without_revival(
    db: PgPool,
) {
    fn mail_at(sender: &Value, body: &str, due_at: &str) -> Value {
        json!({
            "channel": "email",
            "sender_id": sender["id"],
            "subject": "Hello",
            "body": body,
            "due_at": due_at
        })
    }

    let d = Desk::new(&db).await;
    let ada = d.person("Ada").await;
    let ben = d.person("Ben").await;
    let s = d.sender("email", "desk@example.invalid").await;
    let (audience, campaign) = d.campaign(&[&ada, &ben]).await;
    let expires = (Utc::now() + chrono::Duration::hours(48)).to_rfc3339();
    let due = (Utc::now() + chrono::Duration::hours(2)).to_rfc3339();

    // Ordinary owner-approved plan for Ben (grant_id IS NULL).
    let ben_plan = d
        .plan(
            &campaign,
            &ben,
            json!([mail_at(&s, "Owner approved", &due)]),
        )
        .await;
    let ben_plan = d.approve(&ben_plan).await;
    assert_eq!(ben_plan["approval"], "approved");

    // Put agent into autonomous mode.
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

    grants::with_autonomous_outreach(true, async {
        let grant = d
            .own(
                "grant_save",
                json!({
                    "agent_id": d.agent.id,
                    "campaign_id": campaign["id"],
                    "audience_version": audience["version"],
                    "sender_id": s["id"],
                    "channel": "email",
                    "expires_at": expires,
                    "max_touches": 2,
                    "total_budget": 20
                }),
            )
            .await;

        let mut ada_plan = d
            .ask(
                "plan_save",
                json!({
                    "campaign_id": campaign["id"],
                    "contact_id": ada["id"],
                    "contact_version": ada["version"],
                    "grant_id": grant["id"],
                    "touches": [mail_at(&s, "Delegated 1", &due)]
                }),
            )
            .await;
        assert_eq!(ada_plan["approval"], "approved");

        // A campaign grant remains valid when only standing authority is removed.
        d.own("agent_set", json!({"id": d.agent.id, "enabled": true, "can_write": true, "autonomy_mode":"campaign"})).await;
        assert_eq!(d.get(&ada_plan).await["approval"], "approved");
        assert_eq!(d.get(&ben_plan).await["approval"], "approved");

        // 3. Valid campaign grant approval stays intact on no-op and on upgrade campaign -> autonomous,
        //    then downgrading to review permanently invalidates it while keeping owner approval.
        d.own(
            "agent_set",
            json!({"id": d.agent.id, "enabled": true, "can_write": true, "autonomy_mode": "campaign"}),
        )
        .await;
        ada_plan = d
            .ask(
                "plan_save",
                json!({
                    "id": ada_plan["id"],
                    "version": ada_plan["version"],
                    "contact_version": ada["version"],
                    "grant_id": grant["id"],
                    "touches": [mail_at(&s, "Delegated 3", &due)]
                }),
            )
            .await;
        assert_eq!(ada_plan["approval"], "approved");
        d.own(
            "agent_set",
            json!({
                "id": d.agent.id,
                "enabled": true,
                "can_write": true,
                "can_publish": true,
                "autonomy_mode": "campaign"
            }),
        )
        .await;
        assert_eq!(d.get(&ada_plan).await["approval"], "approved");
        d.own(
            "agent_set",
            json!({"id": d.agent.id, "enabled": true, "can_write": true, "autonomy_mode": "autonomous"}),
        )
        .await;
        assert_eq!(d.get(&ada_plan).await["approval"], "approved");
        d.own(
            "agent_set",
            json!({"id": d.agent.id, "enabled": true, "can_write": true, "autonomy_mode": "review"}),
        )
        .await;
        assert_eq!(d.get(&ada_plan).await["approval"], "invalidated");
        assert_eq!(d.get(&ben_plan).await["approval"], "approved");
        d.own(
            "agent_set",
            json!({"id": d.agent.id, "enabled": true, "can_write": true, "autonomy_mode": "autonomous"}),
        )
        .await;
        assert_eq!(d.get(&ada_plan).await["approval"], "invalidated");

        // 4. Removing can_write invalidates delegated work; restoring can_write does not revive it.
        ada_plan = d
            .ask(
                "plan_save",
                json!({
                    "id": ada_plan["id"],
                    "version": ada_plan["version"],
                    "contact_version": ada["version"],
                    "grant_id": grant["id"],
                    "touches": [mail_at(&s, "Delegated 4", &due)]
                }),
            )
            .await;
        assert_eq!(ada_plan["approval"], "approved");
        d.own(
            "agent_set",
            json!({"id": d.agent.id, "enabled": true, "can_write": false, "autonomy_mode": "autonomous"}),
        )
        .await;
        assert_eq!(d.get(&ada_plan).await["approval"], "invalidated");
        assert_eq!(d.get(&ben_plan).await["approval"], "approved");
        d.own(
            "agent_set",
            json!({"id": d.agent.id, "enabled": true, "can_write": true, "autonomy_mode": "autonomous"}),
        )
        .await;
        assert_eq!(d.get(&ada_plan).await["approval"], "invalidated");

        // 5. Direct SQL downgrade autonomy_mode='review',send_mode='review' triggers permanent invalidation too.
        ada_plan = d
            .ask(
                "plan_save",
                json!({
                    "id": ada_plan["id"],
                    "version": ada_plan["version"],
                    "contact_version": ada["version"],
                    "grant_id": grant["id"],
                    "touches": [mail_at(&s, "Delegated 5", &due)]
                }),
            )
            .await;
        assert_eq!(ada_plan["approval"], "approved");
        sqlx::query("UPDATE actors SET autonomy_mode='review',send_mode='review' WHERE id=$1")
            .bind(d.agent.id)
            .execute(&db)
            .await
            .unwrap();
        let after_sql = d.get(&ada_plan).await;
        assert_eq!(after_sql["approval"], "invalidated");
        assert!(!after_sql["decisions"][0]["invalidated_at"].is_null());
        d.own(
            "agent_set",
            json!({"id": d.agent.id, "enabled": true, "can_write": true, "autonomy_mode": "autonomous"}),
        )
        .await;
        assert_eq!(d.get(&ada_plan).await["approval"], "invalidated");

        // 6. Blocking with send_mode=deny invalidates both delegated and ordinary owner approvals without revival.
        ada_plan = d
            .ask(
                "plan_save",
                json!({
                    "id": ada_plan["id"],
                    "version": ada_plan["version"],
                    "contact_version": ada["version"],
                    "grant_id": grant["id"],
                    "touches": [mail_at(&s, "Delegated 6", &due)]
                }),
            )
            .await;
        assert_eq!(ada_plan["approval"], "approved");
        d.own(
            "agent_set",
            json!({"id": d.agent.id, "enabled": true, "can_write": true, "send_mode": "deny"}),
        )
        .await;
        assert_eq!(d.get(&ada_plan).await["approval"], "invalidated");
        assert_eq!(d.get(&ben_plan).await["approval"], "invalidated");
        d.own(
            "agent_set",
            json!({"id": d.agent.id, "enabled": true, "can_write": true, "autonomy_mode": "autonomous"}),
        )
        .await;
        assert_eq!(d.get(&ada_plan).await["approval"], "invalidated");
        assert_eq!(d.get(&ben_plan).await["approval"], "invalidated");

        // 7. An already-stale grant approval (e.g., expired grant with invalidated_at NULL) is
        //    materialized by agent_set so extending grant expiry later cannot revive it.
        d.own(
            "agent_set",
            json!({"id": d.agent.id, "enabled": true, "can_write": true, "autonomy_mode": "campaign"}),
        )
        .await;
        ada_plan = d
            .ask(
                "plan_save",
                json!({
                    "id": ada_plan["id"],
                    "version": ada_plan["version"],
                    "contact_version": ada["version"],
                    "grant_id": grant["id"],
                    "touches": [mail_at(&s, "Delegated 7", &due)]
                }),
            )
            .await;
        assert_eq!(ada_plan["approval"], "approved");
        sqlx::query(
            "UPDATE campaign_grants SET expires_at = now() - interval '5 minutes' WHERE id=$1",
        )
        .bind(id(&grant, "id").unwrap())
        .execute(&db)
        .await
        .unwrap();
        let stale_before = d.get(&ada_plan).await;
        assert_eq!(stale_before["approval"], "invalidated");
        assert!(stale_before["decisions"][0]["invalidated_at"].is_null());

        d.own(
            "agent_set",
            json!({"id": d.agent.id, "enabled": true, "can_write": true, "autonomy_mode": "autonomous"}),
        )
        .await;
        let stale_after = d.get(&ada_plan).await;
        assert_eq!(stale_after["approval"], "invalidated");
        assert!(!stale_after["decisions"][0]["invalidated_at"].is_null());
        assert_eq!(stale_after["decisions"][0]["invalidated_reason"], "grant expired");
    })
    .await;
}
