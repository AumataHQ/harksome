//! Focused sqlx tests for bounded autonomous campaign grants.
//! All people, addresses and identifiers are fictional. No external calls or credentials.

use super::super::tests::Desk;
use super::*;
use crate::crm::fence;
use crate::live::{LivePolicy, with_test_policy};
use crate::public_error;
use crate::unipile::{
    WorkspaceCredentialAllowlist, with_test_allowlist, with_test_linkedin_authorized,
};
use chrono::Duration;
use sqlx::PgPool;

async fn run_grant(db: &PgPool, a: &Actor, name: &str, v: Value) -> Result<Value> {
    let mut tx = db.begin().await?;
    if name != "grant_list" {
        fence(&mut tx, a.workspace_id).await?;
    }
    let fresh: Actor = sqlx::query_as(
        "SELECT id, workspace_id, name, human, can_write, can_publish, send_mode
         FROM actors WHERE id=$1 AND workspace_id=$2 AND enabled",
    )
    .bind(a.id)
    .bind(a.workspace_id)
    .fetch_one(&mut *tx)
    .await?;
    let out = run(&mut tx, &fresh, name, &v).await?;
    if name != "grant_list" {
        tx.commit().await?;
    }
    Ok(out)
}

async fn grant_ok(db: &PgPool, a: &Actor, name: &str, v: Value) -> Value {
    run_grant(db, a, name, v).await.unwrap()
}

async fn grant_refused(db: &PgPool, a: &Actor, name: &str, v: Value) -> String {
    public_error(&run_grant(db, a, name, v).await.expect_err(name))
}

async fn extra_agent_with_mode(
    db: &PgPool,
    w: Uuid,
    name: &str,
    send_mode: &str,
    autonomy_mode: &str,
) -> Actor {
    sqlx::query_as(
        "INSERT INTO actors(workspace_id, name, key_hash, human, can_write, send_mode, autonomy_mode)
         VALUES($1, $2, $3, false, true, $4, $5) RETURNING *",
    )
    .bind(w)
    .bind(name)
    .bind(Uuid::new_v4().as_bytes().to_vec())
    .bind(send_mode)
    .bind(autonomy_mode)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn extra_agent(db: &PgPool, w: Uuid, name: &str, send_mode: &str) -> Actor {
    let autonomy_mode = if send_mode == "allow" {
        "campaign"
    } else {
        "review"
    };
    extra_agent_with_mode(db, w, name, send_mode, autonomy_mode).await
}

async fn set_agent_mode(
    d: &Desk,
    agent: &Actor,
    enabled: bool,
    send_mode: &str,
    autonomy_mode: Option<&str>,
) {
    let mut args = json!({
        "id": agent.id,
        "enabled": enabled,
        "can_write": true,
        "send_mode": send_mode
    });
    if let Some(am) = autonomy_mode {
        args["autonomy_mode"] = json!(am);
    }
    d.own("agent_set", args).await;
    // When running standalone before migration 0016 / crm.rs integration,
    // agent_set ignores autonomy_mode; synchronize actors.autonomy_mode if needed.
    if let Some(am) = autonomy_mode {
        let current: String =
            sqlx::query_scalar("SELECT autonomy_mode FROM actors WHERE workspace_id=$1 AND id=$2")
                .bind(agent.workspace_id)
                .bind(agent.id)
                .fetch_one(&d.db)
                .await
                .unwrap();
        if current != am {
            sqlx::query(
                "UPDATE actors SET send_mode=$3, autonomy_mode=$4 WHERE workspace_id=$1 AND id=$2",
            )
            .bind(agent.workspace_id)
            .bind(agent.id)
            .bind(send_mode)
            .bind(am)
            .execute(&d.db)
            .await
            .unwrap();
        }
    }
}

async fn set_send_mode(d: &Desk, agent: &Actor, enabled: bool, send_mode: &str) {
    let autonomy = match send_mode {
        "allow" => Some("campaign"),
        "review" => Some("review"),
        _ => None,
    };
    set_agent_mode(d, agent, enabled, send_mode, autonomy).await;
}

async fn set_autonomy_mode(d: &Desk, agent: &Actor, enabled: bool, autonomy_mode: &str) {
    let send_mode = match autonomy_mode {
        "review" => "review",
        "campaign" | "autonomous" => "allow",
        other => panic!("unexpected autonomy_mode: {other}"),
    };
    set_agent_mode(d, agent, enabled, send_mode, Some(autonomy_mode)).await;
}

fn future_rfc3339(hours: i64) -> String {
    (Utc::now() + Duration::hours(hours)).to_rfc3339()
}

fn mail_at(sender: &Value, body: &str, due_at: &str) -> Value {
    json!({
        "channel": "email",
        "sender_id": sender["id"],
        "subject": "Hello",
        "body": body,
        "due_at": due_at
    })
}

async fn count_rows(db: &PgPool, table: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
        .fetch_one(db)
        .await
        .unwrap()
}

async fn hold_committed(db: &PgPool, w: Uuid, touch: Uuid) -> Option<String> {
    let mut tx = db.begin().await.unwrap();
    let res = hold(&mut tx, w, touch).await.unwrap();
    tx.commit().await.unwrap();
    res
}

async fn hold_at_committed(
    db: &PgPool,
    now: DateTime<Utc>,
    w: Uuid,
    touch: Uuid,
) -> Option<String> {
    let mut tx = db.begin().await.unwrap();
    let res = hold_at(&mut tx, now, w, touch).await.unwrap();
    tx.commit().await.unwrap();
    res
}

#[sqlx::test]
async fn tools_surface_and_default_flag_fail_closed(db: PgPool) {
    let list = tools();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].name, "grant_list");
    assert_eq!(
        list[0].input_schema.get("additionalProperties"),
        Some(&json!(false))
    );
    let props = list[0].input_schema["properties"].as_object().unwrap();
    assert!(!props.contains_key("agent_id"));
    assert!(props.contains_key("campaign_id"));
    assert!(props.contains_key("sender_id"));
    assert!(props.contains_key("scope"));
    assert!(props.contains_key("active_only"));
    assert!(!autonomous_outreach_enabled());

    let d = Desk::new(&db).await;
    set_send_mode(&d, &d.agent, true, "allow").await;
    let c = d.person("Ada").await;
    let s = d.sender("email", "desk@example.invalid").await;
    let (audience, campaign) = d.campaign(&[&c]).await;
    let expires = future_rfc3339(24);

    // Flag OFF by default: grant_save refused, grant_list still works, ordinary owner approval works.
    let err = grant_refused(
        &db,
        &d.owner,
        "grant_save",
        json!({
            "agent_id": d.agent.id,
            "campaign_id": campaign["id"],
            "audience_version": audience["version"],
            "sender_id": s["id"],
            "channel": "email",
            "expires_at": expires,
            "max_touches": 2,
            "total_budget": 10
        }),
    )
    .await;
    assert!(err.contains("COMET_AUTONOMOUS_OUTREACH=enabled"), "{err}");

    let listed = grant_ok(&db, &d.agent, "grant_list", json!({})).await;
    assert_eq!(listed["autonomous_outreach_enabled"], false);
    assert_eq!(listed["grants"], json!([]));

    // Ordinary owner approval stays intact while autonomous outreach is OFF.
    let due = future_rfc3339(2);
    let p_ordinary = d
        .plan(&campaign, &c, json!([mail_at(&s, "Normal", &due)]))
        .await;
    assert_eq!(p_ordinary["approval"], "pending");
    let p_ordinary = d.approve(&p_ordinary).await;
    assert_eq!(p_ordinary["approval"], "approved");
    assert!(p_ordinary["grant_id"].is_null());

    // Create a grant with flag ON, then turn flag OFF: plan_save/preview refused, revoke still works.
    let grant = with_autonomous_outreach(true, async {
        grant_ok(
            &db,
            &d.owner,
            "grant_save",
            json!({
                "agent_id": d.agent.id,
                "campaign_id": campaign["id"],
                "audience_version": audience["version"],
                "sender_id": s["id"],
                "channel": "email",
                "expires_at": expires,
                "max_touches": 2,
                "total_budget": 10
            }),
        )
        .await
    })
    .await;

    let draft = json!({
        "id": p_ordinary["id"],
        "version": p_ordinary["version"],
        "contact_version": c["version"],
        "grant_id": grant["id"],
        "touches": [mail_at(&s, "Auto", &due)]
    });
    for cmd in ["plan_preview", "plan_save"] {
        assert_eq!(
            d.refused(&d.agent, cmd, draft.clone()).await,
            "Autonomous outreach is disabled"
        );
    }

    // Revoking works even while the kill switch is OFF.
    let revoked = grant_ok(
        &db,
        &d.owner,
        "grant_revoke",
        json!({"id": grant["id"], "reason": "kill switch"}),
    )
    .await;
    assert_eq!(revoked["status"], "revoked");
    assert_eq!(revoked["active"], false);
}

#[sqlx::test]
async fn human_only_mutations_actor_scoped_list_and_no_self_escalation(db: PgPool) {
    let d = Desk::new(&db).await;
    let w = d.owner.workspace_id;
    let other_agent = extra_agent(&db, w, "Scout", "allow").await;
    let other_desk = Desk::new(&db).await;

    let c = d.person("Robin").await;
    let s = d.sender("email", "desk@example.invalid").await;
    let (audience, campaign) = d.campaign(&[&c]).await;
    let expires = future_rfc3339(48);
    let due = future_rfc3339(2);

    with_autonomous_outreach(true, async {
        // Agents cannot save or revoke grants.
        let save_args = json!({
            "agent_id": d.agent.id,
            "campaign_id": campaign["id"],
            "audience_version": audience["version"],
            "sender_id": s["id"],
            "channel": "email",
            "expires_at": expires,
            "max_touches": 2,
            "total_budget": 10
        });
        assert_eq!(
            grant_refused(&db, &d.agent, "grant_save", save_args.clone()).await,
            "Human authority required"
        );
        assert_eq!(
            grant_refused(&db, &other_agent, "grant_save", save_args.clone()).await,
            "Human authority required"
        );

        // Owner creates grant; default scope is campaign and default max_new_contacts_per_day is 25.
        let grant = grant_ok(&db, &d.owner, "grant_save", save_args).await;
        assert_eq!(grant["version"], 1);
        assert_eq!(grant["scope"], "campaign");
        assert_eq!(grant["max_new_contacts_per_day"], 25);
        assert_eq!(grant["max_touches"], 2);
        assert_eq!(grant["total_budget"], 10);
        assert_eq!(grant["frozen_contacts"], 1);
        assert_eq!(grant["active"], true);

        // Agent cannot revoke.
        assert_eq!(
            grant_refused(&db, &d.agent, "grant_revoke", json!({"id": grant["id"]})).await,
            "Human authority required"
        );

        // grant_list is strictly actor-scoped for agents and workspace-wide for owner.
        let agent_list = grant_ok(&db, &d.agent, "grant_list", json!({})).await;
        assert_eq!(agent_list["autonomous_outreach_enabled"], true);
        assert_eq!(agent_list["grants"].as_array().unwrap().len(), 1);
        assert_eq!(agent_list["grants"][0]["id"], grant["id"]);

        let scout_list = grant_ok(&db, &other_agent, "grant_list", json!({})).await;
        assert_eq!(scout_list["grants"].as_array().unwrap().len(), 0);
        assert!(
            grant_refused(
                &db,
                &other_agent,
                "grant_list",
                json!({"agent_id": d.agent.id})
            )
            .await
            .contains("only list their own grants")
        );

        let owner_list = grant_ok(
            &db,
            &d.owner,
            "grant_list",
            json!({"agent_id": d.agent.id, "active_only": true}),
        )
        .await;
        assert_eq!(owner_list["grants"].as_array().unwrap().len(), 1);

        // Cross-workspace isolation.
        let other_ws_list = grant_ok(&db, &other_desk.owner, "grant_list", json!({})).await;
        assert_eq!(other_ws_list["grants"].as_array().unwrap().len(), 0);
        assert_eq!(
            grant_refused(
                &db,
                &other_desk.owner,
                "grant_revoke",
                json!({"id": grant["id"]})
            )
            .await,
            "Record unavailable or version changed. Refresh and retry."
        );

        // Self-escalation blocked: d.agent has send_mode='review', cannot auto-authorize.
        let plan_args = json!({
            "campaign_id": campaign["id"],
            "contact_id": c["id"],
            "contact_version": c["version"],
            "grant_id": grant["id"],
            "touches": [mail_at(&s, "Hello", &due)]
        });
        assert_eq!(
            d.refused(&d.agent, "plan_save", plan_args.clone()).await,
            "Autonomous grants require send_mode allow"
        );
        assert_eq!(
            d.refused(&d.agent, "plan_preview", plan_args.clone()).await,
            "Autonomous grants require send_mode allow"
        );

        // Another agent in allow mode cannot use d.agent's grant.
        assert_eq!(
            d.refused(&other_agent, "plan_save", plan_args.clone())
                .await,
            "Grant does not belong to this agent"
        );

        // Owner cannot pass grant_id on plan_save.
        assert!(
            d.refused(&d.owner, "plan_save", plan_args.clone())
                .await
                .contains("plan_decide")
        );

        // Once owner enables send_mode='allow', in-scope plan_save auto-authorizes.
        set_send_mode(&d, &d.agent, true, "allow").await;
        let saved = d.ask("plan_save", plan_args).await;
        assert_eq!(saved["approval"], "approved");
        assert_eq!(saved["grant_id"], grant["id"]);

        let got = d.get(&saved).await;
        assert_eq!(got["decisions"][0]["grant_id"], grant["id"]);
        assert_eq!(got["decisions"][0]["grant_version"], 1);
        assert_eq!(got["decisions"][0]["actor"], d.agent.name);

        // Audit events recorded.
        let events = d
            .ask("events_since", json!({"after": 0, "limit": 100}))
            .await;
        let kinds: Vec<&str> = events["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["kind"].as_str())
            .collect();
        assert!(kinds.contains(&"grant.saved"));
        assert!(kinds.contains(&"plan.auto_authorized"));
    })
    .await;
}

#[sqlx::test]
async fn frozen_audience_contact_recipient_and_scope_boundaries(db: PgPool) {
    let d = Desk::new(&db).await;
    set_send_mode(&d, &d.agent, true, "allow").await;

    let ada = d.person("Ada").await;
    let ben = d.person("Ben").await;
    let email_sender = d.sender("email", "desk@example.invalid").await;
    let other_email = d.sender("email", "other@example.invalid").await;
    let li_sender = d.sender("linkedin", "fictional-desk").await;

    let (audience, campaign) = d.campaign(&[&ada]).await;
    let (_, other_campaign) = d.campaign(&[&ada]).await;
    let expires = future_rfc3339(48);
    let cutoff = future_rfc3339(24);

    with_autonomous_outreach(true, async {
        // Stale audience_version is rejected.
        assert!(
            grant_refused(
                &db,
                &d.owner,
                "grant_save",
                json!({
                    "agent_id": d.agent.id,
                    "campaign_id": campaign["id"],
                    "audience_version": 99,
                    "sender_id": email_sender["id"],
                    "channel": "email",
                    "expires_at": expires,
                    "max_touches": 2,
                    "total_budget": 5
                })
            )
            .await
            .contains("Audience version changed")
        );

        let grant = grant_ok(
            &db,
            &d.owner,
            "grant_save",
            json!({
                "agent_id": d.agent.id,
                "campaign_id": campaign["id"],
                "audience_version": audience["version"],
                "sender_id": email_sender["id"],
                "channel": "email",
                "expires_at": expires,
                "outreach_cutoff_at": cutoff,
                "max_touches": 2,
                "total_budget": 3
            }),
        )
        .await;

        // Mutate audience to add Ben (v1 -> v2): Ben is NOT in frozen v1 snapshot.
        let aud_v2 = d
            .ask(
                "audience_save",
                json!({
                    "id": audience["id"],
                    "version": audience["version"],
                    "contact_ids": [ada["id"], ben["id"]]
                }),
            )
            .await;
        let due_ok = future_rfc3339(2);
        assert!(
            d.refused(
                &d.agent,
                "plan_save",
                json!({
                    "campaign_id": campaign["id"],
                    "contact_id": ben["id"],
                    "contact_version": ben["version"],
                    "grant_id": grant["id"],
                    "touches": [mail_at(&email_sender, "For Ben", &due_ok)]
                })
            )
            .await
            .contains("frozen audience snapshot")
        );

        // Wrong campaign, wrong sender, wrong channel, past cutoff, > max_touches all refused.
        assert!(
            d.refused(
                &d.agent,
                "plan_save",
                json!({
                    "campaign_id": other_campaign["id"],
                    "contact_id": ada["id"],
                    "contact_version": ada["version"],
                    "grant_id": grant["id"],
                    "touches": [mail_at(&email_sender, "Wrong camp", &due_ok)]
                })
            )
            .await
            .contains("outside grant scope")
        );
        assert!(
            d.refused(
                &d.agent,
                "plan_save",
                json!({
                    "campaign_id": campaign["id"],
                    "contact_id": ada["id"],
                    "contact_version": ada["version"],
                    "grant_id": grant["id"],
                    "touches": [mail_at(&other_email, "Wrong sender", &due_ok)]
                })
            )
            .await
            .contains("Touch sender is outside grant scope")
        );
        let past_cutoff = future_rfc3339(30);
        assert!(
            d.refused(
                &d.agent,
                "plan_save",
                json!({
                    "campaign_id": campaign["id"],
                    "contact_id": ada["id"],
                    "contact_version": ada["version"],
                    "grant_id": grant["id"],
                    "touches": [mail_at(&email_sender, "Past cutoff", &past_cutoff)]
                })
            )
            .await
            .contains("exceeds grant outreach cutoff")
        );
        let due_2 = future_rfc3339(4);
        let due_3 = future_rfc3339(6);
        assert!(
            d.refused(
                &d.agent,
                "plan_save",
                json!({
                    "campaign_id": campaign["id"],
                    "contact_id": ada["id"],
                    "contact_version": ada["version"],
                    "grant_id": grant["id"],
                    "touches": [
                        mail_at(&email_sender, "1", &due_ok),
                        mail_at(&email_sender, "2", &due_2),
                        mail_at(&email_sender, "3", &due_3)
                    ]
                })
            )
            .await
            .contains("exceeds grant max_touches")
        );

        // Ada is still valid in frozen v1 even though Ben was added in v2.
        let ada_plan = d
            .ask(
                "plan_save",
                json!({
                    "campaign_id": campaign["id"],
                    "contact_id": ada["id"],
                    "contact_version": ada["version"],
                    "grant_id": grant["id"],
                    "touches": [mail_at(&email_sender, "In scope", &due_ok)]
                }),
            )
            .await;
        assert_eq!(ada_plan["approval"], "approved");

        // Changing contact bumps contact_version -> invalidates plan and blocks re-authorization under v1 grant.
        let ada_v2 = d
            .own(
                "contact_update",
                json!({"id": ada["id"], "version": ada["version"], "notes": "Updated"}),
            )
            .await;
        assert_eq!(d.get(&ada_plan).await["approval"], "invalidated");
        assert!(
            d.refused(
                &d.agent,
                "plan_save",
                json!({
                    "id": ada_plan["id"],
                    "version": ada_plan["version"],
                    "contact_version": ada_v2["version"],
                    "grant_id": grant["id"],
                    "touches": [mail_at(&email_sender, "After edit", &due_ok)]
                })
            )
            .await
            .contains("Contact version changed")
        );

        // Removing Ada from audience and re-adding Ada cannot revive eligibility under the grant.
        let aud_v3 = d
            .ask(
                "audience_save",
                json!({
                    "id": audience["id"],
                    "version": aud_v2["version"],
                    "contact_ids": [ben["id"]]
                }),
            )
            .await;
        let _aud_v4 = d
            .ask(
                "audience_save",
                json!({
                    "id": audience["id"],
                    "version": aud_v3["version"],
                    "contact_ids": [ada["id"], ben["id"]]
                }),
            )
            .await;
        // Re-freeze a fresh grant on v4 with LinkedIn mismatch check first.
        assert!(
            grant_refused(
                &db,
                &d.owner,
                "grant_save",
                json!({
                    "agent_id": d.agent.id,
                    "campaign_id": campaign["id"],
                    "audience_version": 4,
                    "sender_id": li_sender["id"],
                    "channel": "email",
                    "expires_at": expires,
                    "max_touches": 1,
                    "total_budget": 1
                })
            )
            .await
            .contains("Sender channel does not match")
        );
        // Under the original grant, Ada is permanently revoked from frozen snapshot.
        assert!(
            d.refused(
                &d.agent,
                "plan_save",
                json!({
                    "id": ada_plan["id"],
                    "version": ada_plan["version"],
                    "contact_version": ada_v2["version"],
                    "grant_id": grant["id"],
                    "touches": [mail_at(&email_sender, "Re-added", &due_ok)]
                })
            )
            .await
            .contains("removed from the audience")
        );
    })
    .await;
}

#[sqlx::test]
async fn edit_revoke_permission_downgrade_never_revive_and_keep_owner_approval(db: PgPool) {
    let d = Desk::new(&db).await;
    set_send_mode(&d, &d.agent, true, "allow").await;

    let ada = d.person("Ada").await;
    let ben = d.person("Ben").await;
    let s = d.sender("email", "desk@example.invalid").await;
    let (audience, campaign) = d.campaign(&[&ada, &ben]).await;
    let expires = future_rfc3339(48);
    let due1 = future_rfc3339(2);
    let due2 = future_rfc3339(4);

    // Ordinary owner-approved plan for Ben.
    let ben_plan = d
        .plan(
            &campaign,
            &ben,
            json!([mail_at(&s, "Owner approved", &due1)]),
        )
        .await;
    let ben_plan = d.approve(&ben_plan).await;
    assert_eq!(ben_plan["approval"], "approved");

    with_autonomous_outreach(true, async {
        let mut grant = grant_ok(
            &db,
            &d.owner,
            "grant_save",
            json!({
                "agent_id": d.agent.id,
                "campaign_id": campaign["id"],
                "audience_version": audience["version"],
                "sender_id": s["id"],
                "channel": "email",
                "expires_at": expires,
                "max_touches": 2,
                "total_budget": 10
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
                    "touches": [mail_at(&s, "T1", &due1), mail_at(&s, "T2", &due2)]
                }),
            )
            .await;
        assert_eq!(ada_plan["approval"], "approved");

        // 1. Downgrade allow -> review permanently invalidates grant plan, keeps owner approval intact.
        set_send_mode(&d, &d.agent, true, "review").await;
        let ada_after_down = d.get(&ada_plan).await;
        assert_eq!(ada_after_down["approval"], "invalidated");
        assert_eq!(
            ada_after_down["decisions"][0]["invalidated_reason"],
            "agent autonomous permission revoked"
        );
        assert_eq!(d.get(&ben_plan).await["approval"], "approved");

        // Restoring allow MUST NOT revive the stale approval.
        set_send_mode(&d, &d.agent, true, "allow").await;
        assert_eq!(d.get(&ada_plan).await["approval"], "invalidated");
        // Status-only save with grant_id cannot revive it either.
        assert_eq!(
            d.refused(
                &d.agent,
                "plan_save",
                json!({
                    "id": ada_plan["id"],
                    "version": ada_plan["version"],
                    "status": "active",
                    "grant_id": grant["id"]
                })
            )
            .await,
            "grant_id requires saving plan content"
        );

        // 2. Re-save with 2 touches, tighten max_touches 2 -> 1 (invalidates), then widen 1 -> 2 (stays invalidated).
        ada_plan = d
            .ask(
                "plan_save",
                json!({
                    "id": ada_plan["id"],
                    "version": ada_plan["version"],
                    "contact_version": ada["version"],
                    "grant_id": grant["id"],
                    "touches": [mail_at(&s, "T1b", &due1), mail_at(&s, "T2b", &due2)]
                }),
            )
            .await;
        assert_eq!(ada_plan["approval"], "approved");

        grant = grant_ok(
            &db,
            &d.owner,
            "grant_save",
            json!({"id": grant["id"], "version": grant["version"], "max_touches": 1}),
        )
        .await;
        let ada_tight = d.get(&ada_plan).await;
        assert_eq!(ada_tight["approval"], "invalidated");
        assert_eq!(
            ada_tight["decisions"][0]["invalidated_reason"],
            "grant updated"
        );

        grant = grant_ok(
            &db,
            &d.owner,
            "grant_save",
            json!({"id": grant["id"], "version": grant["version"], "max_touches": 2}),
        )
        .await;
        assert_eq!(d.get(&ada_plan).await["approval"], "invalidated");

        // 3. Grant expires, then owner extends expires_at -> stale approval must NOT revive.
        ada_plan = d
            .ask(
                "plan_save",
                json!({
                    "id": ada_plan["id"],
                    "version": ada_plan["version"],
                    "contact_version": ada["version"],
                    "grant_id": grant["id"],
                    "touches": [mail_at(&s, "Before expiry", &due1)]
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
        assert_eq!(d.get(&ada_plan).await["approval"], "invalidated");

        grant = grant_ok(
            &db,
            &d.owner,
            "grant_save",
            json!({
                "id": grant["id"],
                "version": grant["version"],
                "expires_at": future_rfc3339(72)
            }),
        )
        .await;
        let ada_extended = d.get(&ada_plan).await;
        assert_eq!(ada_extended["approval"], "invalidated");
        assert_eq!(
            ada_extended["decisions"][0]["invalidated_reason"],
            "grant expired"
        );

        // 4. Re-save with grant_id, then owner revokes grant: invalidates grant plan, keeps owner plan intact.
        ada_plan = d
            .ask(
                "plan_save",
                json!({
                    "id": ada_plan["id"],
                    "version": ada_plan["version"],
                    "contact_version": ada["version"],
                    "grant_id": grant["id"],
                    "touches": [mail_at(&s, "Before revoke", &due1)]
                }),
            )
            .await;
        assert_eq!(ada_plan["approval"], "approved");

        let revoked = grant_ok(
            &db,
            &d.owner,
            "grant_revoke",
            json!({"id": grant["id"], "version": grant["version"], "reason": "pause pilot"}),
        )
        .await;
        assert_eq!(revoked["status"], "revoked");
        assert_eq!(d.get(&ada_plan).await["approval"], "invalidated");
        assert_eq!(
            d.get(&ada_plan).await["decisions"][0]["invalidated_reason"],
            "grant revoked"
        );
        assert_eq!(d.get(&ben_plan).await["approval"], "approved");

        // Editing or re-revoking a revoked grant is refused.
        assert!(
            grant_refused(
                &db,
                &d.owner,
                "grant_save",
                json!({
                    "id": grant["id"],
                    "version": revoked["version"],
                    "total_budget": 99
                })
            )
            .await
            .contains("revoked grant cannot be edited")
        );
        assert_eq!(
            grant_refused(&db, &d.owner, "grant_revoke", json!({"id": grant["id"]})).await,
            "Grant is already revoked"
        );

        // 5. Owner can manually approve the grant-invalidated plan, making it an ordinary owner approval.
        let manual = d.approve(&ada_plan).await;
        assert_eq!(manual["approval"], "approved");
        assert!(manual["grant_id"].is_null());
        let touch_id = id(&manual["touches"][0], "id").unwrap();
        assert_eq!(
            hold_committed(&db, d.owner.workspace_id, touch_id).await,
            None
        );

        // 6. Owner rejection of a plan outranks a grant created earlier.
        let cleo = d.person("Cleo").await;
        let (aud_cleo, camp_cleo) = d.campaign(&[&cleo]).await;
        let g2 = grant_ok(
            &db,
            &d.owner,
            "grant_save",
            json!({
                "agent_id": d.agent.id,
                "campaign_id": camp_cleo["id"],
                "audience_version": aud_cleo["version"],
                "sender_id": s["id"],
                "channel": "email",
                "expires_at": future_rfc3339(48),
                "max_touches": 2,
                "total_budget": 5
            }),
        )
        .await;
        let cleo_plan = d
            .ask(
                "plan_save",
                json!({
                    "campaign_id": camp_cleo["id"],
                    "contact_id": cleo["id"],
                    "contact_version": cleo["version"],
                    "grant_id": g2["id"],
                    "touches": [mail_at(&s, "First", &due1)]
                }),
            )
            .await;
        assert_eq!(cleo_plan["approval"], "approved");
        let rejected = d
            .own(
                "plan_decide",
                json!({"id": cleo_plan["id"], "version": cleo_plan["version"], "approve": false}),
            )
            .await;
        assert_eq!(rejected["approval"], "rejected");
        assert!(
            d.refused(
                &d.agent,
                "plan_save",
                json!({
                    "id": cleo_plan["id"],
                    "version": cleo_plan["version"],
                    "contact_version": cleo["version"],
                    "grant_id": g2["id"],
                    "touches": [mail_at(&s, "Override attempt", &due1)]
                })
            )
            .await
            .contains("owner rejected")
        );
    })
    .await;
}

#[sqlx::test]
async fn plan_preview_supports_grants_without_persisting_rows(db: PgPool) {
    let d = Desk::new(&db).await;
    set_send_mode(&d, &d.agent, true, "allow").await;

    let ada = d.person("Ada").await;
    let ben = d.person("Ben").await;
    let s = d.sender("email", "desk@example.invalid").await;
    let (audience, campaign) = d.campaign(&[&ada, &ben]).await;
    let expires = future_rfc3339(48);
    let due = future_rfc3339(2);

    with_autonomous_outreach(true, async {
        let grant = grant_ok(
            &db,
            &d.owner,
            "grant_save",
            json!({
                "agent_id": d.agent.id,
                "campaign_id": campaign["id"],
                "audience_version": audience["version"],
                "sender_id": s["id"],
                "channel": "email",
                "expires_at": expires,
                "max_new_contacts_per_day": 1,
                "max_touches": 2,
                "total_budget": 4
            }),
        )
        .await;

        let tables = [
            "outreach_plans",
            "plan_touches",
            "plan_versions",
            "plan_decisions",
            "campaign_grant_usage",
            "campaign_grant_contacts",
            "events",
        ];
        let mut before = Vec::new();
        for tbl in tables {
            before.push(count_rows(&db, tbl).await);
        }

        let preview = d
            .ask(
                "plan_preview",
                json!({
                    "campaign_id": campaign["id"],
                    "contact_id": ada["id"],
                    "contact_version": ada["version"],
                    "grant_id": grant["id"],
                    "touches": [mail_at(&s, "Preview body", &due)]
                }),
            )
            .await;
        for (tbl, was) in tables.into_iter().zip(before) {
            assert_eq!(count_rows(&db, tbl).await, was, "table {tbl} changed");
        }
        assert_eq!(preview["saved"], false);
        assert!(preview["id"].is_null());
        assert_eq!(preview["approval"], "approved");
        assert_eq!(preview["grant_id"], grant["id"]);
        assert_eq!(preview["grant"]["auto_authorized"], true);
        assert_eq!(preview["grant"]["remaining_total_budget"], 4);
        assert_eq!(preview["grant"]["remaining_new_contacts_today"], 1);
        assert_eq!(preview["grant"]["warnings"], json!([]));

        // Consume today's 1 new-contact slot with Ada, then preview Ben -> shows daily limit warning.
        let ada_plan = d
            .ask(
                "plan_save",
                json!({
                    "campaign_id": campaign["id"],
                    "contact_id": ada["id"],
                    "contact_version": ada["version"],
                    "grant_id": grant["id"],
                    "touches": [mail_at(&s, "Real body", &due)]
                }),
            )
            .await;
        let ada_touch = id(&ada_plan["touches"][0], "id").unwrap();
        assert_eq!(
            hold_committed(&db, d.owner.workspace_id, ada_touch).await,
            None
        );

        let ben_preview = d
            .ask(
                "plan_preview",
                json!({
                    "campaign_id": campaign["id"],
                    "contact_id": ben["id"],
                    "contact_version": ben["version"],
                    "grant_id": grant["id"],
                    "touches": [mail_at(&s, "Ben preview", &due)]
                }),
            )
            .await;
        assert_eq!(ben_preview["saved"], false);
        assert_eq!(ben_preview["approval"], "approved");
        assert_eq!(ben_preview["grant"]["remaining_new_contacts_today"], 0);
        assert!(
            ben_preview["touches"][0]["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w == "grant daily new contacts limit currently reached")
        );
    })
    .await;
}

#[sqlx::test]
async fn execution_hold_enforces_atomic_quotas_cutoffs_expiry_and_concurrency(db: PgPool) {
    let d = Desk::new(&db).await;
    let w = d.owner.workspace_id;
    set_send_mode(&d, &d.agent, true, "allow").await;

    let ada = d.person("Ada").await;
    let ben = d.person("Ben").await;
    let cleo = d.person("Cleo").await;
    let s = d.sender("email", "desk@example.invalid").await;
    let (audience, campaign) = d.campaign(&[&ada, &ben, &cleo]).await;
    let now = Utc::now();
    let expires = (now + Duration::hours(72)).to_rfc3339();
    let cutoff = (now + Duration::hours(48)).to_rfc3339();
    let due1 = (now + Duration::hours(1)).to_rfc3339();
    let due2 = (now + Duration::hours(2)).to_rfc3339();

    with_autonomous_outreach(true, async {
        let grant = grant_ok(
            &db,
            &d.owner,
            "grant_save",
            json!({
                "agent_id": d.agent.id,
                "campaign_id": campaign["id"],
                "audience_version": audience["version"],
                "sender_id": s["id"],
                "channel": "email",
                "expires_at": expires,
                "outreach_cutoff_at": cutoff,
                "max_new_contacts_per_day": 1,
                "max_touches": 2,
                "total_budget": 2
            }),
        )
        .await;

        let ada_plan = d
            .ask(
                "plan_save",
                json!({
                    "campaign_id": campaign["id"],
                    "contact_id": ada["id"],
                    "contact_version": ada["version"],
                    "grant_id": grant["id"],
                    "touches": [mail_at(&s, "A1", &due1), mail_at(&s, "A2", &due2)]
                }),
            )
            .await;
        let ben_plan = d
            .ask(
                "plan_save",
                json!({
                    "campaign_id": campaign["id"],
                    "contact_id": ben["id"],
                    "contact_version": ben["version"],
                    "grant_id": grant["id"],
                    "touches": [mail_at(&s, "B1", &due1)]
                }),
            )
            .await;
        let ada_t1 = id(&ada_plan["touches"][0], "id").unwrap();
        let ada_t2 = id(&ada_plan["touches"][1], "id").unwrap();
        let ben_t1 = id(&ben_plan["touches"][0], "id").unwrap();

        // Rollback releases quota reservation.
        {
            let mut tx = db.begin().await.unwrap();
            assert_eq!(hold(&mut tx, w, ada_t1).await.unwrap(), None);
            tx.rollback().await.unwrap();
        }
        assert_eq!(count_rows(&db, "campaign_grant_usage").await, 0);
        assert_eq!(count_rows(&db, "campaign_grant_contacts").await, 0);

        // Claim A1 -> allowed (1/2 budget, 1/1 daily new contact).
        assert_eq!(hold_at_committed(&db, now, w, ada_t1).await, None);
        // Retry of A1 is idempotent (no double-count).
        assert_eq!(hold_at_committed(&db, now, w, ada_t1).await, None);
        assert_eq!(count_rows(&db, "campaign_grant_usage").await, 1);

        // Ben (new contact on same day) is held by daily new-contact limit.
        assert_eq!(
            hold_at_committed(&db, now, w, ben_t1).await.as_deref(),
            Some("grant daily new contacts limit")
        );

        // Ada's second touch is NOT a new contact, so it passes (2/2 budget, 2/2 max_touches).
        assert_eq!(hold_at_committed(&db, now, w, ada_t2).await, None);
        assert_eq!(count_rows(&db, "campaign_grant_usage").await, 2);

        // 25 hours later, daily limit has rolled over, but total_budget is exhausted.
        assert_eq!(
            hold_at_committed(&db, now + Duration::hours(25), w, ben_t1)
                .await
                .as_deref(),
            Some("grant total budget exhausted")
        );

        // Cutoff and expiry checks at execution.
        assert_eq!(
            hold_at_committed(&db, now + Duration::hours(49), w, ada_t1)
                .await
                .as_deref(),
            Some("grant outreach cutoff")
        );
        assert_eq!(
            hold_at_committed(&db, now + Duration::hours(73), w, ada_t1)
                .await
                .as_deref(),
            Some("grant expired")
        );

        // Concurrent atomic claim race on total_budget=1 / max_new_contacts_per_day=1.
        let (aud_race, camp_race) = d.campaign(&[&ada, &ben]).await;
        let race_grant = grant_ok(
            &db,
            &d.owner,
            "grant_save",
            json!({
                "agent_id": d.agent.id,
                "campaign_id": camp_race["id"],
                "audience_version": aud_race["version"],
                "sender_id": s["id"],
                "channel": "email",
                "expires_at": expires,
                "max_new_contacts_per_day": 1,
                "max_touches": 1,
                "total_budget": 1
            }),
        )
        .await;
        let race_a = d
            .ask(
                "plan_save",
                json!({
                    "campaign_id": camp_race["id"],
                    "contact_id": ada["id"],
                    "contact_version": ada["version"],
                    "grant_id": race_grant["id"],
                    "touches": [mail_at(&s, "Race A", &due1)]
                }),
            )
            .await;
        let race_b = d
            .ask(
                "plan_save",
                json!({
                    "campaign_id": camp_race["id"],
                    "contact_id": ben["id"],
                    "contact_version": ben["version"],
                    "grant_id": race_grant["id"],
                    "touches": [mail_at(&s, "Race B", &due1)]
                }),
            )
            .await;
        let ta = id(&race_a["touches"][0], "id").unwrap();
        let tb = id(&race_b["touches"][0], "id").unwrap();

        let (r1, r2) = tokio::join!(hold_committed(&db, w, ta), hold_committed(&db, w, tb));
        let results = [r1, r2];
        assert_eq!(results.iter().filter(|r| r.is_none()).count(), 1);
        assert_eq!(results.iter().filter(|r| r.is_some()).count(), 1);
        let race_used: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM campaign_grant_usage WHERE workspace_id=$1 AND grant_id=$2",
        )
        .bind(w)
        .bind(id(&race_grant, "id").unwrap())
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(race_used, 1);

        // Plan stop_at cutoff held at execution.
        let stop_at = (now + Duration::hours(3)).to_rfc3339();
        let cleo_plan = d
            .ask(
                "plan_save",
                json!({
                    "campaign_id": campaign["id"],
                    "contact_id": cleo["id"],
                    "contact_version": cleo["version"],
                    "stop_at": stop_at,
                    "touches": [mail_at(&s, "Cleo", &due1)]
                }),
            )
            .await;
        let _ = grant_ok(
            &db,
            &d.owner,
            "grant_save",
            json!({
                "id": grant["id"],
                "version": grant["version"],
                "total_budget": 10
            }),
        )
        .await;
        let cleo_plan = d
            .ask(
                "plan_save",
                json!({
                    "id": cleo_plan["id"],
                    "version": cleo_plan["version"],
                    "contact_version": cleo["version"],
                    "stop_at": stop_at,
                    "grant_id": grant["id"],
                    "touches": [mail_at(&s, "Cleo", &due1)]
                }),
            )
            .await;
        let cleo_t = id(&cleo_plan["touches"][0], "id").unwrap();
        assert_eq!(
            hold_at_committed(&db, now + Duration::hours(4), w, cleo_t)
                .await
                .as_deref(),
            Some("outreach cutoff")
        );
    })
    .await;

    // With COMET_AUTONOMOUS_OUTREACH OFF, hold blocks grant touches immediately.
    let any_grant_touch: Uuid =
        sqlx::query_scalar("SELECT touch_id FROM campaign_grant_usage LIMIT 1")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(
        hold_committed(&db, w, any_grant_touch).await.as_deref(),
        Some("autonomous outreach disabled")
    );
}

#[sqlx::test]
async fn live_allowed_remains_mandatory_for_unipile_grants(db: PgPool) {
    sqlx::query("ALTER TABLE sender_accounts DROP CONSTRAINT IF EXISTS live_providers_disabled")
        .execute(&db)
        .await
        .unwrap();

    let d = Desk::new(&db).await;
    let w = d.owner.workspace_id;
    set_send_mode(&d, &d.agent, true, "allow").await;

    let allowed_contact = d
        .ask(
            "contact_create",
            json!({"name": "Self Target", "email": "self-target@example.invalid"}),
        )
        .await;
    let stranger = d
        .ask(
            "contact_create",
            json!({"name": "Stranger", "email": "stranger@example.invalid"}),
        )
        .await;
    let (audience, campaign) = d.campaign(&[&allowed_contact, &stranger]).await;

    let uni = d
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
    let uni_id = id(&uni, "id").unwrap();
    sqlx::query(
        "INSERT INTO unipile_accounts(
             workspace_id, sender_id, provider_account_id, provider_type, status,
             provider_status, capabilities, last_synced_at
         ) VALUES($1, $2, 'acc_fictional_grant_01', 'GOOGLE', 'ok', 'RUNNING', $3, now())",
    )
    .bind(w)
    .bind(uni_id)
    .bind(json!({"verified_identity": "owner@example.invalid"}))
    .execute(&db)
    .await
    .unwrap();

    let policy = LivePolicy::parse(
        Some("1"),
        Some("enabled"),
        Some(
            &json!([{
                "workspace_id": w,
                "sender_id": uni_id,
                "channel": "email",
                "recipient": "self-target@example.invalid"
            }])
            .to_string(),
        ),
    )
    .unwrap();
    let allowlist = WorkspaceCredentialAllowlist::from_json(
        &json!({ w.to_string(): ["env:UNIPILE_OWN"] }).to_string(),
    )
    .unwrap();
    let expires = future_rfc3339(48);
    let due = future_rfc3339(2);

    // Activate verified Unipile sender under live policy.
    with_test_policy(policy.clone(), async {
        with_test_allowlist(allowlist.clone(), async {
            let active = d
                .own(
                    "sender_save",
                    json!({"id": uni_id, "version": 1, "enabled": true}),
                )
                .await;
            assert_eq!(active["enabled"], true);
        })
        .await;
    })
    .await;

    // Even with COMET_AUTONOMOUS_OUTREACH=enabled, creating a Unipile grant fails when live policy is OFF.
    with_autonomous_outreach(true, async {
        assert!(
            grant_refused(
                &db,
                &d.owner,
                "grant_save",
                json!({
                    "agent_id": d.agent.id,
                    "campaign_id": campaign["id"],
                    "audience_version": audience["version"],
                    "sender_id": uni_id,
                    "channel": "email",
                    "expires_at": expires,
                    "max_touches": 1,
                    "total_budget": 2
                })
            )
            .await
            .contains("Live Unipile delivery is disabled")
        );
    })
    .await;

    // With BOTH COMET_AUTONOMOUS_OUTREACH=enabled AND live policy ON:
    let touch_id = with_autonomous_outreach(true, async {
        with_test_policy(policy.clone(), async {
            with_test_allowlist(allowlist.clone(), async {
                let grant = grant_ok(
                    &db,
                    &d.owner,
                    "grant_save",
                    json!({
                        "agent_id": d.agent.id,
                        "campaign_id": campaign["id"],
                        "audience_version": audience["version"],
                        "sender_id": uni_id,
                        "channel": "email",
                        "expires_at": expires,
                        "max_touches": 1,
                        "total_budget": 2
                    }),
                )
                .await;

                // Stranger in same frozen audience is STILL blocked by live::allowed.
                assert!(
                    d.refused(
                        &d.agent,
                        "plan_save",
                        json!({
                            "campaign_id": campaign["id"],
                            "contact_id": stranger["id"],
                            "contact_version": stranger["version"],
                            "grant_id": grant["id"],
                            "touches": [mail_at(&uni, "Blocked stranger", &due)]
                        })
                    )
                    .await
                    .contains("not authorized for live Unipile delivery")
                );

                // Explicitly allowlisted recipient succeeds.
                let plan = d
                    .ask(
                        "plan_save",
                        json!({
                            "campaign_id": campaign["id"],
                            "contact_id": allowed_contact["id"],
                            "contact_version": allowed_contact["version"],
                            "grant_id": grant["id"],
                            "touches": [mail_at(&uni, "Allowed self", &due)]
                        }),
                    )
                    .await;
                assert_eq!(plan["approval"], "approved");
                id(&plan["touches"][0], "id").unwrap()
            })
            .await
        })
        .await
    })
    .await;

    // At execution: live policy OFF holds the Unipile touch even when autonomous outreach is ON.
    with_autonomous_outreach(true, async {
        assert_eq!(
            hold_committed(&db, w, touch_id).await.as_deref(),
            Some("live delivery disabled")
        );
    })
    .await;

    // At execution: autonomous outreach OFF holds the touch even when live::allowed is TRUE.
    with_test_policy(policy.clone(), async {
        assert_eq!(
            hold_committed(&db, w, touch_id).await.as_deref(),
            Some("autonomous outreach disabled")
        );
    })
    .await;

    // At execution: BOTH flags and exact live::allowed route permit claim.
    with_autonomous_outreach(true, async {
        with_test_policy(policy, async {
            assert_eq!(hold_committed(&db, w, touch_id).await, None);
        })
        .await;
    })
    .await;
}

#[sqlx::test]
async fn standing_grant_requires_autonomous_mode_anchor_campaign_and_owner_approval(db: PgPool) {
    let d = Desk::new(&db).await;
    let w = d.owner.workspace_id;
    let campaign_agent = extra_agent_with_mode(&db, w, "CampBot", "allow", "campaign").await;
    let auto_agent = extra_agent_with_mode(&db, w, "AutoBot", "allow", "autonomous").await;

    let ada = d.person("Ada").await;
    let s = d.sender("email", "desk@example.invalid").await;
    let (audience, anchor) = d.campaign(&[&ada]).await;
    let completed_campaign = d
        .ask(
            "campaign_save",
            json!({"name": "Done", "audience_id": audience["id"], "status": "completed"}),
        )
        .await;
    let expires = future_rfc3339(48);
    let due = future_rfc3339(2);

    // Kill switch OFF: standing grant issue refused.
    assert!(
        grant_refused(
            &db,
            &d.owner,
            "grant_save",
            json!({
                "agent_id": auto_agent.id,
                "campaign_id": anchor["id"],
                "audience_version": audience["version"],
                "sender_id": s["id"],
                "channel": "email",
                "scope": "standing",
                "expires_at": expires,
                "max_touches": 2,
                "total_budget": 10
            })
        )
        .await
        .contains("COMET_AUTONOMOUS_OUTREACH=enabled")
    );

    with_autonomous_outreach(true, async {
        // Invalid scope values are rejected.
        for bad_scope in [json!("global"), json!(""), json!(null), json!(42)] {
            assert!(
                grant_refused(
                    &db,
                    &d.owner,
                    "grant_save",
                    json!({
                        "agent_id": auto_agent.id,
                        "campaign_id": anchor["id"],
                        "audience_version": audience["version"],
                        "sender_id": s["id"],
                        "channel": "email",
                        "scope": bad_scope,
                        "expires_at": expires,
                        "max_touches": 2,
                        "total_budget": 10
                    })
                )
                .await
                .contains("scope")
            );
        }

        // Standing grants are owner-only (agents cannot self-issue).
        assert_eq!(
            grant_refused(
                &db,
                &auto_agent,
                "grant_save",
                json!({
                    "agent_id": auto_agent.id,
                    "campaign_id": anchor["id"],
                    "audience_version": audience["version"],
                    "sender_id": s["id"],
                    "channel": "email",
                    "scope": "standing",
                    "expires_at": expires,
                    "max_touches": 2,
                    "total_budget": 10
                })
            )
            .await,
            "Human authority required"
        );

        // Standing grants STILL require an anchor campaign_id and reject completed/cancelled anchors.
        assert!(
            grant_refused(
                &db,
                &d.owner,
                "grant_save",
                json!({
                    "agent_id": auto_agent.id,
                    "audience_version": audience["version"],
                    "sender_id": s["id"],
                    "channel": "email",
                    "scope": "standing",
                    "expires_at": expires,
                    "max_touches": 2,
                    "total_budget": 10
                })
            )
            .await
            .contains("campaign_id")
        );
        assert!(
            grant_refused(
                &db,
                &d.owner,
                "grant_save",
                json!({
                    "agent_id": auto_agent.id,
                    "campaign_id": completed_campaign["id"],
                    "audience_version": audience["version"],
                    "sender_id": s["id"],
                    "channel": "email",
                    "scope": "standing",
                    "expires_at": expires,
                    "max_touches": 2,
                    "total_budget": 10
                })
            )
            .await
            .contains("already completed")
        );

        // Review and campaign agents CANNOT be issued a standing grant.
        for non_auto in [&d.agent, &campaign_agent] {
            assert!(
                grant_refused(
                    &db,
                    &d.owner,
                    "grant_save",
                    json!({
                        "agent_id": non_auto.id,
                        "campaign_id": anchor["id"],
                        "audience_version": audience["version"],
                        "sender_id": s["id"],
                        "channel": "email",
                        "scope": "standing",
                        "expires_at": expires,
                        "max_touches": 2,
                        "total_budget": 10
                    })
                )
                .await
                .contains("autonomous mode")
            );
        }

        // Deny remains independently blocked even if an agent previously held autonomous mode.
        set_send_mode(&d, &auto_agent, true, "deny").await;
        assert!(
            grant_refused(
                &db,
                &d.owner,
                "grant_save",
                json!({
                    "agent_id": auto_agent.id,
                    "campaign_id": anchor["id"],
                    "audience_version": audience["version"],
                    "sender_id": s["id"],
                    "channel": "email",
                    "scope": "standing",
                    "expires_at": expires,
                    "max_touches": 2,
                    "total_budget": 10
                })
            )
            .await
            .contains("autonomous mode")
        );

        // Restore autonomous mode -> owner issues standing grant cleanly.
        set_autonomy_mode(&d, &auto_agent, true, "autonomous").await;
        let standing = grant_ok(
            &db,
            &d.owner,
            "grant_save",
            json!({
                "agent_id": auto_agent.id,
                "campaign_id": anchor["id"],
                "audience_version": audience["version"],
                "sender_id": s["id"],
                "channel": "email",
                "scope": "standing",
                "expires_at": expires,
                "max_touches": 2,
                "total_budget": 10
            }),
        )
        .await;
        assert_eq!(standing["scope"], "standing");
        assert_eq!(standing["campaign_id"], anchor["id"]);
        assert_eq!(standing["audience_id"], audience["id"]);
        assert_eq!(standing["active"], true);

        // Scope is immutable on edit.
        assert!(
            grant_refused(
                &db,
                &d.owner,
                "grant_save",
                json!({
                    "id": standing["id"],
                    "version": standing["version"],
                    "scope": "campaign",
                    "total_budget": 12
                })
            )
            .await
            .contains("keeps its agent, campaign, scope, sender and channel")
        );

        // Both campaign and autonomous agents may use campaign grants; review never delegates.
        let camp_for_camp = grant_ok(
            &db,
            &d.owner,
            "grant_save",
            json!({
                "agent_id": campaign_agent.id,
                "campaign_id": anchor["id"],
                "audience_version": audience["version"],
                "sender_id": s["id"],
                "channel": "email",
                "expires_at": expires,
                "max_touches": 2,
                "total_budget": 5
            }),
        )
        .await;
        assert_eq!(camp_for_camp["scope"], "campaign");

        let camp_for_auto = grant_ok(
            &db,
            &d.owner,
            "grant_save",
            json!({
                "agent_id": auto_agent.id,
                "campaign_id": anchor["id"],
                "audience_version": audience["version"],
                "sender_id": s["id"],
                "channel": "email",
                "scope": "campaign",
                "expires_at": expires,
                "max_touches": 2,
                "total_budget": 5
            }),
        )
        .await;
        assert_eq!(camp_for_auto["scope"], "campaign");

        let camp_for_review = grant_ok(
            &db,
            &d.owner,
            "grant_save",
            json!({
                "agent_id": d.agent.id,
                "campaign_id": anchor["id"],
                "audience_version": audience["version"],
                "sender_id": s["id"],
                "channel": "email",
                "expires_at": expires,
                "max_touches": 2,
                "total_budget": 5
            }),
        )
        .await;

        // Review agent cannot use its campaign grant.
        assert_eq!(
            d.refused(
                &d.agent,
                "plan_save",
                json!({
                    "campaign_id": anchor["id"],
                    "contact_id": ada["id"],
                    "contact_version": ada["version"],
                    "grant_id": camp_for_review["id"],
                    "touches": [mail_at(&s, "Review blocked", &due)]
                })
            )
            .await,
            "Autonomous grants require send_mode allow"
        );

        // Campaign agent CAN use its campaign grant.
        let ben = d.person("Ben").await;
        let (aud_b, camp_b) = d.campaign(&[&ben]).await;
        let camp_for_camp_b = grant_ok(
            &db,
            &d.owner,
            "grant_save",
            json!({
                "agent_id": campaign_agent.id,
                "campaign_id": camp_b["id"],
                "audience_version": aud_b["version"],
                "sender_id": s["id"],
                "channel": "email",
                "expires_at": expires,
                "max_touches": 2,
                "total_budget": 5
            }),
        )
        .await;
        let p_camp = d
            .send(
                &campaign_agent,
                "plan_save",
                json!({
                    "campaign_id": camp_b["id"],
                    "contact_id": ben["id"],
                    "contact_version": ben["version"],
                    "grant_id": camp_for_camp_b["id"],
                    "touches": [mail_at(&s, "Campaign mode OK", &due)]
                }),
            )
            .await
            .unwrap();
        assert_eq!(p_camp["approval"], "approved");

        // Autonomous agent CAN also use a campaign grant.
        let p_auto_camp = d
            .send(
                &auto_agent,
                "plan_save",
                json!({
                    "campaign_id": anchor["id"],
                    "contact_id": ada["id"],
                    "contact_version": ada["version"],
                    "grant_id": camp_for_auto["id"],
                    "touches": [mail_at(&s, "Auto mode campaign grant OK", &due)]
                }),
            )
            .await
            .unwrap();
        assert_eq!(p_auto_camp["approval"], "approved");

        // grant_list exposes scope and supports filtering by scope.
        let standing_list =
            grant_ok(&db, &auto_agent, "grant_list", json!({"scope": "standing"})).await;
        assert_eq!(standing_list["grants"].as_array().unwrap().len(), 1);
        assert_eq!(standing_list["grants"][0]["id"], standing["id"]);
        assert_eq!(standing_list["grants"][0]["scope"], "standing");

        let campaign_list =
            grant_ok(&db, &auto_agent, "grant_list", json!({"scope": "campaign"})).await;
        assert_eq!(campaign_list["grants"].as_array().unwrap().len(), 1);
        assert_eq!(campaign_list["grants"][0]["id"], camp_for_auto["id"]);
        assert_eq!(campaign_list["grants"][0]["scope"], "campaign");

        // Editing an existing standing grant is refused if the agent is downgraded from autonomous.
        set_autonomy_mode(&d, &auto_agent, true, "campaign").await;
        assert!(
            grant_refused(
                &db,
                &d.owner,
                "grant_save",
                json!({
                    "id": standing["id"],
                    "version": standing["version"],
                    "total_budget": 15
                })
            )
            .await
            .contains("autonomous mode")
        );

        // Restoring autonomous allows editing the standing grant even after anchor campaign completes.
        set_autonomy_mode(&d, &auto_agent, true, "autonomous").await;
        d.own(
            "campaign_save",
            json!({"id": anchor["id"], "version": anchor["version"], "status": "completed"}),
        )
        .await;
        let updated = grant_ok(
            &db,
            &d.owner,
            "grant_save",
            json!({
                "id": standing["id"],
                "version": standing["version"],
                "total_budget": 15
            }),
        )
        .await;
        assert_eq!(updated["scope"], "standing");
        assert_eq!(updated["total_budget"], 15);
    })
    .await;
}

#[sqlx::test]
async fn standing_grant_spans_campaigns_on_same_frozen_audience_with_shared_bounds(db: PgPool) {
    let d = Desk::new(&db).await;
    let w = d.owner.workspace_id;
    set_autonomy_mode(&d, &d.agent, true, "autonomous").await;

    let ada = d.person("Ada").await;
    let ben = d.person("Ben").await;
    let cleo = d.person("Cleo").await;
    let dave = d.person("Dave").await;
    let s1 = d.sender("email", "desk@example.invalid").await;
    let s2 = d.sender("email", "other@example.invalid").await;

    let (audience_a, camp_1) = d.campaign(&[&ada, &ben, &cleo]).await;
    let camp_2 = d
        .ask(
            "campaign_save",
            json!({"name": "Follow-up", "audience_id": audience_a["id"], "status": "active"}),
        )
        .await;
    let camp_4 = d
        .ask(
            "campaign_save",
            json!({"name": "Third wave", "audience_id": audience_a["id"], "status": "active"}),
        )
        .await;
    // Different audience_id containing the exact same people must NOT be authorized by the grant.
    let (_audience_other, camp_other_aud) = d.campaign(&[&ada, &ben]).await;

    let now = Utc::now();
    let expires = (now + Duration::hours(72)).to_rfc3339();
    let cutoff = (now + Duration::hours(48)).to_rfc3339();
    let due1 = (now + Duration::hours(1)).to_rfc3339();
    let due2 = (now + Duration::hours(2)).to_rfc3339();
    let past_cutoff = (now + Duration::hours(50)).to_rfc3339();

    with_autonomous_outreach(true, async {
        let grant = grant_ok(
            &db,
            &d.owner,
            "grant_save",
            json!({
                "agent_id": d.agent.id,
                "campaign_id": camp_1["id"],
                "audience_version": audience_a["version"],
                "sender_id": s1["id"],
                "channel": "email",
                "scope": "standing",
                "expires_at": expires,
                "outreach_cutoff_at": cutoff,
                "max_new_contacts_per_day": 1,
                "max_touches": 2,
                "total_budget": 3
            }),
        )
        .await;
        assert_eq!(grant["scope"], "standing");

        // plan_preview on second campaign C2 reports standing scope without persisting rows.
        let tables = [
            "outreach_plans",
            "plan_touches",
            "plan_versions",
            "plan_decisions",
            "campaign_grant_usage",
            "campaign_grant_contacts",
            "events",
        ];
        let mut before = Vec::new();
        for tbl in tables {
            before.push(count_rows(&db, tbl).await);
        }
        let preview = d
            .ask(
                "plan_preview",
                json!({
                    "campaign_id": camp_2["id"],
                    "contact_id": ada["id"],
                    "contact_version": ada["version"],
                    "grant_id": grant["id"],
                    "touches": [mail_at(&s1, "Preview C2", &due1)]
                }),
            )
            .await;
        for (tbl, was) in tables.into_iter().zip(before) {
            assert_eq!(count_rows(&db, tbl).await, was, "table {tbl} changed");
        }
        assert_eq!(preview["saved"], false);
        assert_eq!(preview["approval"], "approved");
        assert_eq!(preview["grant_id"], grant["id"]);
        assert_eq!(preview["grant"]["scope"], "standing");

        // Different audience_id, wrong sender, and past cutoff on C2 are all refused.
        assert!(
            d.refused(
                &d.agent,
                "plan_save",
                json!({
                    "campaign_id": camp_other_aud["id"],
                    "contact_id": ada["id"],
                    "contact_version": ada["version"],
                    "grant_id": grant["id"],
                    "touches": [mail_at(&s1, "Wrong audience", &due1)]
                })
            )
            .await
            .contains("outside grant scope")
        );
        assert!(
            d.refused(
                &d.agent,
                "plan_save",
                json!({
                    "campaign_id": camp_2["id"],
                    "contact_id": ada["id"],
                    "contact_version": ada["version"],
                    "grant_id": grant["id"],
                    "touches": [mail_at(&s2, "Wrong sender", &due1)]
                })
            )
            .await
            .contains("Touch sender is outside grant scope")
        );
        assert!(
            d.refused(
                &d.agent,
                "plan_save",
                json!({
                    "campaign_id": camp_2["id"],
                    "contact_id": ada["id"],
                    "contact_version": ada["version"],
                    "grant_id": grant["id"],
                    "touches": [mail_at(&s1, "Past cutoff", &past_cutoff)]
                })
            )
            .await
            .contains("exceeds grant outreach cutoff")
        );

        // Adding Dave to audience_a (v1 -> v2) does NOT include Dave in frozen v1 snapshot on C2.
        d.ask(
            "audience_save",
            json!({
                "id": audience_a["id"],
                "version": audience_a["version"],
                "contact_ids": [ada["id"], ben["id"], cleo["id"], dave["id"]]
            }),
        )
        .await;
        assert!(
            d.refused(
                &d.agent,
                "plan_save",
                json!({
                    "campaign_id": camp_2["id"],
                    "contact_id": dave["id"],
                    "contact_version": dave["version"],
                    "grant_id": grant["id"],
                    "touches": [mail_at(&s1, "Dave not frozen", &due1)]
                })
            )
            .await
            .contains("frozen audience snapshot")
        );

        // Authorize Ada in C1 and Ada, Ben, Cleo in C2 under the same standing grant.
        let p_c1_ada = d
            .ask(
                "plan_save",
                json!({
                    "campaign_id": camp_1["id"],
                    "contact_id": ada["id"],
                    "contact_version": ada["version"],
                    "grant_id": grant["id"],
                    "touches": [mail_at(&s1, "C1 Ada", &due1)]
                }),
            )
            .await;
        assert_eq!(p_c1_ada["approval"], "approved");

        let p_c2_ada = d
            .ask(
                "plan_save",
                json!({
                    "campaign_id": camp_2["id"],
                    "contact_id": ada["id"],
                    "contact_version": ada["version"],
                    "grant_id": grant["id"],
                    "touches": [mail_at(&s1, "C2 Ada", &due2)]
                }),
            )
            .await;
        assert_eq!(p_c2_ada["approval"], "approved");
        assert_eq!(p_c2_ada["grant_id"], grant["id"]);

        // Audit event records the plan's actual campaign_id (camp_2) and grant_scope="standing".
        let events = d
            .ask("events_since", json!({"after": 0, "limit": 100}))
            .await;
        let auto_ev = events["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["kind"] == "plan.auto_authorized" && e["detail"]["id"] == p_c2_ada["id"])
            .expect("plan.auto_authorized for camp_2");
        assert_eq!(auto_ev["detail"]["campaign_id"], camp_2["id"]);
        assert_eq!(auto_ev["detail"]["grant_scope"], "standing");

        let p_c2_ben = d
            .ask(
                "plan_save",
                json!({
                    "campaign_id": camp_2["id"],
                    "contact_id": ben["id"],
                    "contact_version": ben["version"],
                    "grant_id": grant["id"],
                    "touches": [mail_at(&s1, "C2 Ben", &due1)]
                }),
            )
            .await;
        let p_c2_cleo = d
            .ask(
                "plan_save",
                json!({
                    "campaign_id": camp_2["id"],
                    "contact_id": cleo["id"],
                    "contact_version": cleo["version"],
                    "grant_id": grant["id"],
                    "touches": [mail_at(&s1, "C2 Cleo", &due1)]
                }),
            )
            .await;

        let t_c1_ada = id(&p_c1_ada["touches"][0], "id").unwrap();
        let t_c2_ada = id(&p_c2_ada["touches"][0], "id").unwrap();
        let t_c2_ben = id(&p_c2_ben["touches"][0], "id").unwrap();
        let t_c2_cleo = id(&p_c2_cleo["touches"][0], "id").unwrap();

        // Dispatch C1 Ada (1/3 total budget, 1/1 daily new contact, Ada 1/2 max_touches).
        assert_eq!(hold_at_committed(&db, now, w, t_c1_ada).await, None);

        // Dispatch C2 Ben on same day -> held by shared daily new-contact limit across C1+C2!
        assert_eq!(
            hold_at_committed(&db, now, w, t_c2_ben).await.as_deref(),
            Some("grant daily new contacts limit")
        );

        // Dispatch C2 Ada on same day -> allowed (Ada already counted; 2/3 budget, Ada 2/2 max_touches).
        assert_eq!(hold_at_committed(&db, now, w, t_c2_ada).await, None);

        // Authorizing a 3rd touch for Ada in C4 fails max_touches=2 across campaigns!
        assert!(
            d.refused(
                &d.agent,
                "plan_save",
                json!({
                    "campaign_id": camp_4["id"],
                    "contact_id": ada["id"],
                    "contact_version": ada["version"],
                    "grant_id": grant["id"],
                    "touches": [mail_at(&s1, "C4 Ada over max_touches", &due2)]
                })
            )
            .await
            .contains("exceeds grant max_touches")
        );

        // After 25h, daily window rolled over -> C2 Ben succeeds (3/3 total budget).
        assert_eq!(
            hold_at_committed(&db, now + Duration::hours(25), w, t_c2_ben).await,
            None
        );

        // C2 Cleo is held by shared total_budget=3 exhausted across C1+C2!
        assert_eq!(
            hold_at_committed(&db, now + Duration::hours(25), w, t_c2_cleo)
                .await
                .as_deref(),
            Some("grant total budget exhausted")
        );

        // Cutoff and expiry enforced on C2 touches at dispatch.
        assert_eq!(
            hold_at_committed(&db, now + Duration::hours(49), w, t_c2_ada)
                .await
                .as_deref(),
            Some("grant outreach cutoff")
        );
        assert_eq!(
            hold_at_committed(&db, now + Duration::hours(73), w, t_c2_ada)
                .await
                .as_deref(),
            Some("grant expired")
        );

        // Concurrent atomic claim race across TWO campaigns sharing a standing grant with total_budget=1.
        let (aud_race, race_c1) = d.campaign(&[&ada, &ben]).await;
        let race_c2 = d
            .ask(
                "campaign_save",
                json!({"name": "Race C2", "audience_id": aud_race["id"], "status": "active"}),
            )
            .await;
        let race_grant = grant_ok(
            &db,
            &d.owner,
            "grant_save",
            json!({
                "agent_id": d.agent.id,
                "campaign_id": race_c1["id"],
                "audience_version": aud_race["version"],
                "sender_id": s1["id"],
                "channel": "email",
                "scope": "standing",
                "expires_at": expires,
                "max_new_contacts_per_day": 5,
                "max_touches": 1,
                "total_budget": 1
            }),
        )
        .await;
        let race_p1 = d
            .ask(
                "plan_save",
                json!({
                    "campaign_id": race_c1["id"],
                    "contact_id": ada["id"],
                    "contact_version": ada["version"],
                    "grant_id": race_grant["id"],
                    "touches": [mail_at(&s1, "Race C1", &due1)]
                }),
            )
            .await;
        let race_p2 = d
            .ask(
                "plan_save",
                json!({
                    "campaign_id": race_c2["id"],
                    "contact_id": ben["id"],
                    "contact_version": ben["version"],
                    "grant_id": race_grant["id"],
                    "touches": [mail_at(&s1, "Race C2", &due1)]
                }),
            )
            .await;
        let t_r1 = id(&race_p1["touches"][0], "id").unwrap();
        let t_r2 = id(&race_p2["touches"][0], "id").unwrap();
        let (res1, res2) = tokio::join!(hold_committed(&db, w, t_r1), hold_committed(&db, w, t_r2));
        let results = [res1, res2];
        assert_eq!(results.iter().filter(|r| r.is_none()).count(), 1);
        assert_eq!(results.iter().filter(|r| r.is_some()).count(), 1);
        let race_used: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM campaign_grant_usage WHERE workspace_id=$1 AND grant_id=$2",
        )
        .bind(w)
        .bind(id(&race_grant, "id").unwrap())
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(race_used, 1);
    })
    .await;
}

#[sqlx::test]
async fn standing_grant_downgrade_revocation_audience_removal_and_final_dispatch_recheck(
    db: PgPool,
) {
    let d = Desk::new(&db).await;
    let w = d.owner.workspace_id;
    set_autonomy_mode(&d, &d.agent, true, "autonomous").await;

    let ada = d.person("Ada").await;
    let ben = d.person("Ben").await;
    let cleo = d.person("Cleo").await;
    let s = d.sender("email", "desk@example.invalid").await;
    let (audience, camp_1) = d.campaign(&[&ada, &ben, &cleo]).await;
    let camp_2 = d
        .ask(
            "campaign_save",
            json!({"name": "Wave 2", "audience_id": audience["id"], "status": "active"}),
        )
        .await;
    let now = Utc::now();
    let expires = (now + Duration::hours(48)).to_rfc3339();
    let due1 = (now + Duration::hours(1)).to_rfc3339();

    // Ordinary owner-approved plan on C2 for Cleo.
    let owner_plan = d
        .approve(
            &d.plan(&camp_2, &cleo, json!([mail_at(&s, "Owner C2", &due1)]))
                .await,
        )
        .await;
    assert_eq!(owner_plan["approval"], "approved");

    with_autonomous_outreach(true, async {
        let g_camp = grant_ok(
            &db,
            &d.owner,
            "grant_save",
            json!({
                "agent_id": d.agent.id,
                "campaign_id": camp_1["id"],
                "audience_version": audience["version"],
                "sender_id": s["id"],
                "channel": "email",
                "scope": "campaign",
                "expires_at": expires,
                "max_touches": 2,
                "total_budget": 10
            }),
        )
        .await;
        let g_stand = grant_ok(
            &db,
            &d.owner,
            "grant_save",
            json!({
                "agent_id": d.agent.id,
                "campaign_id": camp_1["id"],
                "audience_version": audience["version"],
                "sender_id": s["id"],
                "channel": "email",
                "scope": "standing",
                "expires_at": expires,
                "max_touches": 2,
                "total_budget": 10
            }),
        )
        .await;

        let p_camp = d
            .ask(
                "plan_save",
                json!({
                    "campaign_id": camp_1["id"],
                    "contact_id": ben["id"],
                    "contact_version": ben["version"],
                    "grant_id": g_camp["id"],
                    "touches": [mail_at(&s, "Camp Ben", &due1)]
                }),
            )
            .await;
        let mut p_stand = d
            .ask(
                "plan_save",
                json!({
                    "campaign_id": camp_2["id"],
                    "contact_id": ada["id"],
                    "contact_version": ada["version"],
                    "grant_id": g_stand["id"],
                    "touches": [mail_at(&s, "Stand Ada C2", &due1)]
                }),
            )
            .await;
        assert_eq!(p_camp["approval"], "approved");
        assert_eq!(p_stand["approval"], "approved");

        // 1. Downgrade autonomous -> campaign:
        //    - standing plan permanently invalidated
        //    - campaign grant plan STAYS approved and dispatches
        //    - ordinary owner approval STAYS approved
        set_autonomy_mode(&d, &d.agent, true, "campaign").await;
        let stand_down = d.get(&p_stand).await;
        assert_eq!(stand_down["approval"], "invalidated");
        assert_eq!(
            stand_down["decisions"][0]["invalidated_reason"],
            "agent autonomous permission revoked"
        );
        assert_eq!(d.get(&p_camp).await["approval"], "approved");
        assert_eq!(d.get(&owner_plan).await["approval"], "approved");
        assert_eq!(
            hold_at_committed(&db, now, w, id(&p_camp["touches"][0], "id").unwrap()).await,
            None
        );

        // Campaign agent cannot re-authorize under the standing grant.
        assert!(
            d.refused(
                &d.agent,
                "plan_save",
                json!({
                    "id": p_stand["id"],
                    "version": p_stand["version"],
                    "contact_version": ada["version"],
                    "grant_id": g_stand["id"],
                    "touches": [mail_at(&s, "Blocked in campaign mode", &due1)]
                })
            )
            .await
            .contains("Standing grants require autonomous mode")
        );

        // Restoring autonomous NEVER revives the previously invalidated standing plan.
        set_autonomy_mode(&d, &d.agent, true, "autonomous").await;
        assert_eq!(d.get(&p_stand).await["approval"], "invalidated");

        // 2. Final dispatch re-check (claim -> downgrade/revoke -> attempt revalidation):
        p_stand = d
            .ask(
                "plan_save",
                json!({
                    "id": p_stand["id"],
                    "version": p_stand["version"],
                    "contact_version": ada["version"],
                    "grant_id": g_stand["id"],
                    "touches": [mail_at(&s, "Stand Ada C2 v2", &due1)]
                }),
            )
            .await;
        assert_eq!(p_stand["approval"], "approved");
        let t_stand = id(&p_stand["touches"][0], "id").unwrap();

        // First hold_at simulates Worker::claim() reserving usage.
        assert_eq!(hold_at_committed(&db, now, w, t_stand).await, None);
        // Owner downgrades agent autonomous -> campaign before Worker::attempt() dispatches.
        set_autonomy_mode(&d, &d.agent, true, "campaign").await;
        // Second hold_at simulates Worker::attempt() final dispatch revalidation -> BLOCKED!
        assert_eq!(
            hold_at_committed(&db, now, w, t_stand).await.as_deref(),
            Some("approval invalidated")
        );

        // 3. Lowering max_touches on standing grant invalidates cross-campaign plans that now exceed remaining per-contact cap.
        set_autonomy_mode(&d, &d.agent, true, "autonomous").await;
        // Ada already has 1 claimed touch in campaign_grant_usage from t_stand; authorize a C1 plan with 1 touch (total 2 <= 2).
        let p_stand_c1 = d
            .ask(
                "plan_save",
                json!({
                    "campaign_id": camp_1["id"],
                    "contact_id": ada["id"],
                    "contact_version": ada["version"],
                    "grant_id": g_stand["id"],
                    "touches": [mail_at(&s, "Stand Ada C1", &due1)]
                }),
            )
            .await;
        assert_eq!(p_stand_c1["approval"], "approved");

        let g_stand_v2 = grant_ok(
            &db,
            &d.owner,
            "grant_save",
            json!({
                "id": g_stand["id"],
                "version": g_stand["version"],
                "max_touches": 1
            }),
        )
        .await;
        assert_eq!(d.get(&p_stand_c1).await["approval"], "invalidated");
        assert_eq!(
            d.get(&p_stand_c1).await["decisions"][0]["invalidated_reason"],
            "grant updated"
        );

        // 4. Audience removal revokes frozen recipient across ALL campaigns under standing grant,
        //    and re-adding never restores eligibility.
        let g_stand_v3 = grant_ok(
            &db,
            &d.owner,
            "grant_save",
            json!({
                "id": g_stand_v2["id"],
                "version": g_stand_v2["version"],
                "max_touches": 5
            }),
        )
        .await;
        let p_c2_ben = d
            .ask(
                "plan_save",
                json!({
                    "campaign_id": camp_2["id"],
                    "contact_id": ben["id"],
                    "contact_version": ben["version"],
                    "grant_id": g_stand_v3["id"],
                    "touches": [mail_at(&s, "Ben C2", &due1)]
                }),
            )
            .await;
        assert_eq!(p_c2_ben["approval"], "approved");
        let aud_v2 = d
            .ask(
                "audience_save",
                json!({
                    "id": audience["id"],
                    "version": audience["version"],
                    "contact_ids": [ada["id"], cleo["id"]]
                }),
            )
            .await;
        assert_eq!(d.get(&p_c2_ben).await["approval"], "invalidated");
        let _aud_v3 = d
            .ask(
                "audience_save",
                json!({
                    "id": audience["id"],
                    "version": aud_v2["version"],
                    "contact_ids": [ada["id"], ben["id"], cleo["id"]]
                }),
            )
            .await;
        assert!(
            d.refused(
                &d.agent,
                "plan_save",
                json!({
                    "id": p_c2_ben["id"],
                    "version": p_c2_ben["version"],
                    "contact_version": ben["version"],
                    "grant_id": g_stand_v3["id"],
                    "touches": [mail_at(&s, "Ben C2 revived?", &due1)]
                })
            )
            .await
            .contains("removed from the audience")
        );

        // 5. Revoking standing grant invalidates plans across campaigns, keeps owner approval intact.
        let camp_3 = d
            .ask(
                "campaign_save",
                json!({"name": "Wave 3", "audience_id": audience["id"], "status": "active"}),
            )
            .await;
        let p_c1_ada_again = d
            .ask(
                "plan_save",
                json!({
                    "id": p_stand_c1["id"],
                    "version": p_stand_c1["version"],
                    "contact_version": ada["version"],
                    "grant_id": g_stand_v3["id"],
                    "touches": [mail_at(&s, "Ada C1 before revoke", &due1)]
                }),
            )
            .await;
        let p_c3_ada = d
            .ask(
                "plan_save",
                json!({
                    "campaign_id": camp_3["id"],
                    "contact_id": ada["id"],
                    "contact_version": ada["version"],
                    "grant_id": g_stand_v3["id"],
                    "touches": [mail_at(&s, "Ada C3 before revoke", &due1)]
                }),
            )
            .await;
        assert_eq!(p_c1_ada_again["approval"], "approved");
        assert_eq!(p_c3_ada["approval"], "approved");

        let t_c3_before_revoke = id(&p_c3_ada["touches"][0], "id").unwrap();
        assert_eq!(hold_at_committed(&db, now, w, t_c3_before_revoke).await, None);

        let revoked = grant_ok(
            &db,
            &d.owner,
            "grant_revoke",
            json!({"id": g_stand_v3["id"], "version": g_stand_v3["version"], "reason": "stop standing"}),
        )
        .await;
        assert_eq!(revoked["scope"], "standing");
        assert_eq!(revoked["status"], "revoked");
        assert_eq!(d.get(&p_c1_ada_again).await["approval"], "invalidated");
        assert_eq!(d.get(&p_c3_ada).await["approval"], "invalidated");
        assert_eq!(d.get(&owner_plan).await["approval"], "approved");
        // Final dispatch re-check after revocation blocks even an already-claimed touch.
        assert_eq!(
            hold_at_committed(&db, now, w, t_c3_before_revoke)
                .await
                .as_deref(),
            Some("grant revoked")
        );

        // 6. Switching an autonomous agent to send_mode='deny' invalidates BOTH standing and
        //    campaign grants and blocks final dispatch independently.
        let (aud_deny, camp_deny_1) = d.campaign(&[&cleo]).await;
        let camp_deny_2 = d
            .ask(
                "campaign_save",
                json!({"name": "Deny Wave 2", "audience_id": aud_deny["id"], "status": "active"}),
            )
            .await;
        let g_deny_camp = grant_ok(
            &db,
            &d.owner,
            "grant_save",
            json!({
                "agent_id": d.agent.id,
                "campaign_id": camp_deny_1["id"],
                "audience_version": aud_deny["version"],
                "sender_id": s["id"],
                "channel": "email",
                "scope": "campaign",
                "expires_at": expires,
                "max_touches": 2,
                "total_budget": 5
            }),
        )
        .await;
        let g_deny_stand = grant_ok(
            &db,
            &d.owner,
            "grant_save",
            json!({
                "agent_id": d.agent.id,
                "campaign_id": camp_deny_1["id"],
                "audience_version": aud_deny["version"],
                "sender_id": s["id"],
                "channel": "email",
                "scope": "standing",
                "expires_at": expires,
                "max_touches": 2,
                "total_budget": 5
            }),
        )
        .await;
        let p_deny_camp = d
            .ask(
                "plan_save",
                json!({
                    "campaign_id": camp_deny_1["id"],
                    "contact_id": cleo["id"],
                    "contact_version": cleo["version"],
                    "grant_id": g_deny_camp["id"],
                    "touches": [mail_at(&s, "Deny Camp", &due1)]
                }),
            )
            .await;
        let p_deny_stand = d
            .ask(
                "plan_save",
                json!({
                    "campaign_id": camp_deny_2["id"],
                    "contact_id": cleo["id"],
                    "contact_version": cleo["version"],
                    "grant_id": g_deny_stand["id"],
                    "touches": [mail_at(&s, "Deny Stand", &due1)]
                }),
            )
            .await;
        let t_deny_stand = id(&p_deny_stand["touches"][0], "id").unwrap();
        assert_eq!(hold_at_committed(&db, now, w, t_deny_stand).await, None);

        set_send_mode(&d, &d.agent, true, "deny").await;
        assert_eq!(d.get(&p_deny_camp).await["approval"], "invalidated");
        assert_eq!(d.get(&p_deny_stand).await["approval"], "invalidated");
        assert_eq!(
            hold_at_committed(&db, now, w, t_deny_stand).await.as_deref(),
            Some("approval invalidated")
        );
    })
    .await;
}

#[sqlx::test]
async fn standing_grants_never_relax_linkedin_or_live_unipile_gates(db: PgPool) {
    let d = Desk::new(&db).await;
    let w = d.owner.workspace_id;
    set_autonomy_mode(&d, &d.agent, true, "autonomous").await;

    let self_target = d
        .ask(
            "contact_create",
            json!({"name": "Self Target", "email": "self-target@example.invalid"}),
        )
        .await;
    let self_li = d
        .own(
            "contact_address_set",
            json!({
                "contact_id": self_target["id"],
                "version": self_target["version"],
                "channel": "linkedin",
                "address": "https://www.linkedin.com/in/fictional-self/"
            }),
        )
        .await;
    let self_v2 = json!({"id": self_target["id"], "version": self_li["version"]});
    let stranger = d
        .ask(
            "contact_create",
            json!({"name": "Stranger", "email": "stranger@example.invalid"}),
        )
        .await;

    let (audience, camp_1) = d.campaign(&[&self_v2, &stranger]).await;
    let camp_2 = d
        .ask(
            "campaign_save",
            json!({"name": "Wave 2 Live", "audience_id": audience["id"], "status": "active"}),
        )
        .await;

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
    let uni_mail_id = id(&uni_mail, "id").unwrap();
    sqlx::query(
        "INSERT INTO unipile_accounts(
             workspace_id, sender_id, provider_account_id, provider_type, status,
             provider_status, capabilities, last_synced_at
         ) VALUES($1, $2, 'acc_fictional_stand_mail', 'GOOGLE', 'ok', 'RUNNING', $3, now())",
    )
    .bind(w)
    .bind(uni_mail_id)
    .bind(json!({"verified_identity": "owner@example.invalid"}))
    .execute(&db)
    .await
    .unwrap();

    let uni_li = d
        .own(
            "sender_save",
            json!({
                "name": "Own LinkedIn",
                "channel": "linkedin",
                "address": "ACoFictionalOwnerStand01",
                "provider": "unipile",
                "credential_ref": "env:UNIPILE_LI_OWN",
                "enabled": false
            }),
        )
        .await;
    let uni_li_id = id(&uni_li, "id").unwrap();
    sqlx::query(
        "INSERT INTO unipile_accounts(
             workspace_id, sender_id, provider_account_id, provider_type, status,
             provider_status, capabilities, last_synced_at
         ) VALUES($1, $2, 'acc_fictional_stand_li', 'LINKEDIN', 'ok', 'RUNNING', $3, now())",
    )
    .bind(w)
    .bind(uni_li_id)
    .bind(json!({
        "provider_type": "LINKEDIN",
        "verified_identity": "ACoFictionalOwnerStand01",
        "premium_features": [],
        "inmail_supported": false
    }))
    .execute(&db)
    .await
    .unwrap();

    let policy = LivePolicy::parse(
        Some("1"),
        Some("enabled"),
        Some(
            &json!([
                {
                    "workspace_id": w,
                    "sender_id": uni_mail_id,
                    "channel": "email",
                    "recipient": "self-target@example.invalid"
                },
                {
                    "workspace_id": w,
                    "sender_id": uni_li_id,
                    "channel": "linkedin",
                    "recipient": "https://www.linkedin.com/in/fictional-self/"
                }
            ])
            .to_string(),
        ),
    )
    .unwrap();
    let allowlist = WorkspaceCredentialAllowlist::from_json(
        &json!({ w.to_string(): ["env:UNIPILE_OWN", "env:UNIPILE_LI_OWN"] }).to_string(),
    )
    .unwrap();
    let expires = future_rfc3339(48);
    let due = future_rfc3339(2);

    // Activate both verified live senders under live policy.
    with_test_policy(policy.clone(), async {
        with_test_allowlist(allowlist.clone(), async {
            assert_eq!(
                d.own(
                    "sender_save",
                    json!({"id": uni_mail_id, "version": 1, "enabled": true})
                )
                .await["enabled"],
                true
            );
            assert_eq!(
                d.own(
                    "sender_save",
                    json!({"id": uni_li_id, "version": 1, "enabled": true})
                )
                .await["enabled"],
                true
            );
        })
        .await;
    })
    .await;

    // Live policy OFF blocks standing Unipile grant creation even with autonomous mode + kill switch ON.
    with_autonomous_outreach(true, async {
        assert!(
            grant_refused(
                &db,
                &d.owner,
                "grant_save",
                json!({
                    "agent_id": d.agent.id,
                    "campaign_id": camp_1["id"],
                    "audience_version": audience["version"],
                    "sender_id": uni_mail_id,
                    "channel": "email",
                    "scope": "standing",
                    "expires_at": expires,
                    "max_touches": 2,
                    "total_budget": 4
                })
            )
            .await
            .contains("Live Unipile delivery is disabled")
        );
    })
    .await;

    // With live policy, allowlist, autonomous outreach, AND LinkedIn authorization ALL ON:
    let touch_c2_id = with_autonomous_outreach(true, async {
        with_test_policy(policy.clone(), async {
            with_test_allowlist(allowlist.clone(), async {
                with_test_linkedin_authorized(true, async {
                    // LinkedIn live delivery NEVER delegates under standing or campaign grants.
                    for scope in ["standing", "campaign"] {
                        assert!(
                            grant_refused(
                                &db,
                                &d.owner,
                                "grant_save",
                                json!({
                                    "agent_id": d.agent.id,
                                    "campaign_id": camp_1["id"],
                                    "audience_version": audience["version"],
                                    "sender_id": uni_li_id,
                                    "channel": "linkedin",
                                    "scope": scope,
                                    "expires_at": expires,
                                    "max_touches": 1,
                                    "total_budget": 2
                                })
                            )
                            .await
                            .contains("LinkedIn delivery requires an individual owner decision")
                        );
                    }

                    // Live Unipile email standing grant succeeds, but still enforces exact live::allowed on C2.
                    let standing_mail = grant_ok(
                        &db,
                        &d.owner,
                        "grant_save",
                        json!({
                            "agent_id": d.agent.id,
                            "campaign_id": camp_1["id"],
                            "audience_version": audience["version"],
                            "sender_id": uni_mail_id,
                            "channel": "email",
                            "scope": "standing",
                            "expires_at": expires,
                            "max_touches": 2,
                            "total_budget": 4
                        }),
                    )
                    .await;
                    assert_eq!(standing_mail["scope"], "standing");

                    // Stranger inside the same frozen audience is STILL blocked by live::allowed on C2.
                    assert!(
                        d.refused(
                            &d.agent,
                            "plan_save",
                            json!({
                                "campaign_id": camp_2["id"],
                                "contact_id": stranger["id"],
                                "contact_version": stranger["version"],
                                "grant_id": standing_mail["id"],
                                "touches": [mail_at(&uni_mail, "Blocked stranger C2", &due)]
                            })
                        )
                        .await
                        .contains("not authorized for live Unipile delivery")
                    );

                    // Explicitly allowlisted self-target succeeds on C2 under the standing grant.
                    let plan_c2 = d
                        .ask(
                            "plan_save",
                            json!({
                                "campaign_id": camp_2["id"],
                                "contact_id": self_v2["id"],
                                "contact_version": self_v2["version"],
                                "grant_id": standing_mail["id"],
                                "touches": [mail_at(&uni_mail, "Allowed self C2", &due)]
                            }),
                        )
                        .await;
                    assert_eq!(plan_c2["approval"], "approved");
                    id(&plan_c2["touches"][0], "id").unwrap()
                })
                .await
            })
            .await
        })
        .await
    })
    .await;

    // Final dispatch on C2 touch still requires BOTH live policy AND autonomous outreach flags.
    with_autonomous_outreach(true, async {
        assert_eq!(
            hold_committed(&db, w, touch_c2_id).await.as_deref(),
            Some("live delivery disabled")
        );
    })
    .await;
    with_test_policy(policy.clone(), async {
        assert_eq!(
            hold_committed(&db, w, touch_c2_id).await.as_deref(),
            Some("autonomous outreach disabled")
        );
    })
    .await;
    with_autonomous_outreach(true, async {
        with_test_policy(policy, async {
            assert_eq!(hold_committed(&db, w, touch_c2_id).await, None);
        })
        .await;
    })
    .await;
}
