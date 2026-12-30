//! Disposable PostgreSQL and unit tests for MCP event subscriptions (`src/subscriptions.rs`).
//! All organizations, workspaces, agents, contacts, and emails are fictional.

use super::*;
use std::time::Instant;

async fn make_org(db: &PgPool, name: &str, kind: &str, owner_email: Option<&str>) -> Uuid {
    sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO organizations(name, kind, owner_email) VALUES ($1, $2, $3) RETURNING id",
    )
    .bind(name)
    .bind(kind)
    .bind(owner_email)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn make_workspace(db: &PgPool, org_id: Option<Uuid>, name: &str) -> Uuid {
    sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO workspaces(name, organization_id) VALUES ($1, $2) RETURNING id",
    )
    .bind(name)
    .bind(org_id)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn make_member(
    db: &PgPool,
    workspace_id: Uuid,
    name: &str,
    email: &str,
    role: &str,
    enabled: bool,
) -> crate::Actor {
    let key_hash = Sha256::digest(Uuid::new_v4().as_bytes()).to_vec();
    let actor: crate::Actor = sqlx::query_as(
        r#"INSERT INTO actors(
               workspace_id, name, key_hash, human, enabled,
               can_write, can_publish, send_mode, autonomy_mode
           )
           VALUES ($1, $2, $3, true, $4, true, false, 'deny', 'review')
           RETURNING id, workspace_id, name, human, can_write, can_publish, send_mode, autonomy_mode"#,
    )
    .bind(workspace_id)
    .bind(name)
    .bind(key_hash)
    .bind(enabled)
    .fetch_one(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO workspace_members(workspace_id, actor_id, email, role) VALUES ($1, $2, $3, $4)",
    )
    .bind(workspace_id)
    .bind(actor.id)
    .bind(email.to_lowercase())
    .bind(role)
    .execute(db)
    .await
    .unwrap();
    actor
}

async fn make_agent(
    db: &PgPool,
    workspace_id: Uuid,
    name: &str,
    enabled: bool,
    can_write: bool,
) -> crate::Actor {
    let key_hash = Sha256::digest(Uuid::new_v4().as_bytes()).to_vec();
    sqlx::query_as(
        r#"INSERT INTO actors(
               workspace_id, name, key_hash, human, enabled,
               can_write, can_publish, send_mode, autonomy_mode
           )
           VALUES ($1, $2, $3, false, $4, $5, false, 'deny', 'review')
           RETURNING id, workspace_id, name, human, can_write, can_publish, send_mode, autonomy_mode"#,
    )
    .bind(workspace_id)
    .bind(name)
    .bind(key_hash)
    .bind(enabled)
    .bind(can_write)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn make_contact(db: &PgPool, workspace_id: Uuid, name: &str, email: &str) -> Uuid {
    sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO contacts(workspace_id, name, email) VALUES ($1, $2, $3) RETURNING id",
    )
    .bind(workspace_id)
    .bind(name)
    .bind(email)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn insert_event(
    db: &PgPool,
    workspace_id: Uuid,
    actor_id: Uuid,
    contact_id: Option<Uuid>,
    kind: &str,
    detail: Value,
) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "INSERT INTO events(workspace_id, actor_id, contact_id, kind, detail) \
         VALUES ($1, $2, $3, $4, $5) RETURNING id",
    )
    .bind(workspace_id)
    .bind(actor_id)
    .bind(contact_id)
    .bind(kind)
    .bind(detail)
    .fetch_one(db)
    .await
    .unwrap()
}

fn assert_strict_schema_no_webhooks(schema: &serde_json::Map<String, Value>) {
    assert_eq!(schema.get("type"), Some(&json!("object")));
    assert_eq!(schema.get("additionalProperties"), Some(&json!(false)));
    let props = schema
        .get("properties")
        .and_then(Value::as_object)
        .expect("object schema must define properties");
    for (key, value) in props {
        let lower = key.to_ascii_lowercase();
        assert!(
            !lower.contains("webhook")
                && !lower.contains("callback")
                && !lower.contains("url")
                && !lower.contains("endpoint"),
            "unexpected webhook/URL field in schema: {key}"
        );
        assert_ne!(key, "workspace_id", "router injects workspace_id");
        if let Some(obj) = value.as_object()
            && obj.get("type") == Some(&json!("object"))
        {
            assert_strict_schema_no_webhooks(obj);
        }
    }
}

fn assert_rls_denied(err: sqlx::Error, needle: &str) {
    let db_err = err
        .as_database_error()
        .expect("expected PostgreSQL database error");
    assert_eq!(
        db_err.code().as_deref(),
        Some("42501"),
        "unexpected SQLSTATE: {db_err}"
    );
    assert!(
        db_err.message().contains(needle),
        "expected '{needle}' in error message: {db_err}"
    );
}

#[test]
fn tools_expose_strict_schemas_without_webhook_urls() {
    let list = tools();
    let names: Vec<&str> = list.iter().map(|t| &*t.name).collect();
    assert_eq!(
        names,
        vec![
            "event_subscription_create",
            "event_subscription_list",
            "event_subscription_unsubscribe",
            "event_subscription_pull",
            "event_subscription_ack",
        ]
    );
    for tool in &list {
        assert_strict_schema_no_webhooks(&tool.input_schema);
    }
}

#[test]
fn filter_validation_enforces_strict_fields_and_tokens() {
    let valid_contact = Uuid::new_v4();
    let parsed = parse_filter(&json!({
        "filter": {
            "kinds": ["message.inbound", "email.delivery_delayed"],
            "kind_prefixes": ["delivery.", "plan."],
            "contact_id": valid_contact,
            "exclude_self": true
        }
    }))
    .unwrap();
    assert_eq!(
        parsed.kinds,
        vec!["message.inbound", "email.delivery_delayed"]
    );
    assert_eq!(parsed.kind_prefixes, vec!["delivery.", "plan."]);
    assert_eq!(parsed.contact_id, Some(valid_contact));
    assert!(parsed.exclude_self);

    // Reject webhook/URL/unknown fields, wildcards, uppercase, duplicates, and nil UUIDs.
    for bad in [
        json!({"filter": {"webhook_url": "https://example.invalid/hook"}}),
        json!({"filter": {"callback_url": "https://example.invalid/cb"}}),
        json!({"filter": {"url": "https://example.invalid"}}),
        json!({"filter": {"kinds": ["message.*"]}}),
        json!({"filter": {"kinds": ["Message.Inbound"]}}),
        json!({"filter": {"kinds": ["message.inbound", "message.inbound"]}}),
        json!({"filter": {"kind_prefixes": ["https://example.invalid"]}}),
        json!({"filter": {"contact_id": Uuid::nil()}}),
        json!({"filter": "not-an-object"}),
    ] {
        assert!(parse_filter(&bad).is_err(), "expected rejection for {bad}");
    }
}

#[sqlx::test]
async fn lifecycle_create_list_unsubscribe_idempotency_and_limits(db: PgPool) {
    let ws = make_workspace(&db, None, "Acme Workspace").await;
    // Read-only agent with send_mode='deny' can still subscribe to workspace events.
    let agent = make_agent(&db, ws, "Watcher", true, false).await;

    // Unknown tool, non-object args, webhook URLs, and out-of-range bounds fail closed.
    assert!(run(&db, &agent, "unknown_tool", json!({})).await.is_err());
    assert!(
        run(&db, &agent, "event_subscription_list", json!("bad"))
            .await
            .is_err()
    );
    assert!(
        run(
            &db,
            &agent,
            "event_subscription_create",
            json!({"request_id": "bad-hook", "webhook_url": "https://example.invalid/hook"})
        )
        .await
        .is_err()
    );

    // Create with explicit name and request_id; exact retry returns identical subscription.
    let create_args = json!({
        "request_id": "sub-req-1",
        "name": "inbound-watch",
        "after": 0,
        "filter": {"kinds": ["message.inbound"]}
    });
    let created = run(
        &db,
        &agent,
        "event_subscription_create",
        create_args.clone(),
    )
    .await
    .unwrap();
    let sub_id: Uuid = created["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(created["name"], "inbound-watch");
    assert_eq!(created["ack_cursor"], 0);
    assert_eq!(created["delivered_cursor"], 0);
    assert_eq!(created["active"], true);

    let replayed = run(&db, &agent, "event_subscription_create", create_args)
        .await
        .unwrap();
    assert_eq!(replayed, created);

    // Reusing request_id with different intent fails closed.
    let conflict = run(
        &db,
        &agent,
        "event_subscription_create",
        json!({
            "request_id": "sub-req-1",
            "name": "different-name",
            "after": 0
        }),
    )
    .await
    .unwrap_err();
    assert!(conflict.to_string().contains("different intent"));

    // Duplicate active name with a new request_id is refused.
    assert!(
        run(
            &db,
            &agent,
            "event_subscription_create",
            json!({"request_id": "sub-req-dup", "name": "inbound-watch"})
        )
        .await
        .is_err()
    );

    // Out-of-bounds wait_ms and limit fail closed.
    assert!(
        run(
            &db,
            &agent,
            "event_subscription_pull",
            json!({"subscription_id": sub_id, "wait_ms": -1})
        )
        .await
        .is_err()
    );
    assert!(
        run(
            &db,
            &agent,
            "event_subscription_pull",
            json!({"subscription_id": sub_id, "wait_ms": 30_001})
        )
        .await
        .is_err()
    );
    assert!(
        run(
            &db,
            &agent,
            "event_subscription_pull",
            json!({"subscription_id": sub_id, "limit": 0})
        )
        .await
        .is_err()
    );
    assert!(
        run(
            &db,
            &agent,
            "event_subscription_pull",
            json!({"subscription_id": sub_id, "limit": 101})
        )
        .await
        .is_err()
    );

    // Fill up to the per-agent active cap (25 total) and verify replay at cap + pagination.
    let mut last_req = String::new();
    for i in 2..=25 {
        last_req = format!("sub-req-{i}");
        run(
            &db,
            &agent,
            "event_subscription_create",
            json!({"request_id": &last_req, "after": 0}),
        )
        .await
        .unwrap();
    }
    // Replay of the 25th request still succeeds at the cap.
    let replay_at_cap = run(
        &db,
        &agent,
        "event_subscription_create",
        json!({"request_id": &last_req, "after": 0}),
    )
    .await
    .unwrap();
    assert_eq!(replay_at_cap["active"], true);

    // A 26th active subscription is refused.
    assert!(
        run(
            &db,
            &agent,
            "event_subscription_create",
            json!({"request_id": "sub-req-26", "after": 0})
        )
        .await
        .is_err()
    );

    // Keyset pagination across all 25 active subscriptions.
    let page1 = run(&db, &agent, "event_subscription_list", json!({"limit": 10}))
        .await
        .unwrap();
    assert_eq!(page1["subscriptions"].as_array().unwrap().len(), 10);
    let page2 = run(
        &db,
        &agent,
        "event_subscription_list",
        json!({"limit": 10, "after_id": page1["after_id"]}),
    )
    .await
    .unwrap();
    assert_eq!(page2["subscriptions"].as_array().unwrap().len(), 10);
    let page3 = run(
        &db,
        &agent,
        "event_subscription_list",
        json!({"limit": 10, "after_id": page2["after_id"]}),
    )
    .await
    .unwrap();
    assert_eq!(page3["subscriptions"].as_array().unwrap().len(), 5);

    // Unsubscribe is idempotent, frees both the active slot and the name, and blocks pull/ack.
    let unsub1 = run(
        &db,
        &agent,
        "event_subscription_unsubscribe",
        json!({"subscription_id": sub_id}),
    )
    .await
    .unwrap();
    assert_eq!(unsub1["active"], false);
    assert_eq!(unsub1["unsubscribed"], true);
    assert_eq!(unsub1["already_unsubscribed"], false);

    let unsub2 = run(
        &db,
        &agent,
        "event_subscription_unsubscribe",
        json!({"subscription_id": sub_id}),
    )
    .await
    .unwrap();
    assert_eq!(unsub2["already_unsubscribed"], true);
    assert_eq!(unsub2["revoked_at"], unsub1["revoked_at"]);

    assert!(
        run(
            &db,
            &agent,
            "event_subscription_pull",
            json!({"subscription_id": sub_id})
        )
        .await
        .is_err()
    );
    assert!(
        run(
            &db,
            &agent,
            "event_subscription_ack",
            json!({"subscription_id": sub_id, "cursor": 0})
        )
        .await
        .is_err()
    );

    // Active list hides unsubscribed; include_unsubscribed reveals it.
    let active_only = run(&db, &agent, "event_subscription_list", json!({"limit": 50}))
        .await
        .unwrap();
    assert_eq!(active_only["subscriptions"].as_array().unwrap().len(), 24);
    let with_revoked = run(
        &db,
        &agent,
        "event_subscription_list",
        json!({"include_unsubscribed": true, "limit": 50}),
    )
    .await
    .unwrap();
    assert_eq!(with_revoked["subscriptions"].as_array().unwrap().len(), 25);

    // Name and active slot can now be reused.
    let recreated = run(
        &db,
        &agent,
        "event_subscription_create",
        json!({"request_id": "sub-req-recreate", "name": "inbound-watch"}),
    )
    .await
    .unwrap();
    assert_ne!(recreated["id"], created["id"]);
    assert_eq!(recreated["name"], "inbound-watch");
}

#[sqlx::test]
async fn filters_pull_ack_retry_safety_and_no_skipped_events(db: PgPool) {
    let ws = make_workspace(&db, None, "Filter Workspace").await;
    let agent = make_agent(&db, ws, "TriageBot", true, false).await;
    let other = make_agent(&db, ws, "WriterBot", true, true).await;
    let alice = make_contact(&db, ws, "Alice", "alice@example.invalid").await;
    let bob = make_contact(&db, ws, "Bob", "bob@example.invalid").await;

    // Seed a historical event before creating a head-anchored subscription.
    let e0 = insert_event(
        &db,
        ws,
        other.id,
        Some(alice),
        "message.inbound",
        json!({"body": "earlier"}),
    )
    .await;

    // Default (no `after`) starts at workspace head (`e0`).
    let head_sub = run(
        &db,
        &agent,
        "event_subscription_create",
        json!({"request_id": "head-sub"}),
    )
    .await
    .unwrap();
    let head_id: Uuid = head_sub["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(head_sub["ack_cursor"], e0);
    assert_eq!(head_sub["delivered_cursor"], e0);
    let head_empty = run(
        &db,
        &agent,
        "event_subscription_pull",
        json!({"subscription_id": head_id}),
    )
    .await
    .unwrap();
    assert_eq!(head_empty["events"].as_array().unwrap().len(), 0);
    assert_eq!(head_empty["timed_out"], false);

    // Filtered subscription starting from after=0 with combined kinds, kind_prefixes (with `_`),
    // contact_id, and exclude_self=true.
    let filtered = run(
        &db,
        &agent,
        "event_subscription_create",
        json!({
            "request_id": "filtered-sub",
            "after": 0,
            "filter": {
                "kinds": ["contact.opted_out"],
                "kind_prefixes": ["email.delivery_"],
                "contact_id": alice,
                "exclude_self": true
            }
        }),
    )
    .await
    .unwrap();
    let filtered_id: Uuid = filtered["id"].as_str().unwrap().parse().unwrap();

    let e1 = insert_event(
        &db,
        ws,
        other.id,
        Some(alice),
        "email.delivery_delayed",
        json!({"n": 1}),
    )
    .await;
    // Underscore must be literal, not a LIKE wildcard.
    let _non_match_underscore = insert_event(
        &db,
        ws,
        other.id,
        Some(alice),
        "email.deliveryXdelayed",
        json!({"n": 2}),
    )
    .await;
    // Wrong contact.
    let _non_match_contact = insert_event(
        &db,
        ws,
        other.id,
        Some(bob),
        "contact.opted_out",
        json!({"n": 3}),
    )
    .await;
    // Self-authored event excluded by exclude_self=true.
    let _non_match_self = insert_event(
        &db,
        ws,
        agent.id,
        Some(alice),
        "contact.opted_out",
        json!({"n": 4}),
    )
    .await;
    let e2 = insert_event(
        &db,
        ws,
        other.id,
        Some(alice),
        "contact.opted_out",
        json!({"n": 5}),
    )
    .await;
    let e3 = insert_event(
        &db,
        ws,
        other.id,
        Some(alice),
        "email.delivery_failed",
        json!({"n": 6}),
    )
    .await;

    // Pull page of 2 -> [e1, e2], has_more=true, ack_cursor remains 0.
    let pull1 = run(
        &db,
        &agent,
        "event_subscription_pull",
        json!({"subscription_id": filtered_id, "limit": 2}),
    )
    .await
    .unwrap();
    let ids1: Vec<i64> = pull1["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids1, vec![e1, e2]);
    assert_eq!(pull1["has_more"], true);
    assert_eq!(pull1["ack_cursor"], 0);
    assert_eq!(pull1["delivered_cursor"], e2);
    assert_eq!(pull1["next_cursor"], e2);

    // Retry pull before ack -> exact same events redelivered, nothing skipped.
    let retry_pull = run(
        &db,
        &agent,
        "event_subscription_pull",
        json!({"subscription_id": filtered_id, "limit": 2}),
    )
    .await
    .unwrap();
    assert_eq!(retry_pull["events"], pull1["events"]);

    // Attempting to ack undelivered e3 is refused so events cannot be skipped.
    let bad_ack = run(
        &db,
        &agent,
        "event_subscription_ack",
        json!({"subscription_id": filtered_id, "cursor": e3}),
    )
    .await
    .unwrap_err();
    assert!(bad_ack.to_string().contains("exceeds delivered"));

    // Partial ack of e1 advances cursor only to e1.
    let ack1 = run(
        &db,
        &agent,
        "event_subscription_ack",
        json!({"subscription_id": filtered_id, "cursor": e1}),
    )
    .await
    .unwrap();
    assert_eq!(ack1["ack_cursor"], e1);
    assert_eq!(ack1["advanced"], true);

    // Next pull delivers [e2, e3] without skipping e2.
    let pull2 = run(
        &db,
        &agent,
        "event_subscription_pull",
        json!({"subscription_id": filtered_id, "limit": 10}),
    )
    .await
    .unwrap();
    let ids2: Vec<i64> = pull2["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids2, vec![e2, e3]);
    assert_eq!(pull2["has_more"], false);
    assert_eq!(pull2["ack_cursor"], e1);
    assert_eq!(pull2["delivered_cursor"], e3);

    // Ack through e3, then verify duplicate and stale retries are idempotent and never regress.
    let ack2 = run(
        &db,
        &agent,
        "event_subscription_ack",
        json!({"subscription_id": filtered_id, "cursor": e3}),
    )
    .await
    .unwrap();
    assert_eq!(ack2["ack_cursor"], e3);
    assert_eq!(ack2["advanced"], true);

    let ack_dup = run(
        &db,
        &agent,
        "event_subscription_ack",
        json!({"subscription_id": filtered_id, "cursor": e3}),
    )
    .await
    .unwrap();
    assert_eq!(ack_dup["ack_cursor"], e3);
    assert_eq!(ack_dup["advanced"], false);

    let ack_stale = run(
        &db,
        &agent,
        "event_subscription_ack",
        json!({"subscription_id": filtered_id, "cursor": e1}),
    )
    .await
    .unwrap();
    assert_eq!(ack_stale["ack_cursor"], e3);
    assert_eq!(ack_stale["advanced"], false);

    // Pulling again now returns empty.
    let done = run(
        &db,
        &agent,
        "event_subscription_pull",
        json!({"subscription_id": filtered_id}),
    )
    .await
    .unwrap();
    assert!(done["events"].as_array().unwrap().is_empty());
    assert_eq!(done["ack_cursor"], e3);
    assert_eq!(done["next_cursor"], e3);
}

#[sqlx::test]
async fn long_poll_wakes_on_matching_event_ignores_non_matching_and_holds_no_tx(db: PgPool) {
    let ws = make_workspace(&db, None, "LongPoll Workspace").await;
    let agent = make_agent(&db, ws, "Poller", true, false).await;
    let writer = make_agent(&db, ws, "Writer", true, true).await;

    let created = run(
        &db,
        &agent,
        "event_subscription_create",
        json!({
            "request_id": "lp-1",
            "filter": {"kinds": ["message.inbound"]}
        }),
    )
    .await
    .unwrap();
    let sub_id: Uuid = created["id"].as_str().unwrap().parse().unwrap();

    // Bounded timeout returns cleanly when no matching event arrives.
    let t0 = Instant::now();
    let timed = run(
        &db,
        &agent,
        "event_subscription_pull",
        json!({"subscription_id": sub_id, "wait_ms": 150}),
    )
    .await
    .unwrap();
    assert!(t0.elapsed() >= Duration::from_millis(120));
    assert!(t0.elapsed() < Duration::from_secs(2));
    assert!(timed["events"].as_array().unwrap().is_empty());
    assert_eq!(timed["timed_out"], true);

    // Start a 5s long poll and verify:
    // 1. No DB transaction is held while waiting (`idle in transaction` == 0).
    // 2. Non-matching events do not cause an early empty return.
    // 3. Matching event wakes the long poll promptly via PG NOTIFY.
    let db_wait = db.clone();
    let agent_wait = agent.clone();
    let started = Instant::now();
    let poller = tokio::spawn(async move {
        run(
            &db_wait,
            &agent_wait,
            "event_subscription_pull",
            json!({"subscription_id": sub_id, "wait_ms": 5000}),
        )
        .await
    });

    tokio::time::sleep(Duration::from_millis(100)).await;
    let idle_in_tx: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_stat_activity \
         WHERE datname = current_database() AND state = 'idle in transaction'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(
        idle_in_tx, 0,
        "long poll must never hold an open DB transaction"
    );

    // Non-matching event should not end the wait.
    insert_event(&db, ws, writer.id, None, "contact.created", json!({"n": 1})).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !poller.is_finished(),
        "non-matching event must not cause early return"
    );

    // Matching event wakes the waiter well before the 5s timeout.
    let expected_id = insert_event(
        &db,
        ws,
        writer.id,
        None,
        "message.inbound",
        json!({"body": "hello"}),
    )
    .await;
    let woke = poller.await.unwrap().unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "long poll took too long to wake: {elapsed:?}"
    );
    assert_eq!(woke["timed_out"], false);
    let events = woke["events"].as_array().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["id"], expected_id);
    assert_eq!(events[0]["kind"], "message.inbound");
}

#[sqlx::test]
async fn stops_on_disabled_agent_unsubscribed_and_revoked_agency_link(db: PgPool) {
    let org = make_org(&db, "Agency Org", "agency", Some("owner@agency.invalid")).await;
    let hq = make_workspace(&db, Some(org), "Agency HQ").await;
    let alpha = make_workspace(&db, Some(org), "Client Alpha").await;

    let owner_hq = make_member(&db, hq, "Owner", "owner@agency.invalid", "owner", true).await;
    let _owner_alpha =
        make_member(&db, alpha, "Owner", "owner@agency.invalid", "owner", true).await;

    // Humans and system actors are refused on all subscription tools.
    assert!(
        run(&db, &owner_hq, "event_subscription_list", json!({}))
            .await
            .is_err()
    );
    let sys_actor = make_agent(&db, hq, "System Worker", true, true).await;
    sqlx::query("INSERT INTO system_actors(workspace_id, actor_id) VALUES ($1, $2)")
        .bind(hq)
        .bind(sys_actor.id)
        .execute(&db)
        .await
        .unwrap();
    assert!(
        run(&db, &sys_actor, "event_subscription_list", json!({}))
            .await
            .is_err()
    );

    // 1. Disabling an agent wakes and stops its in-flight long poll promptly.
    let agent_a = make_agent(&db, hq, "Agent A", true, false).await;
    let sub_a: Uuid = run(
        &db,
        &agent_a,
        "event_subscription_create",
        json!({"request_id": "stop-a"}),
    )
    .await
    .unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let db_a = db.clone();
    let actor_a = agent_a.clone();
    let t_disable = Instant::now();
    let poll_a = tokio::spawn(async move {
        run(
            &db_a,
            &actor_a,
            "event_subscription_pull",
            json!({"subscription_id": sub_a, "wait_ms": 5000}),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    sqlx::query("UPDATE actors SET enabled = false WHERE workspace_id = $1 AND id = $2")
        .bind(hq)
        .bind(agent_a.id)
        .execute(&db)
        .await
        .unwrap();
    assert!(poll_a.await.unwrap().is_err());
    assert!(t_disable.elapsed() < Duration::from_secs(2));
    assert!(
        run(&db, &agent_a, "event_subscription_list", json!({}))
            .await
            .is_err()
    );

    // 2. Concurrent unsubscribe stops an in-flight long poll promptly.
    let agent_b = make_agent(&db, hq, "Agent B", true, false).await;
    let sub_b: Uuid = run(
        &db,
        &agent_b,
        "event_subscription_create",
        json!({"request_id": "stop-b"}),
    )
    .await
    .unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let db_b = db.clone();
    let actor_b = agent_b.clone();
    let t_unsub = Instant::now();
    let poll_b = tokio::spawn(async move {
        run(
            &db_b,
            &actor_b,
            "event_subscription_pull",
            json!({"subscription_id": sub_b, "wait_ms": 5000}),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    run(
        &db,
        &agent_b,
        "event_subscription_unsubscribe",
        json!({"subscription_id": sub_b}),
    )
    .await
    .unwrap();
    assert!(poll_b.await.unwrap().is_err());
    assert!(t_unsub.elapsed() < Duration::from_secs(2));

    // 3. Revoking an agency agent link stops an in-flight long poll in the linked target workspace.
    let agency_agent_1 = make_agent(&db, hq, "AgencyBot 1", true, false).await;
    crate::agency_agents::manage(
        &db,
        &owner_hq,
        "agent_link",
        &json!({"agent_id": agency_agent_1.id, "workspace_id": alpha}),
    )
    .await
    .unwrap();
    let target_1 = crate::agency_agents::resolve(&db, &agency_agent_1, alpha)
        .await
        .unwrap();
    let target_sub_1: Uuid = run(
        &db,
        &target_1,
        "event_subscription_create",
        json!({"request_id": "agency-sub-1"}),
    )
    .await
    .unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let db_l1 = db.clone();
    let actor_l1 = target_1.clone();
    let t_unlink = Instant::now();
    let poll_l1 = tokio::spawn(async move {
        run(
            &db_l1,
            &actor_l1,
            "event_subscription_pull",
            json!({"subscription_id": target_sub_1, "wait_ms": 5000}),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    crate::agency_agents::manage(
        &db,
        &owner_hq,
        "agent_unlink",
        &json!({"agent_id": agency_agent_1.id, "workspace_id": alpha}),
    )
    .await
    .unwrap();
    assert!(poll_l1.await.unwrap().is_err());
    assert!(t_unlink.elapsed() < Duration::from_secs(2));
    assert!(
        run(&db, &target_1, "event_subscription_list", json!({}))
            .await
            .is_err()
    );

    // 4. Disabling the source agent in Agency HQ also stops its linked target actor in Client Alpha.
    let agency_agent_2 = make_agent(&db, hq, "AgencyBot 2", true, false).await;
    crate::agency_agents::manage(
        &db,
        &owner_hq,
        "agent_link",
        &json!({"agent_id": agency_agent_2.id, "workspace_id": alpha}),
    )
    .await
    .unwrap();
    let target_2 = crate::agency_agents::resolve(&db, &agency_agent_2, alpha)
        .await
        .unwrap();
    let target_sub_2: Uuid = run(
        &db,
        &target_2,
        "event_subscription_create",
        json!({"request_id": "agency-sub-2"}),
    )
    .await
    .unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let db_l2 = db.clone();
    let actor_l2 = target_2.clone();
    let t_src_disable = Instant::now();
    let poll_l2 = tokio::spawn(async move {
        run(
            &db_l2,
            &actor_l2,
            "event_subscription_pull",
            json!({"subscription_id": target_sub_2, "wait_ms": 5000}),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    sqlx::query("UPDATE actors SET enabled = false WHERE workspace_id = $1 AND id = $2")
        .bind(hq)
        .bind(agency_agent_2.id)
        .execute(&db)
        .await
        .unwrap();
    assert!(poll_l2.await.unwrap().is_err());
    assert!(t_src_disable.elapsed() < Duration::from_secs(2));
}

#[sqlx::test]
async fn enforces_tenant_isolation_per_agent_scope_rls_and_fenced_ordering(db: PgPool) {
    let ws_a = make_workspace(&db, None, "Tenant A").await;
    let ws_b = make_workspace(&db, None, "Tenant B").await;

    let agent_a1 = make_agent(&db, ws_a, "Agent A1", true, false).await;
    let agent_a2 = make_agent(&db, ws_a, "Agent A2", true, false).await;
    let agent_b = make_agent(&db, ws_b, "Agent B", true, false).await;

    let contact_b = make_contact(&db, ws_b, "Bob B", "bob@b.invalid").await;

    // Cross-workspace contact_id filter is refused.
    assert!(
        run(
            &db,
            &agent_a1,
            "event_subscription_create",
            json!({"request_id": "cross-contact", "filter": {"contact_id": contact_b}})
        )
        .await
        .is_err()
    );

    let sub_a1: Uuid = run(
        &db,
        &agent_a1,
        "event_subscription_create",
        json!({"request_id": "sub-a1", "after": 0}),
    )
    .await
    .unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let sub_b: Uuid = run(
        &db,
        &agent_b,
        "event_subscription_create",
        json!({"request_id": "sub-b", "after": 0}),
    )
    .await
    .unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // Events in Workspace B never appear in Workspace A's subscription.
    let ev_b = insert_event(
        &db,
        ws_b,
        agent_b.id,
        Some(contact_b),
        "message.inbound",
        json!({"ws": "b"}),
    )
    .await;
    let ev_a = insert_event(
        &db,
        ws_a,
        agent_a2.id,
        None,
        "message.inbound",
        json!({"ws": "a"}),
    )
    .await;

    let pulled_a = run(
        &db,
        &agent_a1,
        "event_subscription_pull",
        json!({"subscription_id": sub_a1}),
    )
    .await
    .unwrap();
    let a_ids: Vec<i64> = pulled_a["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_i64().unwrap())
        .collect();
    assert_eq!(a_ids, vec![ev_a]);

    let pulled_b = run(
        &db,
        &agent_b,
        "event_subscription_pull",
        json!({"subscription_id": sub_b}),
    )
    .await
    .unwrap();
    let b_ids: Vec<i64> = pulled_b["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_i64().unwrap())
        .collect();
    assert_eq!(b_ids, vec![ev_b]);

    // Same-workspace Agent A2 and cross-workspace Agent B cannot access Agent A1's subscription.
    for other_actor in [&agent_a2, &agent_b] {
        let listed = run(&db, other_actor, "event_subscription_list", json!({}))
            .await
            .unwrap();
        assert!(
            listed["subscriptions"]
                .as_array()
                .unwrap()
                .iter()
                .all(|s| s["id"] != json!(sub_a1))
        );
        assert!(
            run(
                &db,
                other_actor,
                "event_subscription_pull",
                json!({"subscription_id": sub_a1})
            )
            .await
            .is_err()
        );
        assert!(
            run(
                &db,
                other_actor,
                "event_subscription_ack",
                json!({"subscription_id": sub_a1, "cursor": ev_a})
            )
            .await
            .is_err()
        );
        assert!(
            run(
                &db,
                other_actor,
                "event_subscription_unsubscribe",
                json!({"subscription_id": sub_a1})
            )
            .await
            .is_err()
        );
    }

    // Direct PostgreSQL RLS and minimal-grant verification via tenant_scope::enter.
    let (rls_enabled, rls_forced): (bool, bool) = sqlx::query_as(
        "SELECT relrowsecurity, relforcerowsecurity \
         FROM pg_class WHERE oid = 'event_subscriptions'::regclass",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(rls_enabled);
    assert!(!rls_forced);

    let mut tx = db.begin().await.unwrap();
    crate::tenant_scope::enter(&mut tx, ws_a).await.unwrap();
    let visible: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM event_subscriptions")
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    assert_eq!(visible, vec![sub_a1]);
    let insert_cross =
        sqlx::query("INSERT INTO event_subscriptions(workspace_id, actor_id) VALUES ($1, $2)")
            .bind(ws_b)
            .bind(agent_b.id)
            .execute(&mut *tx)
            .await
            .unwrap_err();
    assert_rls_denied(insert_cross, "row-level security");
    tx.rollback().await.unwrap();

    let mut tx = db.begin().await.unwrap();
    crate::tenant_scope::enter(&mut tx, ws_a).await.unwrap();
    let delete_denied = sqlx::query("DELETE FROM event_subscriptions")
        .execute(&mut *tx)
        .await
        .unwrap_err();
    assert_rls_denied(delete_denied, "permission denied");
    tx.rollback().await.unwrap();

    // Fenced concurrent writer: pull waits for an in-flight fenced commit so no event is skipped.
    run(
        &db,
        &agent_a1,
        "event_subscription_ack",
        json!({"subscription_id": sub_a1, "cursor": ev_a}),
    )
    .await
    .unwrap();

    let mut writer_tx = db.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::uuid::text, 17))")
        .bind(ws_a)
        .execute(&mut *writer_tx)
        .await
        .unwrap();
    let slow_id: i64 = sqlx::query_scalar(
        "INSERT INTO events(workspace_id, actor_id, kind, detail) \
         VALUES ($1, $2, 'contact.updated', '{\"slow\":true}'::jsonb) RETURNING id",
    )
    .bind(ws_a)
    .bind(agent_a2.id)
    .fetch_one(&mut *writer_tx)
    .await
    .unwrap();

    let db_pull = db.clone();
    let actor_pull = agent_a1.clone();
    let pull_task = tokio::spawn(async move {
        run(
            &db_pull,
            &actor_pull,
            "event_subscription_pull",
            json!({"subscription_id": sub_a1, "wait_ms": 0}),
        )
        .await
    });

    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        !pull_task.is_finished(),
        "pull must wait on the shared workspace fence for in-flight fenced writers"
    );
    writer_tx.commit().await.unwrap();

    let fenced_pull = pull_task.await.unwrap().unwrap();
    let fenced_ids: Vec<i64> = fenced_pull["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_i64().unwrap())
        .collect();
    assert_eq!(fenced_ids, vec![slow_id]);
}

#[sqlx::test]
async fn pull_releases_workspace_fence_before_scanning_and_updating(db: PgPool) {
    let ws = make_workspace(&db, None, "Concurrent Write Workspace").await;
    // Read-only agent with no CRM write privilege manages its own personal subscription.
    let agent = make_agent(&db, ws, "WatcherBot", true, false).await;
    let writer = make_agent(&db, ws, "WriterBot", true, true).await;

    let nm1 = insert_event(&db, ws, writer.id, None, "contact.updated", json!({"n": 1})).await;
    let m1 = insert_event(&db, ws, writer.id, None, "message.inbound", json!({"n": 2})).await;

    let created = run(
        &db,
        &agent,
        "event_subscription_create",
        json!({
            "request_id": "concurrent-write-sub",
            "after": 0,
            "filter": {"kinds": ["message.inbound"]}
        }),
    )
    .await
    .unwrap();
    let sub_id: Uuid = created["id"].as_str().unwrap().parse().unwrap();

    // 1. Direct proof that bounded event scanning runs without acquiring the workspace fence:
    //    capture `(sub, head)`, then hold the exclusive CRM write lock on another connection and
    //    verify `scan_event_window` completes immediately without blocking.
    let (sub_snapshot, head) = load_pull_snapshot(&db, &agent, sub_id).await.unwrap();
    assert_eq!(head, m1);

    let mut exclusive_writer = db.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::uuid::text, 17))")
        .bind(ws)
        .execute(&mut *exclusive_writer)
        .await
        .unwrap();

    let scan = tokio::time::timeout(
        Duration::from_secs(2),
        scan_event_window(
            &db,
            &agent,
            &sub_snapshot,
            sub_snapshot.scanned_cursor,
            head,
            SCAN_WINDOW_EVENTS,
            10,
        ),
    )
    .await
    .expect("event scan must not stall on an exclusive workspace write lock")
    .unwrap();
    assert_eq!(scan.events.len(), 1);
    assert_eq!(scan.events[0].id, m1);
    assert_eq!(scan.last_id_before_first_match, Some(nm1));
    assert!(scan.reached_head);

    exclusive_writer.rollback().await.unwrap();

    // 2. End-to-end proof via `event_subscription_pull`: pause the pull at its post-scan cursor
    //    update by holding a row lock on `event_subscriptions` (NOT the workspace fence), then
    //    verify an exclusive CRM writer acquires the workspace fence and commits immediately.
    let mut sub_row_lock = db.begin().await.unwrap();
    let locker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *sub_row_lock)
        .await
        .unwrap();
    let locked_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM event_subscriptions \
         WHERE workspace_id = $1 AND actor_id = $2 AND id = $3 \
         FOR UPDATE",
    )
    .bind(ws)
    .bind(agent.id)
    .bind(sub_id)
    .fetch_one(&mut *sub_row_lock)
    .await
    .unwrap();
    assert_eq!(locked_id, sub_id);

    let db_pull = db.clone();
    let agent_pull = agent.clone();
    let pull_task = tokio::spawn(async move {
        run(
            &db_pull,
            &agent_pull,
            "event_subscription_pull",
            json!({"subscription_id": sub_id, "wait_ms": 0}),
        )
        .await
    });

    // Wait until `pull_task` has released the workspace fence, scanned events, and reached the
    // `event_subscriptions` UPDATE blocked on `sub_row_lock`.
    let wait_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let blocked: bool = sqlx::query_scalar(
            "SELECT EXISTS(\
                SELECT 1 FROM pg_stat_activity \
                WHERE datname = current_database() \
                  AND $1 = ANY(pg_blocking_pids(pid))\
            )",
        )
        .bind(locker_pid)
        .fetch_one(&db)
        .await
        .unwrap();
        if blocked {
            break;
        }
        assert!(
            Instant::now() < wait_deadline,
            "pull_task never reached the subscription update lock"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!pull_task.is_finished());

    // While `pull_task` is mid-pull, a CRM write must acquire the exclusive workspace lock
    // immediately without being stalled by the subscription pull.
    let mut crm_tx = db.begin().await.unwrap();
    let got_exclusive_lock: bool = sqlx::query_scalar(
        "SELECT pg_try_advisory_xact_lock(hashtextextended($1::uuid::text, 17))",
    )
    .bind(ws)
    .fetch_one(&mut *crm_tx)
    .await
    .unwrap();
    assert!(
        got_exclusive_lock,
        "subscription pull must not hold the shared workspace fence during event scan or cursor update"
    );
    let m2: i64 = sqlx::query_scalar(
        "INSERT INTO events(workspace_id, actor_id, kind, detail) \
         VALUES ($1, $2, 'message.inbound', '{\"n\":3}'::jsonb) RETURNING id",
    )
    .bind(ws)
    .bind(writer.id)
    .fetch_one(&mut *crm_tx)
    .await
    .unwrap();
    crm_tx.commit().await.unwrap();

    // Release the row lock so `pull_task` finishes cleanly with its bounded snapshot (`m1` only).
    sub_row_lock.rollback().await.unwrap();
    let pulled = pull_task.await.unwrap().unwrap();
    let pulled_ids: Vec<i64> = pulled["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_i64().unwrap())
        .collect();
    assert_eq!(pulled_ids, vec![m1]);
    assert_eq!(pulled["ack_cursor"], 0);
    assert_eq!(pulled["delivered_cursor"], m1);
    assert_eq!(pulled["scanned_cursor"], nm1);
    assert_eq!(pulled["has_more"], false);

    // After acking `m1`, the concurrently committed `m2` is delivered cleanly on the next pull.
    run(
        &db,
        &agent,
        "event_subscription_ack",
        json!({"subscription_id": sub_id, "cursor": m1}),
    )
    .await
    .unwrap();
    let next_pull = run(
        &db,
        &agent,
        "event_subscription_pull",
        json!({"subscription_id": sub_id, "wait_ms": 0}),
    )
    .await
    .unwrap();
    let next_ids: Vec<i64> = next_pull["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_i64().unwrap())
        .collect();
    assert_eq!(next_ids, vec![m2]);
}

#[sqlx::test]
async fn scanned_cursor_bounds_non_matching_backlog_and_preserves_delivery_ack_lag_and_replay(
    db: PgPool,
) {
    let ws = make_workspace(&db, None, "Backlog Workspace").await;
    // Read-only agent (no CRM write privilege) can manage its own personal subscription.
    let agent = make_agent(&db, ws, "NarrowFilterBot", true, false).await;
    let writer = make_agent(&db, ws, "WriterBot", true, true).await;

    let created = run(
        &db,
        &agent,
        "event_subscription_create",
        json!({
            "request_id": "backlog-sub",
            "after": 0,
            "filter": {"kinds": ["message.inbound"]}
        }),
    )
    .await
    .unwrap();
    let sub_id: Uuid = created["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(created["ack_cursor"], 0);
    assert_eq!(created["delivered_cursor"], 0);
    assert_eq!(created["scanned_cursor"], 0);

    // Seed a non-matching backlog larger than `SCAN_WINDOW_EVENTS * MAX_SCAN_WINDOWS_PER_PULL`
    // (4,000 events) to prove each pull scans only a bounded range and persists `scanned_cursor`.
    let total_backlog = SCAN_WINDOW_EVENTS * (MAX_SCAN_WINDOWS_PER_PULL as i64) + 200;
    let last_backlog_id: i64 = sqlx::query_scalar(
        "WITH inserted AS (\
             INSERT INTO events(workspace_id, actor_id, kind, detail) \
             SELECT $1, $2, 'contact.updated', jsonb_build_object('seq', g) \
             FROM generate_series(1::bigint, $3) AS g \
             RETURNING id\
         ) SELECT coalesce(max(id), 0::bigint) FROM inserted",
    )
    .bind(ws)
    .bind(writer.id)
    .bind(total_backlog)
    .fetch_one(&db)
    .await
    .unwrap();

    // First immediate pull scans at most `MAX_SCAN_WINDOWS_PER_PULL` windows (4,000 events),
    // advances `scanned_cursor`, keeps `ack_cursor` and `delivered_cursor` at 0, and reports
    // `has_more = true` for the remaining 200 unscanned events.
    let step1 = run(
        &db,
        &agent,
        "event_subscription_pull",
        json!({"subscription_id": sub_id, "wait_ms": 0}),
    )
    .await
    .unwrap();
    assert!(step1["events"].as_array().unwrap().is_empty());
    assert_eq!(step1["ack_cursor"], 0);
    assert_eq!(step1["delivered_cursor"], 0);
    assert_eq!(step1["next_cursor"], 0);
    assert_eq!(step1["has_more"], true);
    assert_eq!(step1["timed_out"], false);
    let scanned_step1 = step1["scanned_cursor"].as_i64().unwrap();
    assert!(scanned_step1 > 0 && scanned_step1 < last_backlog_id);

    // Precise acknowledgements: non-matching scanned events cannot be acknowledged.
    let bad_ack_scanned = run(
        &db,
        &agent,
        "event_subscription_ack",
        json!({"subscription_id": sub_id, "cursor": scanned_step1}),
    )
    .await
    .unwrap_err();
    assert!(bad_ack_scanned.to_string().contains("exceeds delivered"));

    // Second immediate pull resumes from `scanned_step1`, finishes the remaining 200 events,
    // reaches workspace head, and reports `has_more = false`.
    let step2 = run(
        &db,
        &agent,
        "event_subscription_pull",
        json!({"subscription_id": sub_id, "wait_ms": 0}),
    )
    .await
    .unwrap();
    assert!(step2["events"].as_array().unwrap().is_empty());
    assert_eq!(step2["ack_cursor"], 0);
    assert_eq!(step2["delivered_cursor"], 0);
    assert_eq!(step2["scanned_cursor"], last_backlog_id);
    assert_eq!(step2["next_cursor"], 0);
    assert_eq!(step2["has_more"], false);

    // `event_subscription_list` exposes accurate lag cursors (`ack`, `delivered`, `scanned`).
    let listed = run(&db, &agent, "event_subscription_list", json!({}))
        .await
        .unwrap();
    let sub_item = &listed["subscriptions"].as_array().unwrap()[0];
    assert_eq!(sub_item["ack_cursor"], 0);
    assert_eq!(sub_item["delivered_cursor"], 0);
    assert_eq!(sub_item["scanned_cursor"], last_backlog_id);

    // During long-polling, a new non-matching event advances `scanned_cursor` in place without
    // rescanning the 4,200-event backlog or returning early; a subsequent matching event wakes
    // promptly and leaves `scanned_cursor` strictly before the unacknowledged match.
    let db_wait = db.clone();
    let agent_wait = agent.clone();
    let poller = tokio::spawn(async move {
        run(
            &db_wait,
            &agent_wait,
            "event_subscription_pull",
            json!({"subscription_id": sub_id, "wait_ms": 5000}),
        )
        .await
    });

    tokio::time::sleep(Duration::from_millis(80)).await;
    let nm_during_poll =
        insert_event(&db, ws, writer.id, None, "contact.updated", json!({"n": 1})).await;

    let scanned_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let current_scanned: i64 = sqlx::query_scalar(
            "SELECT scanned_cursor FROM event_subscriptions WHERE workspace_id = $1 AND id = $2",
        )
        .bind(ws)
        .bind(sub_id)
        .fetch_one(&db)
        .await
        .unwrap();
        if current_scanned == nm_during_poll {
            break;
        }
        assert!(
            Instant::now() < scanned_deadline,
            "long poll did not advance scanned_cursor past non-matching event"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        !poller.is_finished(),
        "non-matching event must not end long poll early"
    );

    let m1 = insert_event(
        &db,
        ws,
        writer.id,
        None,
        "message.inbound",
        json!({"body": "first match"}),
    )
    .await;
    let woke = poller.await.unwrap().unwrap();
    assert_eq!(woke["timed_out"], false);
    assert_eq!(woke["ack_cursor"], 0);
    assert_eq!(woke["delivered_cursor"], m1);
    assert_eq!(woke["scanned_cursor"], nm_during_poll);
    assert_eq!(woke["next_cursor"], m1);
    assert_eq!(woke["events"].as_array().unwrap().len(), 1);
    assert_eq!(woke["events"][0]["id"], m1);

    // Insert a second non-matching gap (> 1 scan window), a second match `m2`, and a trailing
    // non-matching gap to verify retry safety, partial ack, lag, and replay across windows.
    let last_gap_before_m2: i64 = sqlx::query_scalar(
        "WITH inserted AS (\
             INSERT INTO events(workspace_id, actor_id, kind, detail) \
             SELECT $1, $2, 'contact.updated', jsonb_build_object('gap', g) \
             FROM generate_series(1::bigint, $3) AS g \
             RETURNING id\
         ) SELECT coalesce(max(id), 0::bigint) FROM inserted",
    )
    .bind(ws)
    .bind(writer.id)
    .bind(SCAN_WINDOW_EVENTS + 100)
    .fetch_one(&db)
    .await
    .unwrap();
    let m2 = insert_event(
        &db,
        ws,
        writer.id,
        None,
        "message.inbound",
        json!({"body": "second match"}),
    )
    .await;
    let trailing_nm = insert_event(
        &db,
        ws,
        writer.id,
        None,
        "contact.updated",
        json!({"tail": 1}),
    )
    .await;

    // Retrying pull BEFORE acking `m1` must redeliver `m1` without skipping it.
    let retry_m1 = run(
        &db,
        &agent,
        "event_subscription_pull",
        json!({"subscription_id": sub_id, "limit": 1, "wait_ms": 0}),
    )
    .await
    .unwrap();
    assert_eq!(retry_m1["events"].as_array().unwrap().len(), 1);
    assert_eq!(retry_m1["events"][0]["id"], m1);
    assert_eq!(retry_m1["ack_cursor"], 0);
    assert_eq!(retry_m1["delivered_cursor"], m1);
    assert_eq!(retry_m1["scanned_cursor"], nm_during_poll);
    assert_eq!(retry_m1["has_more"], true);

    // Cannot ack undelivered `m2` yet.
    assert!(
        run(
            &db,
            &agent,
            "event_subscription_ack",
            json!({"subscription_id": sub_id, "cursor": m2})
        )
        .await
        .is_err()
    );

    // Ack `m1` advances `ack_cursor` and `scanned_cursor` to `m1`.
    let ack_m1 = run(
        &db,
        &agent,
        "event_subscription_ack",
        json!({"subscription_id": sub_id, "cursor": m1}),
    )
    .await
    .unwrap();
    assert_eq!(ack_m1["ack_cursor"], m1);
    assert_eq!(ack_m1["delivered_cursor"], m1);
    assert_eq!(ack_m1["scanned_cursor"], m1);
    assert_eq!(ack_m1["advanced"], true);

    // Next pull skips the 600-event non-matching gap across 2 windows, saves `scanned_cursor`
    // right before `m2`, and delivers `m2`.
    let pull_m2 = run(
        &db,
        &agent,
        "event_subscription_pull",
        json!({"subscription_id": sub_id, "limit": 10, "wait_ms": 0}),
    )
    .await
    .unwrap();
    assert_eq!(pull_m2["events"].as_array().unwrap().len(), 1);
    assert_eq!(pull_m2["events"][0]["id"], m2);
    assert_eq!(pull_m2["ack_cursor"], m1);
    assert_eq!(pull_m2["delivered_cursor"], m2);
    assert_eq!(pull_m2["scanned_cursor"], last_gap_before_m2);
    assert_eq!(pull_m2["has_more"], false);

    // Retrying pull before acking `m2` still redelivers `m2`.
    let retry_m2 = run(
        &db,
        &agent,
        "event_subscription_pull",
        json!({"subscription_id": sub_id, "limit": 10, "wait_ms": 0}),
    )
    .await
    .unwrap();
    assert_eq!(retry_m2["events"][0]["id"], m2);
    assert_eq!(retry_m2["scanned_cursor"], last_gap_before_m2);

    // Ack `m2`, then pull once more to advance `scanned_cursor` past `trailing_nm`.
    let ack_m2 = run(
        &db,
        &agent,
        "event_subscription_ack",
        json!({"subscription_id": sub_id, "cursor": m2}),
    )
    .await
    .unwrap();
    assert_eq!(ack_m2["ack_cursor"], m2);
    assert_eq!(ack_m2["scanned_cursor"], m2);
    assert_eq!(ack_m2["advanced"], true);

    let tail_pull = run(
        &db,
        &agent,
        "event_subscription_pull",
        json!({"subscription_id": sub_id, "wait_ms": 0}),
    )
    .await
    .unwrap();
    assert!(tail_pull["events"].as_array().unwrap().is_empty());
    assert_eq!(tail_pull["ack_cursor"], m2);
    assert_eq!(tail_pull["delivered_cursor"], m2);
    assert_eq!(tail_pull["scanned_cursor"], trailing_nm);
    assert_eq!(tail_pull["next_cursor"], m2);
    assert_eq!(tail_pull["has_more"], false);

    // Duplicate/stale ack never regresses `scanned_cursor`, and acking `trailing_nm` is refused.
    let stale_ack = run(
        &db,
        &agent,
        "event_subscription_ack",
        json!({"subscription_id": sub_id, "cursor": m1}),
    )
    .await
    .unwrap();
    assert_eq!(stale_ack["ack_cursor"], m2);
    assert_eq!(stale_ack["delivered_cursor"], m2);
    assert_eq!(stale_ack["scanned_cursor"], trailing_nm);
    assert_eq!(stale_ack["advanced"], false);

    assert!(
        run(
            &db,
            &agent,
            "event_subscription_ack",
            json!({"subscription_id": sub_id, "cursor": trailing_nm})
        )
        .await
        .is_err()
    );

    // Historical replay from `after: m1` replays `m2` cleanly on a new subscription.
    let replay_sub = run(
        &db,
        &agent,
        "event_subscription_create",
        json!({
            "request_id": "replay-from-m1",
            "after": m1,
            "filter": {"kinds": ["message.inbound"]}
        }),
    )
    .await
    .unwrap();
    let replay_id: Uuid = replay_sub["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(replay_sub["ack_cursor"], m1);
    assert_eq!(replay_sub["delivered_cursor"], m1);
    assert_eq!(replay_sub["scanned_cursor"], m1);

    let replayed = run(
        &db,
        &agent,
        "event_subscription_pull",
        json!({"subscription_id": replay_id, "wait_ms": 0}),
    )
    .await
    .unwrap();
    assert_eq!(replayed["events"].as_array().unwrap().len(), 1);
    assert_eq!(replayed["events"][0]["id"], m2);

    // Long-poll (`wait_ms > 0`) starting at `after: 0` catches up across the >4,000-event
    // non-matching backlog across multiple bounded passes without sleeping until it finds `m1`.
    let lp_backlog_sub = run(
        &db,
        &agent,
        "event_subscription_create",
        json!({
            "request_id": "long-poll-backlog-catchup",
            "after": 0,
            "filter": {"kinds": ["message.inbound"]}
        }),
    )
    .await
    .unwrap();
    let lp_backlog_id: Uuid = lp_backlog_sub["id"].as_str().unwrap().parse().unwrap();
    let catchup = run(
        &db,
        &agent,
        "event_subscription_pull",
        json!({"subscription_id": lp_backlog_id, "limit": 5, "wait_ms": 3000}),
    )
    .await
    .unwrap();
    assert_eq!(catchup["timed_out"], false);
    assert_eq!(catchup["events"].as_array().unwrap().len(), 1);
    assert_eq!(catchup["events"][0]["id"], m1);
    assert_eq!(catchup["ack_cursor"], 0);
    assert_eq!(catchup["delivered_cursor"], m1);
    assert_eq!(catchup["scanned_cursor"], nm_during_poll);
}

#[sqlx::test]
async fn rejects_future_starting_cursors_and_allows_read_only_agent_preferences(db: PgPool) {
    let ws_a = make_workspace(&db, None, "Cursor Workspace A").await;
    let ws_b = make_workspace(&db, None, "Cursor Workspace B").await;
    // Read-only agent with no CRM write privilege (`can_write = false`, `send_mode = 'deny'`).
    let agent_a = make_agent(&db, ws_a, "ReadOnlyA", true, false).await;
    let writer_a = make_agent(&db, ws_a, "WriterA", true, true).await;
    let writer_b = make_agent(&db, ws_b, "WriterB", true, true).await;

    // On an empty workspace (head = 0), any starting cursor > 0 is rejected as a future cursor,
    // and failed requests do not consume the idempotency key.
    for bad_after in [1_i64, 42_i64, i64::MAX] {
        let err = run(
            &db,
            &agent_a,
            "event_subscription_create",
            json!({"request_id": "future-empty", "after": bad_after}),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("exceeds current workspace event head"),
            "unexpected error for after={bad_after}: {err}"
        );
    }

    // Retrying with the same request_id and valid `after: 0` succeeds on the empty workspace.
    let sub_zero = run(
        &db,
        &agent_a,
        "event_subscription_create",
        json!({"request_id": "future-empty", "after": 0}),
    )
    .await
    .unwrap();
    assert_eq!(sub_zero["ack_cursor"], 0);
    assert_eq!(sub_zero["delivered_cursor"], 0);
    assert_eq!(sub_zero["scanned_cursor"], 0);

    // Seed events in Workspace A, then a higher-id event in Workspace B.
    let a1 = insert_event(
        &db,
        ws_a,
        writer_a.id,
        None,
        "message.inbound",
        json!({"n": 1}),
    )
    .await;
    let a2 = insert_event(
        &db,
        ws_a,
        writer_a.id,
        None,
        "message.inbound",
        json!({"n": 2}),
    )
    .await;
    let b_higher = insert_event(
        &db,
        ws_b,
        writer_b.id,
        None,
        "message.inbound",
        json!({"ws": "b"}),
    )
    .await;
    assert!(b_higher > a2);

    // Future cursors past Workspace A's head (including another workspace's event id) are refused.
    for bad_after in [a2 + 1, b_higher, b_higher + 1000] {
        let err = run(
            &db,
            &agent_a,
            "event_subscription_create",
            json!({"request_id": format!("future-{bad_after}"), "after": bad_after}),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("exceeds current workspace event head"),
            "unexpected error for after={bad_after}: {err}"
        );
    }

    // Exact workspace head (`after: a2`) is accepted and starts caught up.
    let at_head = run(
        &db,
        &agent_a,
        "event_subscription_create",
        json!({"request_id": "exact-head", "after": a2}),
    )
    .await
    .unwrap();
    let at_head_id: Uuid = at_head["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(at_head["ack_cursor"], a2);
    assert_eq!(at_head["delivered_cursor"], a2);
    assert_eq!(at_head["scanned_cursor"], a2);
    let head_pull = run(
        &db,
        &agent_a,
        "event_subscription_pull",
        json!({"subscription_id": at_head_id, "wait_ms": 0}),
    )
    .await
    .unwrap();
    assert!(head_pull["events"].as_array().unwrap().is_empty());

    // Historical cursor (`after: a1 < a2`) is accepted and replays `a2`, and the read-only agent
    // can complete the full personal subscription lifecycle without CRM write privileges.
    let replay = run(
        &db,
        &agent_a,
        "event_subscription_create",
        json!({"request_id": "historical-a1", "after": a1}),
    )
    .await
    .unwrap();
    let replay_id: Uuid = replay["id"].as_str().unwrap().parse().unwrap();
    let pulled = run(
        &db,
        &agent_a,
        "event_subscription_pull",
        json!({"subscription_id": replay_id, "wait_ms": 0}),
    )
    .await
    .unwrap();
    assert_eq!(pulled["events"].as_array().unwrap().len(), 1);
    assert_eq!(pulled["events"][0]["id"], a2);

    let acked = run(
        &db,
        &agent_a,
        "event_subscription_ack",
        json!({"subscription_id": replay_id, "cursor": a2}),
    )
    .await
    .unwrap();
    assert_eq!(acked["ack_cursor"], a2);
    assert_eq!(acked["advanced"], true);

    let unsub = run(
        &db,
        &agent_a,
        "event_subscription_unsubscribe",
        json!({"subscription_id": replay_id}),
    )
    .await
    .unwrap();
    assert_eq!(unsub["unsubscribed"], true);
}
