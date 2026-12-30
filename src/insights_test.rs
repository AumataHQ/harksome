//! Unit and disposable PostgreSQL (`#[sqlx::test]`) tests for `src/insights.rs`.
//! All workspaces, actors, contacts, companies, and campaigns are fictional.

use super::*;
use sha2::{Digest, Sha256};

fn unknown_argument_like_mcp(value: &Value, schema: &serde_json::Map<String, Value>) -> bool {
    match value {
        Value::Object(map) => {
            let strict = schema.get("additionalProperties") == Some(&Value::Bool(false));
            let props = schema.get("properties").and_then(Value::as_object);
            for (field, item) in map {
                match props.and_then(|p| p.get(field)) {
                    Some(Value::Object(prop)) if unknown_argument_like_mcp(item, prop) => {
                        return true;
                    }
                    Some(_) => {}
                    None if strict => return true,
                    None => {}
                }
            }
            false
        }
        Value::Array(items) => {
            schema
                .get("items")
                .and_then(Value::as_object)
                .is_some_and(|item_schema| {
                    items
                        .iter()
                        .any(|item| unknown_argument_like_mcp(item, item_schema))
                })
        }
        _ => false,
    }
}

fn assert_strict_inline_schema(path: &str, schema: &Value) {
    let Some(obj) = schema.as_object() else {
        return;
    };
    assert!(
        !obj.contains_key("$ref") && !obj.contains_key("oneOf") && !obj.contains_key("anyOf"),
        "Schema at {path} must inline properties instead of $ref/oneOf/anyOf"
    );
    if obj.get("type") == Some(&json!("object")) {
        assert_eq!(
            obj.get("additionalProperties"),
            Some(&Value::Bool(false)),
            "Object schema at {path} must set additionalProperties: false"
        );
        if let Some(props) = obj.get("properties").and_then(Value::as_object) {
            for (k, v) in props {
                assert_strict_inline_schema(&format!("{path}.{k}"), v);
            }
        }
    }
    if let Some(items) = obj.get("items") {
        assert_strict_inline_schema(&format!("{path}[]"), items);
    }
}

#[test]
fn all_tool_schemas_are_strict_read_only_and_inline() {
    let list = tools();
    let names: Vec<&str> = list.iter().map(|t| t.name.as_ref()).collect();
    assert_eq!(
        names,
        vec![
            "contact_filter",
            "record_filter",
            "report_funnel",
            "report_delivery",
            "report_replies",
            "report_campaigns",
            "report_pipeline",
            "report_query",
        ]
    );

    for tool in &list {
        let schema_val = Value::Object((*tool.input_schema).clone());
        assert_strict_inline_schema(tool.name.as_ref(), &schema_val);
        let props = tool.input_schema["properties"].as_object().unwrap();
        assert!(
            !props.contains_key("request_id"),
            "Read-only tool {} must not take request_id",
            tool.name
        );
        assert_eq!(
            props
                .get("include_simulated")
                .and_then(|v| v.get("default")),
            Some(&json!(false)),
            "Tool {} must default include_simulated to false",
            tool.name
        );
        assert!(
            unknown_argument_like_mcp(&json!({"unexpected": true}), &tool.input_schema),
            "Tool {} must reject unknown top-level arguments",
            tool.name
        );
    }

    let contact_schema = &list
        .iter()
        .find(|t| t.name == "contact_filter")
        .unwrap()
        .input_schema;
    let nested_valid = json!({
        "where": {
            "and": [
                {
                    "or": [
                        {"field": "missing_email", "op": "eq", "value": true},
                        {"not": {"field": "suppressed", "op": "eq", "value": false}}
                    ]
                },
                {
                    "field": "activity_in_window",
                    "op": "not_exists",
                    "window": {"last_days": 14, "kinds": ["outbound", "reply"]}
                }
            ]
        },
        "limit": 10
    });
    assert!(!unknown_argument_like_mcp(&nested_valid, contact_schema));

    let nested_invalid = json!({
        "where": {
            "and": [
                {"field": "missing_email", "op": "eq", "value": true, "bogus": 1}
            ]
        }
    });
    assert!(unknown_argument_like_mcp(&nested_invalid, contact_schema));

    let query_schema = &list
        .iter()
        .find(|t| t.name == "report_query")
        .unwrap()
        .input_schema;
    assert!(!unknown_argument_like_mcp(
        &json!({
            "question": "Top 5 campaigns by replies",
            "date_range": {"preset": "last_30_days"},
            "measures": [{"op": "count", "alias": "total"}],
            "filters": [{"field": "status", "op": "eq", "value": "active"}],
            "limit": 5
        }),
        query_schema
    ));
    assert!(unknown_argument_like_mcp(
        &json!({"date_range": {"preset": "last_30_days", "sql": "1=1"}}),
        query_schema
    ));
}

#[test]
fn english_question_parser_handles_common_questions_and_refuses_raw_sql() {
    let now = parse_timestamp("2026-12-29T12:00:00Z", false).unwrap();

    let q1 = resolve_query_plan(
        &parse_input(json!({"question": "How many contacts are missing email by company?"}))
            .unwrap(),
        now,
    )
    .unwrap();
    assert_eq!(q1.dataset, QueryDataset::Contacts);
    assert_eq!(q1.group_by, vec![QueryGroupDim::Company]);
    assert!(!q1.include_simulated);
    assert!(
        q1.filters
            .iter()
            .any(|f| f.field == "missing_email" && f.value == Some(json!(true)))
    );
    let q1_sim = resolve_query_plan(
        &parse_input(json!({
            "question": "How many contacts are missing email by company?",
            "include_simulated": true
        }))
        .unwrap(),
        now,
    )
    .unwrap();
    assert!(q1_sim.include_simulated);

    let q2 = resolve_query_plan(
        &parse_input(json!({"question": "Show reply rate by channel last 30 days"})).unwrap(),
        now,
    )
    .unwrap();
    assert_eq!(q2.dataset, QueryDataset::Replies);
    assert_eq!(q2.group_by, vec![QueryGroupDim::Channel]);
    assert!(q2.date_range.from.is_some());
    assert!(
        q2.measures
            .iter()
            .any(|m| m.op == MeasureOp::Rate && m.field == Some(MeasureField::ReplyRate))
    );

    let q3 = resolve_query_plan(
        &parse_input(json!({"question": "Top 5 campaigns by replies"})).unwrap(),
        now,
    )
    .unwrap();
    assert_eq!(q3.dataset, QueryDataset::Campaigns);
    assert_eq!(q3.group_by, vec![QueryGroupDim::Campaign]);
    assert_eq!(q3.limit, 5);
    assert_eq!(q3.sort_dir, "desc");
    assert_eq!(q3.sort_by.as_deref(), Some("replies"));

    let q4 = resolve_query_plan(
        &parse_input(json!({"question": "Top 3 campaigns by reply rate"})).unwrap(),
        now,
    )
    .unwrap();
    assert_eq!(q4.dataset, QueryDataset::Campaigns);
    assert_eq!(q4.limit, 3);
    assert_eq!(q4.sort_by.as_deref(), Some("reply_rate"));

    let q5 = resolve_query_plan(
        &parse_input(json!({"question": "Deal pipeline value by stage"})).unwrap(),
        now,
    )
    .unwrap();
    assert_eq!(q5.dataset, QueryDataset::Deals);
    assert_eq!(q5.group_by, vec![QueryGroupDim::Stage]);
    assert!(
        q5.measures
            .iter()
            .any(|m| m.op == MeasureOp::Sum && m.field == Some(MeasureField::Value))
    );

    let q6 = resolve_query_plan(
        &parse_input(json!({"question": "Newsletter broadcast open and click rates by topic"}))
            .unwrap(),
        now,
    )
    .unwrap();
    assert_eq!(q6.dataset, QueryDataset::Broadcasts);
    assert_eq!(q6.group_by, vec![QueryGroupDim::Topic]);
    assert!(
        q6.measures
            .iter()
            .any(|m| m.field == Some(MeasureField::OpenRate))
    );
    assert!(
        q6.measures
            .iter()
            .any(|m| m.field == Some(MeasureField::ClickRate))
    );

    let q7 = resolve_query_plan(
        &parse_input(json!({"question": "Suppressed contacts linked to acme.com"})).unwrap(),
        now,
    )
    .unwrap();
    assert_eq!(q7.dataset, QueryDataset::Contacts);
    assert!(
        q7.filters
            .iter()
            .any(|f| f.field == "suppressed" && f.value == Some(json!(true)))
    );
    assert!(
        q7.filters
            .iter()
            .any(|f| f.field == "company_domain" && f.value == Some(json!("acme.com")))
    );

    let q8 = resolve_query_plan(
        &parse_input(json!({
            "question": "Bottom 4 deals by company domain between 2026-01-01 and 2026-06-30"
        }))
        .unwrap(),
        now,
    )
    .unwrap();
    assert_eq!(q8.dataset, QueryDataset::Deals);
    assert_eq!(q8.group_by, vec![QueryGroupDim::CompanyDomain]);
    assert_eq!(q8.limit, 4);
    assert_eq!(q8.sort_dir, "asc");
    assert!(q8.date_range.from.is_some() && q8.date_range.to.is_some());

    for raw_sql in [
        "SELECT * FROM contacts",
        "DROP TABLE contacts; --",
        "contacts UNION SELECT email FROM contacts",
        "DELETE FROM actions WHERE 1=1",
        "SHOW pg_catalog.pg_roles",
    ] {
        let err = parse_english_question(raw_sql).err().unwrap();
        assert!(
            err.to_string().contains("Arbitrary SQL is not supported"),
            "Expected SQL refusal for {raw_sql}, got: {err}"
        );
    }

    assert!(
        resolve_query_plan(
            &parse_input(json!({"question": "what is the weather on mars"})).unwrap(),
            now
        )
        .is_err()
    );
}

#[test]
fn domain_and_date_range_helpers_validate_strictly() {
    assert_eq!(
        normalize_domain("https://www.Acme.COM/pricing?ref=1").unwrap(),
        "acme.com"
    );
    assert_eq!(
        normalize_domain("HTTP://sub.Beta.io:8443/").unwrap(),
        "sub.beta.io"
    );
    assert!(normalize_domain("").is_err());
    assert!(normalize_domain("localhost").is_err());
    assert!(normalize_domain("bad domain.com").is_err());

    let now = parse_timestamp("2026-06-15T10:00:00Z", false).unwrap();
    let r_month = resolve_date_range(
        Some(&DateRangeInput {
            preset: Some(DatePreset::LastMonth),
            ..Default::default()
        }),
        now,
    )
    .unwrap();
    assert_eq!(r_month.from.unwrap().month(), 5);
    assert_eq!(r_month.to.unwrap().month(), 5);

    assert!(
        resolve_date_range(
            Some(&DateRangeInput {
                from: Some("2026-07-01".to_owned()),
                to: Some("2026-06-01".to_owned()),
                last_days: None,
                preset: None,
            }),
            now
        )
        .is_err()
    );
    assert!(
        resolve_date_range(
            Some(&DateRangeInput {
                from: None,
                to: None,
                last_days: Some(7),
                preset: Some(DatePreset::Today),
            }),
            now
        )
        .is_err()
    );
}

// ============================================================================
// Database Test Fixtures
// ============================================================================

async fn make_workspace(db: &PgPool, name: &str) -> Uuid {
    sqlx::query_scalar("INSERT INTO workspaces(name) VALUES($1) RETURNING id")
        .bind(name)
        .fetch_one(db)
        .await
        .unwrap()
}

async fn make_actor(db: &PgPool, w: Uuid, name: &str, human: bool, enabled: bool) -> crate::Actor {
    let key_hash = Sha256::digest(Uuid::new_v4().as_bytes()).to_vec();
    sqlx::query_as(
        r#"INSERT INTO actors(workspace_id, name, key_hash, human, enabled, can_write, can_publish, send_mode, autonomy_mode)
           VALUES($1, $2, $3, $4, $5, true, true, 'allow', 'campaign')
           RETURNING id, workspace_id, name, human, can_write, can_publish, send_mode, autonomy_mode"#,
    )
    .bind(w)
    .bind(name)
    .bind(key_hash)
    .bind(human)
    .bind(enabled)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn make_contact(
    db: &PgPool,
    w: Uuid,
    name: &str,
    email: &str,
    company: &str,
    suppressed: bool,
    updated_at: DateTime<Utc>,
) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO contacts(workspace_id, name, email, company, suppressed, updated_at) \
         VALUES($1, $2, $3, $4, $5, $6) RETURNING id",
    )
    .bind(w)
    .bind(name)
    .bind(email)
    .bind(company)
    .bind(suppressed)
    .bind(updated_at)
    .fetch_one(db)
    .await
    .unwrap()
}

#[allow(clippy::too_many_arguments)]
async fn make_record(
    db: &PgPool,
    w: Uuid,
    kind: &str,
    title: &str,
    stage: &str,
    parent_id: Option<Uuid>,
    properties: Value,
    updated_at: DateTime<Utc>,
) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO records(workspace_id, kind, title, stage, parent_id, properties, created_at, updated_at) \
         VALUES($1, $2, $3, $4, $5, $6, $7, $7) RETURNING id",
    )
    .bind(w)
    .bind(kind)
    .bind(title)
    .bind(stage)
    .bind(parent_id)
    .bind(properties)
    .bind(updated_at)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn link_record(db: &PgPool, w: Uuid, record_id: Uuid, contact_id: Uuid) {
    sqlx::query(
        "INSERT INTO record_contacts(workspace_id, record_id, contact_id) VALUES($1, $2, $3)",
    )
    .bind(w)
    .bind(record_id)
    .bind(contact_id)
    .execute(db)
    .await
    .unwrap();
}

async fn add_event(
    db: &PgPool,
    w: Uuid,
    actor_id: Uuid,
    contact_id: Option<Uuid>,
    kind: &str,
    detail: Value,
    created_at: DateTime<Utc>,
) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO events(workspace_id, actor_id, contact_id, kind, detail, created_at) \
         VALUES($1, $2, $3, $4, $5, $6) RETURNING id",
    )
    .bind(w)
    .bind(actor_id)
    .bind(contact_id)
    .bind(kind)
    .bind(detail)
    .bind(created_at)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn make_sender(db: &PgPool, w: Uuid, name: &str, channel: &str, address: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO sender_accounts(workspace_id, name, channel, address, provider, enabled) \
         VALUES($1, $2, $3, $4, 'simulation', true) RETURNING id",
    )
    .bind(w)
    .bind(name)
    .bind(channel)
    .bind(address)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn make_audience_and_campaign(
    db: &PgPool,
    w: Uuid,
    actor_id: Uuid,
    name: &str,
    status: &str,
    members: &[Uuid],
) -> (Uuid, Uuid) {
    let aud_id: Uuid =
        sqlx::query_scalar("INSERT INTO audiences(workspace_id, name) VALUES($1, $2) RETURNING id")
            .bind(w)
            .bind(format!("{name} Audience"))
            .fetch_one(db)
            .await
            .unwrap();
    for cid in members {
        sqlx::query(
            "INSERT INTO audience_members(workspace_id, audience_id, contact_id, active) \
             VALUES($1, $2, $3, true)",
        )
        .bind(w)
        .bind(aud_id)
        .bind(cid)
        .execute(db)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO audience_versions(workspace_id, id, version, actor_id, snapshot) \
         VALUES($1, $2, 1, $3, $4)",
    )
    .bind(w)
    .bind(aud_id)
    .bind(actor_id)
    .bind(json!({"id": aud_id, "version": 1, "contact_ids": members}))
    .execute(db)
    .await
    .unwrap();
    let camp_id: Uuid = sqlx::query_scalar(
        "INSERT INTO campaigns(workspace_id, audience_id, name, status) \
         VALUES($1, $2, $3, $4) RETURNING id",
    )
    .bind(w)
    .bind(aud_id)
    .bind(name)
    .bind(status)
    .fetch_one(db)
    .await
    .unwrap();
    (aud_id, camp_id)
}

#[allow(clippy::too_many_arguments)]
async fn make_plan_with_touch(
    db: &PgPool,
    w: Uuid,
    camp_id: Uuid,
    aud_id: Uuid,
    contact_id: Uuid,
    actor_id: Uuid,
    sender_id: Uuid,
    recipient: &str,
    approved: bool,
    due_at: DateTime<Utc>,
) -> (Uuid, Uuid) {
    let plan_id: Uuid = sqlx::query_scalar(
        "INSERT INTO outreach_plans(workspace_id, campaign_id, audience_id, contact_id, actor_id, contact_version, status) \
         VALUES($1, $2, $3, $4, $5, 1, 'active') RETURNING id",
    )
    .bind(w)
    .bind(camp_id)
    .bind(aud_id)
    .bind(contact_id)
    .bind(actor_id)
    .fetch_one(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO plan_versions(workspace_id, id, version, actor_id, snapshot) \
         VALUES($1, $2, 1, $3, $4)",
    )
    .bind(w)
    .bind(plan_id)
    .bind(actor_id)
    .bind(json!({"id": plan_id, "version": 1, "status": "active"}))
    .execute(db)
    .await
    .unwrap();
    let touch_id: Uuid = sqlx::query_scalar(
        "INSERT INTO plan_touches(workspace_id, plan_id, contact_id, channel, sender_id, recipient, subject, body, due_at) \
         VALUES($1, $2, $3, 'email', $4, $5, 'Hello', 'Body text', $6) RETURNING id",
    )
    .bind(w)
    .bind(plan_id)
    .bind(contact_id)
    .bind(sender_id)
    .bind(recipient)
    .bind(due_at)
    .fetch_one(db)
    .await
    .unwrap();
    if approved {
        sqlx::query(
            "INSERT INTO plan_decisions(workspace_id, plan_id, plan_version, actor_id, approved) \
             VALUES($1, $2, 1, $3, true)",
        )
        .bind(w)
        .bind(plan_id)
        .bind(actor_id)
        .execute(db)
        .await
        .unwrap();
    }
    (plan_id, touch_id)
}

// ============================================================================
// PostgreSQL Integration Tests (#[sqlx::test])
// ============================================================================

#[sqlx::test]
async fn workspace_isolation_rls_and_actor_checks(db: PgPool) {
    let now = Utc::now();
    let ws_a = make_workspace(&db, "Workspace A").await;
    let ws_b = make_workspace(&db, "Workspace B").await;
    let actor_a = make_actor(&db, ws_a, "Agent A", false, true).await;
    let disabled_a = make_actor(&db, ws_a, "Disabled A", false, false).await;
    let actor_b = make_actor(&db, ws_b, "Agent B", false, true).await;

    let alice_a = make_contact(&db, ws_a, "Alice A", "alice@a.example", "Acme", false, now).await;
    let bob_b = make_contact(
        &db,
        ws_b,
        "Bob B",
        "no-email@missing.invalid",
        "Secret Corp",
        true,
        now,
    )
    .await;

    let deal_a = make_record(
        &db,
        ws_a,
        "deal",
        "Deal A",
        "proposal",
        None,
        json!({"amount": 10000}),
        now,
    )
    .await;
    let deal_b = make_record(
        &db,
        ws_b,
        "deal",
        "Secret Deal B",
        "closed_won",
        None,
        json!({"amount": 999999, "source": "twenty", "twenty": {"notes_count": 50}}),
        now,
    )
    .await;
    link_record(&db, ws_a, deal_a, alice_a).await;
    link_record(&db, ws_b, deal_b, bob_b).await;

    add_event(
        &db,
        ws_b,
        actor_b.id,
        Some(bob_b),
        "message.inbound",
        json!({"source": "twenty", "channel": "email", "body": "Secret reply"}),
        now,
    )
    .await;

    // Workspace A queries must never see Workspace B data.
    let contacts = run(&db, &actor_a, "contact_filter", json!({}))
        .await
        .unwrap();
    assert_eq!(contacts["total"], 1);
    assert_eq!(contacts["contacts"][0]["id"], json!(alice_a));

    let records = run(&db, &actor_a, "record_filter", json!({}))
        .await
        .unwrap();
    assert_eq!(records["total"], 1);
    assert_eq!(records["records"][0]["id"], json!(deal_a));

    let funnel = run(&db, &actor_a, "report_funnel", json!({}))
        .await
        .unwrap();
    assert_eq!(funnel["stages"][0]["count"], 1);
    assert_eq!(funnel["breakdown"]["twenty_history"]["total"], 0);

    let delivery = run(&db, &actor_a, "report_delivery", json!({}))
        .await
        .unwrap();
    assert_eq!(delivery["totals"]["actions_total"], 0);

    let replies = run(&db, &actor_a, "report_replies", json!({}))
        .await
        .unwrap();
    assert_eq!(replies["totals"]["replies_total"], 0);

    let campaigns = run(&db, &actor_a, "report_campaigns", json!({}))
        .await
        .unwrap();
    assert_eq!(campaigns["summary"]["campaigns_count"], 0);

    let pipeline = run(&db, &actor_a, "report_pipeline", json!({}))
        .await
        .unwrap();
    assert_eq!(pipeline["summary"]["record_count"], 1);
    assert_eq!(pipeline["summary"]["total_value"], 10000.0);

    let query = run(
        &db,
        &actor_a,
        "report_query",
        json!({"question": "Deal pipeline value by stage"}),
    )
    .await
    .unwrap();
    assert_eq!(query["summary"]["matched_rows"], 1);

    // Disabled actor, unknown tool, and unknown arguments are rejected.
    assert!(
        run(&db, &disabled_a, "contact_filter", json!({}))
            .await
            .is_err()
    );
    assert!(
        run(&db, &actor_a, "nonexistent_tool", json!({}))
            .await
            .is_err()
    );
    assert!(
        run(&db, &actor_a, "contact_filter", json!({"rogue": true}))
            .await
            .is_err()
    );
}

#[sqlx::test]
async fn contact_filter_compound_predicates_missing_email_activity_suppression_domains_and_twenty(
    db: PgPool,
) {
    let now = Utc::now();
    let old = now - ChronoDuration::seconds(45 * 86_400);
    let recent = now - ChronoDuration::seconds(2 * 86_400);

    let w = make_workspace(&db, "Filter WS").await;
    let agent = make_actor(&db, w, "Analyst", false, true).await;
    let sender = make_sender(&db, w, "Mail Sim", "email", "out@sender.example").await;

    let alice = make_contact(&db, w, "Alice", "alice@acme.example", "Acme", false, recent).await;
    let bob = make_contact(
        &db,
        w,
        "Bob",
        "missing+tw42@missing.invalid",
        "Acme",
        false,
        old,
    )
    .await;
    let carol = make_contact(&db, w, "Carol", "carol@beta.example", "Beta", true, recent).await;
    let dave = make_contact(&db, w, "Dave", "not-an-email", "Gamma", false, recent).await;
    let eve = make_contact(&db, w, "Eve", "eve@example.invalid", "Delta", false, recent).await;

    // Company records with Twenty domainName & domains[] array.
    let acme = make_record(
        &db,
        w,
        "company",
        "Acme Inc",
        "",
        None,
        json!({"domainName": {"primaryLinkUrl": "https://www.Acme.com/about"}}),
        recent,
    )
    .await;
    let beta = make_record(
        &db,
        w,
        "company",
        "Beta LLC",
        "",
        None,
        json!({"domains": ["beta.io", "https://beta.co/"]}),
        recent,
    )
    .await;
    let acme_deal = make_record(
        &db,
        w,
        "deal",
        "Acme Renewal",
        "proposal",
        Some(acme),
        json!({"amount": 20000}),
        recent,
    )
    .await;

    // Alice linked directly to Acme; Bob linked indirectly via acme_deal (whose parent is Acme).
    link_record(&db, w, acme, alice).await;
    link_record(&db, w, acme_deal, bob).await;
    link_record(&db, w, beta, carol).await;

    // LinkedIn address & subscription for Alice.
    sqlx::query(
        "INSERT INTO contact_addresses(workspace_id, contact_id, channel, address) \
         VALUES($1, $2, 'linkedin', 'https://www.linkedin.com/in/alice/')",
    )
    .bind(w)
    .bind(alice)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO subscriptions(workspace_id, contact_id, topic, subscribed, evidence) \
         VALUES($1, $2, 'product', true, 'signup form')",
    )
    .bind(w)
    .bind(alice)
    .execute(&db)
    .await
    .unwrap();

    // SES hard bounce + active opt_out dispatch guard for Carol.
    sqlx::query(
        "INSERT INTO ses_suppressions(workspace_id, email, reason, contact_id, occurred_at) \
         VALUES($1, 'carol@beta.example', 'hard_bounce', $2, $3)",
    )
    .bind(w)
    .bind(carol)
    .bind(recent)
    .execute(&db)
    .await
    .unwrap();
    let inbound_ev_id: Uuid = sqlx::query_scalar(
        "INSERT INTO inbound_events(provider, dedup_key, provider_account_id, channel, event_kind, \
         workspace_id, sender_id, contact_id, occurred_at, opt_out, opt_out_reason, association_status, raw_payload) \
         VALUES('unipile', 'dedup-optout-1', 'acc-1', 'email', 'opt_out', $1, $2, $3, $4, true, 'unsubscribe', 'matched', '{}'::jsonb) \
         RETURNING id",
    )
    .bind(w)
    .bind(sender)
    .bind(carol)
    .bind(recent)
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO dispatch_guards(workspace_id, contact_id, channel, reason, contact_version, inbound_event_id, occurred_at, active) \
         VALUES($1, $2, 'all', 'opt_out', 1, $3, $4, true)",
    )
    .bind(w)
    .bind(carol)
    .bind(inbound_ev_id)
    .bind(recent)
    .execute(&db)
    .await
    .unwrap();

    // Activity & imported Twenty details:
    // - Alice: 1 native action + 1 native reply + 1 Twenty summary event (3 outbound, 1 reply, 2 notes = 6 items)
    // - Bob: 1 old event 45 days ago (outside 14-day window)
    // - Dave: 1 Twenty note event (1 item)
    sqlx::query(
        "INSERT INTO actions(workspace_id, actor_id, contact_id, contact_version, recipient, subject, body, status, channel, created_at) \
         VALUES($1, $2, $3, 1, 'alice@acme.example', 'Hi', 'Body', 'simulated', 'email', $4)",
    )
    .bind(w)
    .bind(agent.id)
    .bind(alice)
    .bind(recent)
    .execute(&db)
    .await
    .unwrap();
    add_event(
        &db,
        w,
        agent.id,
        Some(alice),
        "message.inbound",
        json!({"source": "owner simulation", "channel": "email", "body": "Interested!"}),
        recent,
    )
    .await;
    add_event(
        &db,
        w,
        agent.id,
        Some(alice),
        "memory.added",
        json!({
            "source": "twenty",
            "category": "twenty_history",
            "text": "Imported Twenty summary",
            "twenty": {"emails_sent": 3, "replies": 1, "notes": 2}
        }),
        recent,
    )
    .await;
    add_event(
        &db,
        w,
        agent.id,
        Some(bob),
        "memory.added",
        json!({"source": "agent", "category": "note", "text": "Old note"}),
        old,
    )
    .await;
    add_event(
        &db,
        w,
        agent.id,
        Some(dave),
        "memory.added",
        json!({"source": "twenty", "category": "note", "text": "Imported call log"}),
        recent,
    )
    .await;

    // 1. Missing email must match Bob and Dave, and MUST NOT match normal eve@example.invalid.
    let miss = run(
        &db,
        &agent,
        "contact_filter",
        json!({"missing_email": true}),
    )
    .await
    .unwrap();
    assert_eq!(miss["total"], 2);
    let miss_ids: Vec<&str> = miss["contacts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    assert!(miss_ids.contains(&bob.to_string().as_str()));
    assert!(miss_ids.contains(&dave.to_string().as_str()));
    assert!(!miss_ids.contains(&eve.to_string().as_str()));

    // 2. Linked company domain resolves both direct (Alice) and indirect via parent company (Bob).
    let acme_res = run(
        &db,
        &agent,
        "contact_filter",
        json!({"company_domain": "https://www.acme.com/pricing"}),
    )
    .await
    .unwrap();
    assert_eq!(acme_res["total"], 2);

    // 3. Compound predicate: (missing_email OR suppressed) AND NOT company_domain = beta.io -> Bob & Dave.
    let compound = run(
        &db,
        &agent,
        "contact_filter",
        json!({
            "where": {
                "and": [
                    {
                        "or": [
                            {"field": "missing_email", "op": "eq", "value": true},
                            {"field": "suppressed", "op": "eq", "value": true}
                        ]
                    },
                    {
                        "not": {
                            "field": "company_domain",
                            "op": "eq",
                            "value": "beta.io"
                        }
                    }
                ]
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(compound["total"], 2);

    // 4. Activity window: contacts with NO activity in last 14 days -> Bob, Carol, Eve (not Alice or Dave).
    let inactive = run(
        &db,
        &agent,
        "contact_filter",
        json!({"activity_window": {"last_days": 14, "has_activity": false}}),
    )
    .await
    .unwrap();
    let inactive_ids: Vec<&str> = inactive["contacts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    assert!(inactive_ids.contains(&bob.to_string().as_str()));
    assert!(!inactive_ids.contains(&alice.to_string().as_str()));
    assert!(!inactive_ids.contains(&dave.to_string().as_str()));

    // 5. Suppression guards + SES suppression on Carol.
    let sup = run(
        &db,
        &agent,
        "contact_filter",
        json!({
            "where": {
                "and": [
                    {"field": "has_ses_suppression", "op": "eq", "value": true},
                    {"field": "has_opt_out_guard", "op": "eq", "value": true}
                ]
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(sup["total"], 1);
    assert_eq!(sup["contacts"][0]["id"], json!(carol));
    let reasons = sup["contacts"][0]["suppression_reasons"]
        .as_array()
        .unwrap();
    assert!(reasons.contains(&json!("contact_suppressed")));
    assert!(reasons.contains(&json!("opt_out_guard")));
    assert!(reasons.contains(&json!("ses_hard_bounce")));

    // 6. History counts on Alice default to real-only (6 Twenty items; simulated action and simulated
    // reply are reported separately and excluded from headline totals until include_simulated=true).
    let alice_res = run(
        &db,
        &agent,
        "contact_filter",
        json!({
            "where": {
                "and": [
                    {"field": "channel", "op": "eq", "value": "linkedin"},
                    {"field": "subscribed_topic", "op": "eq", "value": "product"},
                    {"field": "twenty_history_count", "op": "gte", "value": 6}
                ]
            },
            "sort_by": "history_count",
            "sort_dir": "desc"
        }),
    )
    .await
    .unwrap();
    assert_eq!(alice_res["total"], 1);
    let h = &alice_res["contacts"][0]["history"];
    assert_eq!(h["actions"], 0);
    assert_eq!(h["native_events"], 0);
    assert_eq!(h["simulated_outbound"], 1);
    assert_eq!(h["simulated_replies"], 1);
    assert_eq!(h["twenty_detail_items"], 6);
    assert_eq!(h["twenty_outbound"], 3);
    assert_eq!(h["twenty_replies"], 1);
    assert_eq!(h["outbound"], 3);
    assert_eq!(h["replies"], 1);
    assert_eq!(h["total"], 6);

    // Opting into include_simulated includes Alice's simulated action and owner-simulation reply.
    let alice_sim = run(
        &db,
        &agent,
        "contact_filter",
        json!({
            "include_simulated": true,
            "where": {"field": "channel", "op": "eq", "value": "linkedin"}
        }),
    )
    .await
    .unwrap();
    assert_eq!(alice_sim["total"], 1);
    let hs = &alice_sim["contacts"][0]["history"];
    assert_eq!(hs["actions"], 1);
    assert_eq!(hs["native_events"], 1);
    assert_eq!(hs["outbound"], 4);
    assert_eq!(hs["replies"], 2);
    assert_eq!(hs["total"], 8);
}

#[sqlx::test]
async fn record_filter_compound_domains_properties_amounts_contacts_and_twenty(db: PgPool) {
    let now = Utc::now();
    let w = make_workspace(&db, "Record Filter WS").await;
    let agent = make_actor(&db, w, "Analyst", false, true).await;

    let alice = make_contact(&db, w, "Alice", "alice@acme.example", "Acme", false, now).await;
    let bob = make_contact(
        &db,
        w,
        "Bob",
        "no-email@missing.invalid",
        "Acme",
        false,
        now,
    )
    .await;
    let carol = make_contact(&db, w, "Carol", "carol@acme.example", "Acme", true, now).await;

    let acme = make_record(
        &db,
        w,
        "company",
        "Acme Corp",
        "",
        None,
        json!({"domainName": {"primaryLinkUrl": "https://acme.com"}}),
        now,
    )
    .await;
    link_record(&db, w, acme, alice).await;
    link_record(&db, w, acme, bob).await;

    let deal1 = make_record(
        &db,
        w,
        "deal",
        "Enterprise Deal",
        "proposal",
        Some(acme),
        json!({"amount": 25000, "tier": "enterprise", "twenty": {"activities_count": 4}}),
        now,
    )
    .await;
    let deal2 = make_record(
        &db,
        w,
        "deal",
        "Twenty Deal",
        "closed_won",
        Some(acme),
        json!({"source": "twenty", "amount": {"amountMicros": 50_000_000_000i64, "currencyCode": "USD"}}),
        now,
    )
    .await;
    let meeting = make_record(
        &db,
        w,
        "meeting",
        "Intro Call",
        "booked",
        None,
        json!({}),
        now,
    )
    .await;
    link_record(&db, w, deal1, alice).await;
    link_record(&db, w, deal2, carol).await;
    link_record(&db, w, meeting, bob).await;

    // Company domain matches Acme + both child deals + meeting via Bob's link to Acme.
    let by_dom = run(
        &db,
        &agent,
        "record_filter",
        json!({"company_domain": "acme.com"}),
    )
    .await
    .unwrap();
    assert_eq!(by_dom["total"], 4);

    // Amount >= 30000 extracts Twenty amountMicros (50,000.0) on deal2.
    let big = run(
        &db,
        &agent,
        "record_filter",
        json!({
            "kind": "deal",
            "where": {"field": "amount", "op": "gte", "value": 30000}
        }),
    )
    .await
    .unwrap();
    assert_eq!(big["total"], 1);
    assert_eq!(big["records"][0]["id"], json!(deal2));
    assert_eq!(big["records"][0]["amount"], 50000.0);
    assert_eq!(big["records"][0]["has_suppressed_contact"], true);

    // Compound predicate on nested property + Twenty detail history count.
    let ent = run(
        &db,
        &agent,
        "record_filter",
        json!({
            "where": {
                "and": [
                    {"field": "kind", "op": "eq", "value": "deal"},
                    {"field": "property", "property_key": "tier", "op": "eq", "value": "enterprise"},
                    {"field": "twenty_history_count", "op": "gte", "value": 4}
                ]
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(ent["total"], 1);
    assert_eq!(ent["records"][0]["id"], json!(deal1));
    assert_eq!(ent["records"][0]["history"]["twenty_detail_items"], 4);

    // Linked contact missing-email filter matches meeting (and acme company).
    let missing_contact_rec = run(
        &db,
        &agent,
        "record_filter",
        json!({
            "kind": "meeting",
            "where": {"field": "has_missing_email_contact", "op": "eq", "value": true}
        }),
    )
    .await
    .unwrap();
    assert_eq!(missing_contact_rec["total"], 1);
    assert_eq!(missing_contact_rec["records"][0]["id"], json!(meeting));
}

#[sqlx::test]
async fn reports_funnel_delivery_and_replies_with_twenty_history(db: PgPool) {
    let now = Utc::now();
    let sent_at = now - ChronoDuration::seconds(7200);
    let reply_at = now;

    let w = make_workspace(&db, "Reports WS").await;
    let owner = make_actor(&db, w, "Owner", true, true).await;
    let agent = make_actor(&db, w, "Agent", false, true).await;
    let mail_sender = make_sender(&db, w, "Primary Email", "email", "hello@sender.example").await;
    let li_sender = make_sender(&db, w, "Founder LI", "linkedin", "founder-li").await;

    let c1 = make_contact(&db, w, "C1", "c1@acme.example", "Acme", false, now).await;
    let c2 = make_contact(&db, w, "C2", "c2@acme.example", "Acme", false, now).await;
    let c3 = make_contact(&db, w, "C3", "missing+3@missing.invalid", "Beta", true, now).await;

    let (aud_id, camp_id) =
        make_audience_and_campaign(&db, w, owner.id, "Q1 Outreach", "active", &[c1, c2]).await;
    let (p1, t1) = make_plan_with_touch(
        &db,
        w,
        camp_id,
        aud_id,
        c1,
        agent.id,
        mail_sender,
        "c1@acme.example",
        true,
        sent_at,
    )
    .await;
    let (_p2, t2) = make_plan_with_touch(
        &db,
        w,
        camp_id,
        aud_id,
        c2,
        agent.id,
        mail_sender,
        "c2@acme.example",
        false,
        now,
    )
    .await;

    // Delivered simulated campaign action for c1 + held touch for c2.
    let action1: Uuid = sqlx::query_scalar(
        "INSERT INTO actions(workspace_id, actor_id, contact_id, contact_version, recipient, subject, body, status, channel, sender_id, plan_id, plan_version, touch_id, created_at) \
         VALUES($1, $2, $3, 1, 'c1@acme.example', 'Hello', 'Body', 'simulated', 'email', $4, $5, 1, $6, $7) RETURNING id",
    )
    .bind(w)
    .bind(agent.id)
    .bind(c1)
    .bind(mail_sender)
    .bind(p1)
    .bind(t1)
    .bind(sent_at)
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO touch_holds(workspace_id, touch_id, reason, since) VALUES($1, $2, 'awaiting approval', $3)",
    )
    .bind(w)
    .bind(t2)
    .bind(now)
    .execute(&db)
    .await
    .unwrap();

    // Real broadcast edition with 1 delivered (opened+clicked) and 1 bounced.
    let ed_id: Uuid = sqlx::query_scalar(
        "INSERT INTO broadcast_editions(workspace_id, actor_id, topic, subject, body_text, scheduled_at, max_recipients, recipient_count, content_sha256, status, authorized_by, authorized_at, authorized_content_sha256) \
         VALUES($1, $2, 'news', 'Update', 'Hello', $3, 100, 2, 'abc123', 'completed', $4, $3, 'abc123') RETURNING id",
    )
    .bind(w)
    .bind(agent.id)
    .bind(sent_at)
    .bind(owner.id)
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO broadcast_deliveries(workspace_id, contact_id, edition_id, contact_version, subscription_updated_at, recipient, topic, status, opened_at, clicked_at, sent_at, created_at) \
         VALUES($1, $2, $3, 1, $4, 'c1@acme.example', 'news', 'delivered', $5, $5, $4, $4), \
               ($1, $6, $3, 1, $4, 'c2@acme.example', 'news', 'bounced', NULL, NULL, $4, $4)",
    )
    .bind(w)
    .bind(c1)
    .bind(ed_id)
    .bind(sent_at)
    .bind(reply_at)
    .bind(c2)
    .execute(&db)
    .await
    .unwrap();

    // LinkedIn invitation accepted for c1.
    sqlx::query(
        "INSERT INTO linkedin_invitations(workspace_id, contact_id, contact_version, sender_id, canonical_member_id, linkedin_url, status, prepared_by_actor_id, sent_at, accepted_at, accepted_source) \
         VALUES($1, $2, 1, $3, 'ACoAAABBBCCC111', 'https://www.linkedin.com/in/c1-acme/', 'accepted', $4, $5, $6, 'owner_recorded')",
    )
    .bind(w)
    .bind(c1)
    .bind(li_sender)
    .bind(agent.id)
    .bind(sent_at)
    .bind(reply_at)
    .execute(&db)
    .await
    .unwrap();

    // Replies:
    // 1. Native reply on c1 correlated to action1 (2 hours after send).
    // 2. Twenty-sourced message.inbound on c2 (counted once as Twenty reply, NOT double counted!).
    // 3. Twenty summary event on c2 (emails_sent: 5, replies: 2).
    add_event(
        &db,
        w,
        owner.id,
        Some(c1),
        "message.inbound",
        json!({
            "source": "unipile",
            "channel": "email",
            "sender_id": mail_sender,
            "related_action_id": action1,
            "opt_out": false,
            "body": "Let us talk"
        }),
        reply_at,
    )
    .await;
    add_event(
        &db,
        w,
        owner.id,
        Some(c2),
        "message.inbound",
        json!({
            "source": "twenty",
            "channel": "email",
            "opt_out": true,
            "body": "Unsubscribe me"
        }),
        reply_at,
    )
    .await;
    add_event(
        &db,
        w,
        agent.id,
        Some(c2),
        "twenty.history",
        json!({"source": "twenty", "twenty": {"emails_sent": 5, "replies": 2}}),
        reply_at,
    )
    .await;

    // Meeting & deal linked to c1.
    let m1 = make_record(&db, w, "meeting", "Demo", "done", None, json!({}), now).await;
    let d1 = make_record(
        &db,
        w,
        "deal",
        "Q1 Deal",
        "proposal",
        None,
        json!({"amount": 15000}),
        now,
    )
    .await;
    link_record(&db, w, m1, c1).await;
    link_record(&db, w, d1, c1).await;

    // 1. Funnel report (include_simulated defaults to false; c1 still delivered via real broadcast)
    let funnel = run(&db, &agent, "report_funnel", json!({})).await.unwrap();
    assert_eq!(funnel["scope"]["include_simulated"], false);
    let stage_count = |name: &str| {
        funnel["stages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["stage"] == name)
            .unwrap()["count"]
            .as_i64()
            .unwrap()
    };
    assert_eq!(stage_count("contacts_total"), 3);
    assert_eq!(stage_count("contacts_with_email"), 2);
    assert_eq!(stage_count("contacts_reachable"), 2);
    assert_eq!(stage_count("enrolled"), 2);
    assert_eq!(stage_count("planned"), 2);
    assert_eq!(stage_count("approved"), 1);
    assert_eq!(stage_count("delivered"), 2);
    assert_eq!(stage_count("replied"), 2);
    assert_eq!(stage_count("meeting"), 1);
    assert_eq!(stage_count("deal"), 1);
    assert_eq!(funnel["breakdown"]["delivered_live_contacts"], 0);
    assert_eq!(funnel["breakdown"]["delivered_simulated_contacts"], 1);
    assert_eq!(funnel["breakdown"]["broadcast_delivered_contacts"], 1);
    assert_eq!(funnel["breakdown"]["twenty_history"]["outbound"], 5);
    assert_eq!(funnel["breakdown"]["twenty_history"]["replies"], 3);
    assert_eq!(funnel["breakdown"]["twenty_history"]["total"], 8);

    // Turning off Twenty history excludes c2's Twenty replies from funnel replied stage.
    let funnel_no_tw = run(
        &db,
        &agent,
        "report_funnel",
        json!({"include_twenty_history": false}),
    )
    .await
    .unwrap();
    let replied_no_tw = funnel_no_tw["stages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["stage"] == "replied")
        .unwrap()["count"]
        .as_i64()
        .unwrap();
    assert_eq!(replied_no_tw, 1);

    // 2. Delivery report defaults to real-only (excludes simulated action from headline totals & rates)
    let deliv = run(
        &db,
        &agent,
        "report_delivery",
        json!({"group_by": "source"}),
    )
    .await
    .unwrap();
    assert_eq!(deliv["scope"]["include_simulated"], false);
    assert_eq!(deliv["totals"]["actions_total"], 0);
    assert_eq!(deliv["totals"]["live_outbound_actions"], 0);
    assert_eq!(deliv["totals"]["simulated_total"], 1);
    assert_eq!(deliv["totals"]["simulated_confirmed"], 1);
    assert!(deliv["totals"]["confirmation_rate"].is_null());
    assert_eq!(deliv["totals"]["active_holds"], 1);
    assert_eq!(deliv["totals"]["broadcasts"]["delivered"], 1);
    assert_eq!(deliv["totals"]["broadcasts"]["bounced"], 1);
    assert_eq!(deliv["totals"]["broadcasts"]["opened"], 1);
    assert_eq!(deliv["totals"]["broadcasts"]["clicked"], 1);
    assert_eq!(deliv["totals"]["linkedin_invitations"]["accepted"], 1);
    assert_eq!(deliv["totals"]["twenty_history"]["outbound"], 5);
    assert_eq!(deliv["totals"]["combined_outbound_total"], 7);

    // Opting into include_simulated adds the simulated send to headline totals and confirmation rate.
    let deliv_sim = run(
        &db,
        &agent,
        "report_delivery",
        json!({"group_by": "source", "include_simulated": true}),
    )
    .await
    .unwrap();
    assert_eq!(deliv_sim["totals"]["actions_total"], 1);
    assert_eq!(deliv_sim["totals"]["confirmation_rate"], 1.0);
    assert_eq!(deliv_sim["totals"]["combined_outbound_total"], 8);

    // 3. Reply report (native=1, twenty=3 without double counting, avg_hours_to_reply ~ 2.0)
    let reps = run(&db, &agent, "report_replies", json!({"group_by": "source"}))
        .await
        .unwrap();
    assert_eq!(reps["totals"]["native_replies"], 1);
    assert_eq!(reps["totals"]["simulated_replies"], 0);
    assert_eq!(reps["totals"]["twenty_replies"], 3);
    assert_eq!(reps["totals"]["replies_total"], 4);
    assert_eq!(reps["totals"]["opt_out_replies"], 1);
    assert_eq!(reps["totals"]["bounces"], 1);
    assert_eq!(reps["totals"]["unique_contacts_replied"], 2);
    assert_eq!(reps["totals"]["unique_contacts_delivered"], 2);
    assert_eq!(reps["totals"]["reply_rate"], 1.0);
    let avg_hrs = reps["totals"]["avg_hours_to_reply"].as_f64().unwrap();
    assert!(
        (avg_hrs - 2.0).abs() < 0.05,
        "unexpected avg_hours: {avg_hrs}"
    );
    let _ = c3;
}

#[sqlx::test]
async fn reports_campaigns_and_pipeline_with_twenty_details(db: PgPool) {
    let now = Utc::now();
    let stale = now - ChronoDuration::seconds(30 * 86_400);

    let w = make_workspace(&db, "Campaign Pipeline WS").await;
    let owner = make_actor(&db, w, "Owner", true, true).await;
    let agent = make_actor(&db, w, "Agent", false, true).await;
    let sender = make_sender(&db, w, "Email Sim", "email", "sim@sender.example").await;

    let c1 = make_contact(&db, w, "Alpha Lead", "a@acme.example", "Acme", false, now).await;
    let c2 = make_contact(&db, w, "Beta Lead", "b@beta.example", "Beta", false, now).await;

    let (aud1, camp1) =
        make_audience_and_campaign(&db, w, owner.id, "Camp Alpha", "active", &[c1]).await;
    let (aud2, camp2) =
        make_audience_and_campaign(&db, w, owner.id, "Camp Beta", "paused", &[c2]).await;

    let (p1, t1) = make_plan_with_touch(
        &db,
        w,
        camp1,
        aud1,
        c1,
        agent.id,
        sender,
        "a@acme.example",
        true,
        now,
    )
    .await;
    let (_p2, _t2) = make_plan_with_touch(
        &db,
        w,
        camp2,
        aud2,
        c2,
        agent.id,
        sender,
        "b@beta.example",
        false,
        now,
    )
    .await;

    let alpha_action: Uuid = sqlx::query_scalar(
        "INSERT INTO actions(workspace_id, actor_id, contact_id, contact_version, recipient, subject, body, status, channel, sender_id, plan_id, plan_version, touch_id, created_at) \
         VALUES($1, $2, $3, 1, 'a@acme.example', 'Hi', 'Body', 'simulated', 'email', $4, $5, 1, $6, $7) RETURNING id",
    )
    .bind(w)
    .bind(agent.id)
    .bind(c1)
    .bind(sender)
    .bind(p1)
    .bind(t1)
    .bind(now)
    .fetch_one(&db)
    .await
    .unwrap();
    add_event(
        &db,
        w,
        owner.id,
        Some(c1),
        "message.inbound",
        json!({"source": "unipile", "channel": "email", "related_action_id": alpha_action, "body": "Yes!"}),
        now,
    )
    .await;

    // Deals & companies for pipeline report.
    let acme = make_record(
        &db,
        w,
        "company",
        "Acme",
        "",
        None,
        json!({"domain": "acme.com"}),
        now,
    )
    .await;
    let d1 = make_record(
        &db,
        w,
        "deal",
        "Fresh Proposal",
        "proposal",
        Some(acme),
        json!({"amount": 10000}),
        now,
    )
    .await;
    let d2 = make_record(
        &db,
        w,
        "deal",
        "Stale Twenty Deal",
        "proposal",
        Some(acme),
        json!({"source": "twenty", "amount": {"amountMicros": 30_000_000_000i64}, "twenty": {"notes_count": 3}}),
        stale,
    )
    .await;
    link_record(&db, w, d1, c1).await;
    link_record(&db, w, d2, c1).await;

    // 1. Campaign report sorted by replies desc with limit 1 returns Camp Alpha first.
    // Default excludes simulated deliveries from headline delivered/reply_rate while reporting them separately.
    let camps = run(
        &db,
        &agent,
        "report_campaigns",
        json!({"sort_by": "replies", "sort_dir": "desc", "limit": 1}),
    )
    .await
    .unwrap();
    assert_eq!(camps["scope"]["include_simulated"], false);
    assert_eq!(camps["summary"]["campaigns_count"], 2);
    assert_eq!(camps["campaigns"].as_array().unwrap().len(), 1);
    assert_eq!(camps["campaigns"][0]["name"], "Camp Alpha");
    assert_eq!(camps["campaigns"][0]["touches"]["delivered"], 0);
    assert_eq!(camps["campaigns"][0]["touches"]["simulated"], 1);
    assert!(camps["campaigns"][0]["engagement"]["reply_rate"].is_null());
    assert_eq!(camps["campaigns"][0]["engagement"]["replies"], 1);
    assert_eq!(camps["campaigns"][0]["engagement"]["deals"], 2);

    // Opting into include_simulated counts the simulated touch in delivered & reply_rate.
    let camps_sim = run(
        &db,
        &agent,
        "report_campaigns",
        json!({"sort_by": "replies", "sort_dir": "desc", "limit": 1, "include_simulated": true}),
    )
    .await
    .unwrap();
    assert_eq!(camps_sim["campaigns"][0]["touches"]["delivered"], 1);
    assert_eq!(camps_sim["campaigns"][0]["engagement"]["reply_rate"], 1.0);

    // 2. Pipeline report aggregates numeric + Twenty amountMicros, stale deals, and Twenty detail counts.
    let pipe = run(
        &db,
        &agent,
        "report_pipeline",
        json!({"kind": "deal", "stale_days": 14, "group_by": "company_domain"}),
    )
    .await
    .unwrap();
    assert_eq!(pipe["summary"]["record_count"], 2);
    assert_eq!(pipe["summary"]["valued_count"], 2);
    assert_eq!(pipe["summary"]["total_value"], 40000.0);
    assert_eq!(pipe["summary"]["avg_value"], 20000.0);
    assert_eq!(pipe["summary"]["stale_count"], 1);
    assert_eq!(pipe["summary"]["twenty_records"], 1);
    assert_eq!(pipe["summary"]["twenty_detail_items"], 3);
    assert_eq!(pipe["groups"][0]["group"], "acme.com");
}

#[sqlx::test]
async fn report_query_natural_language_and_typed_queries(db: PgPool) {
    let now = Utc::now();
    let w = make_workspace(&db, "NL Query WS").await;
    let owner = make_actor(&db, w, "Owner", true, true).await;
    let agent = make_actor(&db, w, "Agent", false, true).await;
    let sender = make_sender(&db, w, "Email Sim", "email", "sim@sender.example").await;

    let c1 = make_contact(
        &db,
        w,
        "C1",
        "missing+1@missing.invalid",
        "Acme",
        false,
        now,
    )
    .await;
    let c2 = make_contact(
        &db,
        w,
        "C2",
        "missing+2@missing.invalid",
        "Acme",
        false,
        now,
    )
    .await;
    let c3 = make_contact(&db, w, "C3", "c3@beta.example", "Beta", false, now).await;

    let (_aud1, camp1) =
        make_audience_and_campaign(&db, w, owner.id, "Top Campaign", "active", &[c3]).await;
    let (_aud2, camp2) =
        make_audience_and_campaign(&db, w, owner.id, "Quiet Campaign", "active", &[c1]).await;
    let _ = (camp1, camp2);

    let (aud_a, camp_a) =
        make_audience_and_campaign(&db, w, owner.id, "Winner", "active", &[c3]).await;
    let (p_a, t_a) = make_plan_with_touch(
        &db,
        w,
        camp_a,
        aud_a,
        c3,
        agent.id,
        sender,
        "c3@beta.example",
        true,
        now,
    )
    .await;
    let winner_action: Uuid = sqlx::query_scalar(
        "INSERT INTO actions(workspace_id, actor_id, contact_id, contact_version, recipient, subject, body, status, channel, sender_id, plan_id, plan_version, touch_id, created_at) \
         VALUES($1, $2, $3, 1, 'c3@beta.example', 'Hi', 'Body', 'simulated', 'email', $4, $5, 1, $6, $7) RETURNING id",
    )
    .bind(w)
    .bind(agent.id)
    .bind(c3)
    .bind(sender)
    .bind(p_a)
    .bind(t_a)
    .bind(now)
    .fetch_one(&db)
    .await
    .unwrap();
    add_event(
        &db,
        w,
        owner.id,
        Some(c3),
        "message.inbound",
        json!({"source": "unipile", "channel": "email", "related_action_id": winner_action, "body": "Count me in"}),
        now,
    )
    .await;
    add_event(
        &db,
        w,
        agent.id,
        Some(c1),
        "twenty.history",
        json!({"source": "twenty", "twenty": {"notes_count": 4}}),
        now,
    )
    .await;

    make_record(
        &db,
        w,
        "deal",
        "Big Deal",
        "negotiation",
        None,
        json!({"amount": 75000}),
        now,
    )
    .await;
    make_record(
        &db,
        w,
        "deal",
        "Small Deal",
        "discovery",
        None,
        json!({"amount": 5000}),
        now,
    )
    .await;

    // 1. Natural language: missing email by company.
    let q_miss = run(
        &db,
        &agent,
        "report_query",
        json!({"question": "How many contacts are missing email by company?"}),
    )
    .await
    .unwrap();
    assert_eq!(q_miss["plan"]["dataset"], "contacts");
    assert_eq!(q_miss["plan"]["parsed_from_question"], true);
    assert_eq!(q_miss["rows"][0]["company"], "Acme");
    assert_eq!(q_miss["rows"][0]["count"], 2);

    // 2. Natural language: deal pipeline value by stage.
    let q_pipe = run(
        &db,
        &agent,
        "report_query",
        json!({"question": "Deal pipeline value by stage"}),
    )
    .await
    .unwrap();
    assert_eq!(q_pipe["rows"][0]["stage"], "negotiation");
    assert_eq!(q_pipe["rows"][0]["total_value"], 75000.0);

    // 3. Natural language: top 1 campaigns by replies -> respects row limit and marks truncated.
    let q_camp = run(
        &db,
        &agent,
        "report_query",
        json!({"question": "Top 1 campaigns by replies"}),
    )
    .await
    .unwrap();
    assert_eq!(q_camp["row_count"], 1);
    assert_eq!(q_camp["truncated"], true);
    assert_eq!(q_camp["rows"][0]["campaign"], "Winner");
    assert_eq!(q_camp["rows"][0]["replies"], 1);

    // 4. Natural language: reply rate by channel last 30 days.
    // Simulated sends are excluded from the denominator by default; opt-in via include_simulated=true.
    let q_rep = run(
        &db,
        &agent,
        "report_query",
        json!({"question": "Show reply rate by channel last 30 days"}),
    )
    .await
    .unwrap();
    assert_eq!(q_rep["rows"][0]["channel"], "email");
    assert!(q_rep["rows"][0]["reply_rate"].is_null());

    let q_rep_sim = run(
        &db,
        &agent,
        "report_query",
        json!({
            "question": "Show reply rate by channel last 30 days",
            "include_simulated": true
        }),
    )
    .await
    .unwrap();
    assert_eq!(q_rep_sim["rows"][0]["channel"], "email");
    assert_eq!(q_rep_sim["rows"][0]["reply_rate"], 1.0);

    // 5. Natural language: funnel last 30 days.
    let q_fun = run(
        &db,
        &agent,
        "report_query",
        json!({"question": "Funnel last 30 days"}),
    )
    .await
    .unwrap();
    assert_eq!(q_fun["plan"]["dataset"], "funnel");
    assert_eq!(q_fun["rows"][0]["stage"], "contacts_total");
    assert_eq!(q_fun["rows"][0]["count"], 3);

    // 6. Natural language + Twenty history counts.
    let q_tw = run(
        &db,
        &agent,
        "report_query",
        json!({"question": "Show imported Twenty history events by event kind"}),
    )
    .await
    .unwrap();
    assert_eq!(q_tw["summary"]["twenty_history_total"], 4);

    // 7. Typed structured query without natural language.
    let q_typed = run(
        &db,
        &agent,
        "report_query",
        json!({
            "dataset": "deals",
            "group_by": ["stage"],
            "measures": [
                {"op": "count", "alias": "deal_count"},
                {"op": "sum", "field": "value", "alias": "sum_value"}
            ],
            "filters": [{"field": "amount", "op": "gte", "value": 10000}],
            "sort_by": "sum_value",
            "sort_dir": "desc",
            "limit": 10
        }),
    )
    .await
    .unwrap();
    assert_eq!(q_typed["plan"]["parsed_from_question"], false);
    assert_eq!(q_typed["row_count"], 1);
    assert_eq!(q_typed["rows"][0]["deal_count"], 1);
    assert_eq!(q_typed["rows"][0]["sum_value"], 75000.0);

    // 8. Arbitrary SQL refused end-to-end.
    assert!(
        run(
            &db,
            &agent,
            "report_query",
            json!({"question": "SELECT * FROM contacts;"})
        )
        .await
        .is_err()
    );
    let _ = c2;
}

async fn make_live_unipile_sender(
    db: &PgPool,
    w: Uuid,
    name: &str,
    channel: &str,
    address: &str,
    cred_ref: &str,
) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO sender_accounts(workspace_id, name, channel, address, provider, credential_ref, enabled, live_authorized) \
         VALUES($1, $2, $3, $4, 'unipile', $5, true, true) RETURNING id",
    )
    .bind(w)
    .bind(name)
    .bind(channel)
    .bind(address)
    .bind(cred_ref)
    .fetch_one(db)
    .await
    .unwrap()
}

#[allow(clippy::too_many_arguments)]
async fn insert_live_action(
    db: &PgPool,
    w: Uuid,
    actor_id: Uuid,
    contact_id: Uuid,
    sender_id: Uuid,
    plan_id: Uuid,
    touch_id: Uuid,
    recipient: &str,
    status: &str,
    created_at: DateTime<Utc>,
) -> Uuid {
    let action_id: Uuid = sqlx::query_scalar(
        "INSERT INTO actions(workspace_id, actor_id, contact_id, contact_version, recipient, subject, body, status, channel, sender_id, plan_id, plan_version, touch_id, created_at) \
         VALUES($1, $2, $3, 1, $4, 'Hello', 'Body', 'dispatching', 'email', $5, $6, 1, $7, $8) RETURNING id",
    )
    .bind(w)
    .bind(actor_id)
    .bind(contact_id)
    .bind(recipient)
    .bind(sender_id)
    .bind(plan_id)
    .bind(touch_id)
    .bind(created_at)
    .fetch_one(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO delivery_jobs(workspace_id, action_id, provider, last_attempt_at) \
         VALUES($1, $2, 'unipile', $3)",
    )
    .bind(w)
    .bind(action_id)
    .bind(created_at)
    .execute(db)
    .await
    .unwrap();
    sqlx::query("UPDATE actions SET status = $3 WHERE workspace_id = $1 AND id = $2")
        .bind(w)
        .bind(action_id)
        .bind(status)
        .execute(db)
        .await
        .unwrap();
    action_id
}

#[sqlx::test]
async fn simulated_sends_and_replies_excluded_by_default(db: PgPool) {
    let now = Utc::now();
    let sent_at = now - ChronoDuration::seconds(3600);
    let w = make_workspace(&db, "Live vs Sim WS").await;
    let owner = make_actor(&db, w, "Owner", true, true).await;
    let agent = make_actor(&db, w, "Agent", false, true).await;
    let live_sender = make_live_unipile_sender(
        &db,
        w,
        "Live Email",
        "email",
        "live@sender.example",
        "env:UNIPILE_LIVE_TEST_1",
    )
    .await;
    let sim_sender = make_sender(&db, w, "Sim Email", "email", "sim@sender.example").await;

    let c_live = make_contact(&db, w, "Live Lead", "live@acme.example", "Acme", false, now).await;
    let c_sim = make_contact(&db, w, "Sim Lead", "sim@acme.example", "Acme", false, now).await;
    let c_non_out = make_contact(
        &db,
        w,
        "No Outbound",
        "noout@acme.example",
        "Acme",
        false,
        now,
    )
    .await;

    let (aud, camp) = make_audience_and_campaign(
        &db,
        w,
        owner.id,
        "Mixed Camp",
        "active",
        &[c_live, c_sim, c_non_out],
    )
    .await;
    let (p_live, t_live) = make_plan_with_touch(
        &db,
        w,
        camp,
        aud,
        c_live,
        agent.id,
        live_sender,
        "live@acme.example",
        true,
        sent_at,
    )
    .await;
    let (p_sim, t_sim) = make_plan_with_touch(
        &db,
        w,
        camp,
        aud,
        c_sim,
        agent.id,
        sim_sender,
        "sim@acme.example",
        true,
        sent_at,
    )
    .await;
    let (p_fail, t_fail) = make_plan_with_touch(
        &db,
        w,
        camp,
        aud,
        c_non_out,
        agent.id,
        sim_sender,
        "noout@acme.example",
        true,
        sent_at,
    )
    .await;

    // 1 live delivered action, 1 simulated action, 1 failed touch action, plus pending/rejected/cancelled one-offs.
    let act_live = insert_live_action(
        &db,
        w,
        agent.id,
        c_live,
        live_sender,
        p_live,
        t_live,
        "live@acme.example",
        "delivered",
        sent_at,
    )
    .await;
    let act_sim: Uuid = sqlx::query_scalar(
        "INSERT INTO actions(workspace_id, actor_id, contact_id, contact_version, recipient, subject, body, status, channel, sender_id, plan_id, plan_version, touch_id, created_at) \
         VALUES($1, $2, $3, 1, 'sim@acme.example', 'Hi', 'Body', 'simulated', 'email', $4, $5, 1, $6, $7) RETURNING id",
    )
    .bind(w)
    .bind(agent.id)
    .bind(c_sim)
    .bind(sim_sender)
    .bind(p_sim)
    .bind(t_sim)
    .bind(sent_at)
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO actions(workspace_id, actor_id, contact_id, contact_version, recipient, subject, body, status, channel, sender_id, plan_id, plan_version, touch_id, created_at) \
         VALUES($1, $2, $3, 1, 'noout@acme.example', 'Hi', 'Body', 'failed', 'email', $4, $5, 1, $6, $7)",
    )
    .bind(w)
    .bind(agent.id)
    .bind(c_non_out)
    .bind(sim_sender)
    .bind(p_fail)
    .bind(t_fail)
    .bind(sent_at)
    .execute(&db)
    .await
    .unwrap();
    for st in ["pending", "rejected", "cancelled"] {
        sqlx::query(
            "INSERT INTO actions(workspace_id, actor_id, contact_id, contact_version, recipient, subject, body, status, channel, created_at) \
             VALUES($1, $2, $3, 1, 'noout@acme.example', 'Hi', 'Body', $4, 'email', $5)",
        )
        .bind(w)
        .bind(agent.id)
        .bind(c_non_out)
        .bind(st)
        .bind(sent_at)
        .execute(&db)
        .await
        .unwrap();
    }

    // 1 real reply on c_live + 1 simulated opt-out reply ("owner simulation") on c_sim.
    add_event(
        &db,
        w,
        owner.id,
        Some(c_live),
        "message.inbound",
        json!({
            "source": "unipile",
            "channel": "email",
            "sender_id": live_sender,
            "related_action_id": act_live,
            "opt_out": false,
            "body": "Real reply"
        }),
        now,
    )
    .await;
    add_event(
        &db,
        w,
        owner.id,
        Some(c_sim),
        "message.inbound",
        json!({
            "source": "owner simulation",
            "channel": "email",
            "sender_id": sim_sender,
            "related_action_id": act_sim,
            "opt_out": true,
            "body": "Simulated unsubscribe"
        }),
        now,
    )
    .await;

    // report_delivery: default real-only excludes simulated, pending, rejected, cancelled, failed from combined_outbound_total.
    let deliv = run(&db, &agent, "report_delivery", json!({}))
        .await
        .unwrap();
    assert_eq!(deliv["totals"]["delivered_live"], 1);
    assert_eq!(deliv["totals"]["simulated_total"], 1);
    assert_eq!(deliv["totals"]["simulated_confirmed"], 1);
    assert_eq!(deliv["totals"]["live_outbound_actions"], 1);
    assert_eq!(deliv["totals"]["actions_total"], 5);
    assert_eq!(deliv["totals"]["confirmation_rate"], 0.5);
    assert_eq!(deliv["totals"]["failure_rate"], 0.5);
    assert_eq!(deliv["totals"]["combined_outbound_total"], 1);

    let deliv_sim = run(
        &db,
        &agent,
        "report_delivery",
        json!({"include_simulated": true}),
    )
    .await
    .unwrap();
    assert_eq!(deliv_sim["totals"]["actions_total"], 6);
    assert_eq!(deliv_sim["totals"]["confirmation_rate"], 0.6667);
    assert_eq!(deliv_sim["totals"]["combined_outbound_total"], 2);

    // report_replies: default excludes owner simulation reply and its opt-out, while reporting simulated_replies separately.
    let reps = run(&db, &agent, "report_replies", json!({})).await.unwrap();
    assert_eq!(reps["totals"]["native_replies"], 1);
    assert_eq!(reps["totals"]["simulated_replies"], 1);
    assert_eq!(reps["totals"]["replies_total"], 1);
    assert_eq!(reps["totals"]["opt_out_replies"], 0);
    assert_eq!(reps["totals"]["unique_contacts_replied"], 1);
    assert_eq!(reps["totals"]["unique_contacts_delivered"], 1);
    assert_eq!(reps["totals"]["reply_rate"], 1.0);

    let reps_sim = run(
        &db,
        &agent,
        "report_replies",
        json!({"include_simulated": true}),
    )
    .await
    .unwrap();
    assert_eq!(reps_sim["totals"]["replies_total"], 2);
    assert_eq!(reps_sim["totals"]["opt_out_replies"], 1);
    assert_eq!(reps_sim["totals"]["unique_contacts_replied"], 2);
    assert_eq!(reps_sim["totals"]["unique_contacts_delivered"], 2);
    assert_eq!(reps_sim["totals"]["reply_rate"], 1.0);

    // report_funnel: default excludes simulated send and simulated reply.
    let funnel = run(&db, &agent, "report_funnel", json!({})).await.unwrap();
    let f_stage = |res: &Value, name: &str| {
        res["stages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["stage"] == name)
            .unwrap()["count"]
            .as_i64()
            .unwrap()
    };
    assert_eq!(f_stage(&funnel, "delivered"), 1);
    assert_eq!(f_stage(&funnel, "replied"), 1);
    assert_eq!(funnel["breakdown"]["delivered_simulated_contacts"], 1);
    assert_eq!(funnel["breakdown"]["simulated_replied_contacts"], 1);

    let funnel_sim = run(
        &db,
        &agent,
        "report_funnel",
        json!({"include_simulated": true}),
    )
    .await
    .unwrap();
    assert_eq!(f_stage(&funnel_sim, "delivered"), 2);
    assert_eq!(f_stage(&funnel_sim, "replied"), 2);

    // report_campaigns: default excludes simulated delivery and simulated reply/opt-out.
    let camps = run(&db, &agent, "report_campaigns", json!({}))
        .await
        .unwrap();
    assert_eq!(camps["campaigns"][0]["touches"]["delivered"], 1);
    assert_eq!(camps["campaigns"][0]["touches"]["simulated"], 1);
    assert_eq!(
        camps["campaigns"][0]["touches"]["unique_contacts_delivered"],
        1
    );
    assert_eq!(camps["campaigns"][0]["engagement"]["replies"], 1);
    assert_eq!(camps["campaigns"][0]["engagement"]["simulated_replies"], 1);
    assert_eq!(camps["campaigns"][0]["engagement"]["opt_outs"], 0);
    assert_eq!(camps["campaigns"][0]["engagement"]["reply_rate"], 1.0);

    let camps_sim = run(
        &db,
        &agent,
        "report_campaigns",
        json!({"include_simulated": true}),
    )
    .await
    .unwrap();
    assert_eq!(camps_sim["campaigns"][0]["touches"]["delivered"], 2);
    assert_eq!(camps_sim["campaigns"][0]["engagement"]["replies"], 2);
    assert_eq!(camps_sim["campaigns"][0]["engagement"]["opt_outs"], 1);

    // contact_filter activity_window: outbound matches only live accepted/delivered (not simulated/pending/failed);
    // reply excludes owner simulation by default.
    let cf_out = run(
        &db,
        &agent,
        "contact_filter",
        json!({"activity_window": {"last_days": 7, "kinds": ["outbound"]}}),
    )
    .await
    .unwrap();
    assert_eq!(cf_out["total"], 1);
    assert_eq!(cf_out["contacts"][0]["id"], json!(c_live));

    let cf_out_sim = run(
        &db,
        &agent,
        "contact_filter",
        json!({
            "include_simulated": true,
            "activity_window": {"last_days": 7, "kinds": ["outbound"]}
        }),
    )
    .await
    .unwrap();
    assert_eq!(cf_out_sim["total"], 2);

    let cf_rep = run(
        &db,
        &agent,
        "contact_filter",
        json!({"activity_window": {"last_days": 7, "kinds": ["reply"]}}),
    )
    .await
    .unwrap();
    assert_eq!(cf_rep["total"], 1);
    assert_eq!(cf_rep["contacts"][0]["id"], json!(c_live));

    let cf_rep_sim = run(
        &db,
        &agent,
        "contact_filter",
        json!({
            "include_simulated": true,
            "activity_window": {"last_days": 7, "kinds": ["reply"]}
        }),
    )
    .await
    .unwrap();
    assert_eq!(cf_rep_sim["total"], 2);

    // report_query: funnel, deliveries, replies, plans, contacts all default to real-only.
    let rq_funnel = run(&db, &agent, "report_query", json!({"dataset": "funnel"}))
        .await
        .unwrap();
    let rq_stage = |res: &Value, name: &str| {
        res["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["stage"] == name)
            .unwrap()["count"]
            .as_i64()
            .unwrap()
    };
    assert_eq!(rq_stage(&rq_funnel, "delivered"), 1);
    assert_eq!(rq_stage(&rq_funnel, "replied"), 1);

    let rq_funnel_sim = run(
        &db,
        &agent,
        "report_query",
        json!({"dataset": "funnel", "include_simulated": true}),
    )
    .await
    .unwrap();
    assert_eq!(rq_stage(&rq_funnel_sim, "delivered"), 2);
    assert_eq!(rq_stage(&rq_funnel_sim, "replied"), 2);

    let rq_deliv = run(
        &db,
        &agent,
        "report_query",
        json!({
            "dataset": "deliveries",
            "measures": [{"op": "sum", "field": "delivered", "alias": "delivered"}]
        }),
    )
    .await
    .unwrap();
    assert_eq!(rq_deliv["rows"][0]["delivered"], 1);

    let rq_rep = run(
        &db,
        &agent,
        "report_query",
        json!({
            "dataset": "replies",
            "measures": [
                {"op": "count", "alias": "replies"},
                {"op": "sum", "field": "opt_outs", "alias": "opt_outs"}
            ]
        }),
    )
    .await
    .unwrap();
    assert_eq!(rq_rep["rows"][0]["replies"], 1);
    assert_eq!(rq_rep["rows"][0]["opt_outs"], 0);

    let rq_plans = run(
        &db,
        &agent,
        "report_query",
        json!({
            "dataset": "plans",
            "measures": [{"op": "sum", "field": "delivered", "alias": "delivered"}]
        }),
    )
    .await
    .unwrap();
    assert_eq!(rq_plans["rows"][0]["delivered"], 1);

    let rq_plans_sim = run(
        &db,
        &agent,
        "report_query",
        json!({
            "dataset": "plans",
            "include_simulated": true,
            "measures": [{"op": "sum", "field": "delivered", "alias": "delivered"}]
        }),
    )
    .await
    .unwrap();
    assert_eq!(rq_plans_sim["rows"][0]["delivered"], 2);
}

#[sqlx::test]
async fn filters_dates_bounces_campaign_attribution_and_funnel_validation(db: PgPool) {
    let now = Utc::now();
    let recent = now - ChronoDuration::seconds(3600);
    let old_twenty = now - ChronoDuration::seconds(60 * 86_400);

    let w = make_workspace(&db, "Blocker 3 WS").await;
    let owner = make_actor(&db, w, "Owner", true, true).await;
    let agent = make_actor(&db, w, "Agent", false, true).await;
    let sender1 = make_live_unipile_sender(
        &db,
        w,
        "Live Sender 1",
        "email",
        "s1@sender.example",
        "env:UNIPILE_B3_1",
    )
    .await;
    let sender2 = make_live_unipile_sender(
        &db,
        w,
        "Live Sender 2",
        "email",
        "s2@sender.example",
        "env:UNIPILE_B3_2",
    )
    .await;

    let c_shared = make_contact(
        &db,
        w,
        "Shared Contact",
        "shared@acme.example",
        "Acme",
        false,
        now,
    )
    .await;

    let (aud1, camp1) =
        make_audience_and_campaign(&db, w, owner.id, "Camp One", "active", &[c_shared]).await;
    let (aud2, camp2) =
        make_audience_and_campaign(&db, w, owner.id, "Camp Two", "active", &[c_shared]).await;
    let (p1, t1) = make_plan_with_touch(
        &db,
        w,
        camp1,
        aud1,
        c_shared,
        agent.id,
        sender1,
        "shared@acme.example",
        true,
        recent,
    )
    .await;
    let (p2, t2) = make_plan_with_touch(
        &db,
        w,
        camp2,
        aud2,
        c_shared,
        agent.id,
        sender2,
        "shared@acme.example",
        true,
        recent,
    )
    .await;

    let act1 = insert_live_action(
        &db,
        w,
        agent.id,
        c_shared,
        sender1,
        p1,
        t1,
        "shared@acme.example",
        "delivered",
        recent,
    )
    .await;
    let _act2 = insert_live_action(
        &db,
        w,
        agent.id,
        c_shared,
        sender2,
        p2,
        t2,
        "shared@acme.example",
        "delivered",
        recent,
    )
    .await;

    // Broadcast bounce.
    let ed_id: Uuid = sqlx::query_scalar(
        "INSERT INTO broadcast_editions(workspace_id, actor_id, topic, subject, body_text, scheduled_at, max_recipients, recipient_count, content_sha256, status, authorized_by, authorized_at, authorized_content_sha256) \
         VALUES($1, $2, 'news', 'Update', 'Hello', $3, 100, 1, 'def456', 'completed', $4, $3, 'def456') RETURNING id",
    )
    .bind(w)
    .bind(agent.id)
    .bind(recent)
    .bind(owner.id)
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO broadcast_deliveries(workspace_id, contact_id, edition_id, contact_version, subscription_updated_at, recipient, topic, status, sent_at, created_at) \
         VALUES($1, $2, $3, 1, $4, 'shared@acme.example', 'news', 'bounced', $4, $4)",
    )
    .bind(w)
    .bind(c_shared)
    .bind(ed_id)
    .bind(recent)
    .execute(&db)
    .await
    .unwrap();

    // Undated Twenty record counter (10 outbound, 5 replies, 2 meetings) linked to c_shared.
    let tw_company = make_record(
        &db,
        w,
        "company",
        "Acme Twenty",
        "",
        None,
        json!({"source": "twenty", "twenty": {"emails_sent": 10, "replies": 5, "meetings": 2}}),
        old_twenty,
    )
    .await;
    link_record(&db, w, tw_company, c_shared).await;

    // Recent Twenty event (4 outbound, 1 reply) + un-backdated Twenty event whose original timestamp was 60 days ago.
    add_event(
        &db,
        w,
        agent.id,
        Some(c_shared),
        "twenty.history",
        json!({"source": "twenty", "twenty": {"emails_sent": 4, "replies": 1}}),
        recent,
    )
    .await;
    add_event(
        &db,
        w,
        agent.id,
        Some(c_shared),
        "twenty.history",
        json!({
            "source": "twenty",
            "twenty_created_at": old_twenty.to_rfc3339(),
            "twenty": {"emails_sent": 9, "replies": 3}
        }),
        now,
    )
    .await;

    // Pre-campaign unattributed reply (must NOT credit Camp One or Camp Two) + reply attributed strictly to act1 (Camp One).
    add_event(
        &db,
        w,
        owner.id,
        Some(c_shared),
        "message.inbound",
        json!({"source": "unipile", "channel": "email", "body": "Unattributed old reply"}),
        recent,
    )
    .await;
    add_event(
        &db,
        w,
        owner.id,
        Some(c_shared),
        "message.inbound",
        json!({
            "source": "unipile",
            "channel": "email",
            "sender_id": sender1,
            "related_action_id": act1,
            "body": "Reply to Camp One"
        }),
        now,
    )
    .await;

    // Bounces on email (Camp One / sender1) and linkedin (sender2).
    add_event(
        &db,
        w,
        owner.id,
        Some(c_shared),
        "message.bounced",
        json!({
            "source": "unipile",
            "channel": "email",
            "sender_id": sender1,
            "related_action_id": act1
        }),
        now,
    )
    .await;
    add_event(
        &db,
        w,
        owner.id,
        Some(c_shared),
        "message.bounced",
        json!({
            "source": "unipile",
            "channel": "linkedin",
            "sender_id": sender2
        }),
        now,
    )
    .await;

    // 1. report_delivery respects tw_enabled when filtered by campaign, sender, provider, or source.
    let deliv_camp1 = run(
        &db,
        &agent,
        "report_delivery",
        json!({"campaign_id": camp1}),
    )
    .await
    .unwrap();
    assert_eq!(deliv_camp1["totals"]["combined_outbound_total"], 1);
    assert_eq!(deliv_camp1["totals"]["twenty_history"]["outbound"], 0);

    let deliv_sender1 = run(
        &db,
        &agent,
        "report_delivery",
        json!({"sender_id": sender1}),
    )
    .await
    .unwrap();
    assert_eq!(deliv_sender1["totals"]["combined_outbound_total"], 1);

    let deliv_unipile = run(
        &db,
        &agent,
        "report_delivery",
        json!({"provider": "unipile"}),
    )
    .await
    .unwrap();
    assert_eq!(deliv_unipile["totals"]["combined_outbound_total"], 2);

    let deliv_src_camp = run(
        &db,
        &agent,
        "report_delivery",
        json!({"source": "campaign"}),
    )
    .await
    .unwrap();
    assert_eq!(deliv_src_camp["totals"]["combined_outbound_total"], 2);

    // 2. Date-bounded report_delivery excludes undated record counters (10) AND 60-day-old twenty_created_at (9).
    let deliv_7d = run(
        &db,
        &agent,
        "report_delivery",
        json!({"date_range": {"preset": "last_7_days"}}),
    )
    .await
    .unwrap();
    assert_eq!(deliv_7d["totals"]["twenty_history"]["record_items"], 0);
    assert_eq!(deliv_7d["totals"]["twenty_history"]["outbound"], 4);
    assert_eq!(deliv_7d["totals"]["combined_outbound_total"], 7);

    let deliv_all = run(
        &db,
        &agent,
        "report_delivery",
        json!({"date_range": {"preset": "all_time"}}),
    )
    .await
    .unwrap();
    assert_eq!(deliv_all["totals"]["twenty_history"]["outbound"], 23);

    // 3. report_replies applies filters to bounces and excludes undated record counters on last_7_days.
    let rep_7d = run(
        &db,
        &agent,
        "report_replies",
        json!({"date_range": {"preset": "last_7_days"}}),
    )
    .await
    .unwrap();
    assert_eq!(rep_7d["totals"]["twenty_replies"], 1);
    assert_eq!(rep_7d["totals"]["bounces"], 3);

    let rep_li = run(
        &db,
        &agent,
        "report_replies",
        json!({"channel": "linkedin"}),
    )
    .await
    .unwrap();
    assert_eq!(rep_li["totals"]["bounces"], 1);

    let rep_email = run(&db, &agent, "report_replies", json!({"channel": "email"}))
        .await
        .unwrap();
    assert_eq!(rep_email["totals"]["bounces"], 2);

    let rep_unipile = run(&db, &agent, "report_replies", json!({"source": "unipile"}))
        .await
        .unwrap();
    assert_eq!(rep_unipile["totals"]["bounces"], 2);

    let rep_bcast = run(
        &db,
        &agent,
        "report_replies",
        json!({"source": "broadcast"}),
    )
    .await
    .unwrap();
    assert_eq!(rep_bcast["totals"]["bounces"], 1);

    let rep_camp1 = run(&db, &agent, "report_replies", json!({"campaign_id": camp1}))
        .await
        .unwrap();
    assert_eq!(rep_camp1["totals"]["replies_total"], 1);
    assert_eq!(rep_camp1["totals"]["bounces"], 1);

    let rep_camp2 = run(&db, &agent, "report_replies", json!({"campaign_id": camp2}))
        .await
        .unwrap();
    assert_eq!(rep_camp2["totals"]["replies_total"], 0);
    assert_eq!(rep_camp2["totals"]["bounces"], 0);

    let rep_sender1 = run(&db, &agent, "report_replies", json!({"sender_id": sender1}))
        .await
        .unwrap();
    assert_eq!(rep_sender1["totals"]["bounces"], 1);

    // 4. Date-bounded report_funnel excludes undated Twenty record counters (meetings=2).
    let funnel_7d = run(
        &db,
        &agent,
        "report_funnel",
        json!({"date_range": {"preset": "last_7_days"}}),
    )
    .await
    .unwrap();
    let stage_cnt = |res: &Value, name: &str| {
        res["stages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["stage"] == name)
            .unwrap()["count"]
            .as_i64()
            .unwrap()
    };
    assert_eq!(funnel_7d["breakdown"]["twenty_history"]["record_items"], 0);
    assert_eq!(stage_cnt(&funnel_7d, "meeting"), 0);

    let funnel_all = run(&db, &agent, "report_funnel", json!({})).await.unwrap();
    assert_eq!(stage_cnt(&funnel_all, "meeting"), 1);

    // 5. report_campaigns attributes replies strictly via related_action_id and deduplicates summary unique contacts.
    let camps = run(
        &db,
        &agent,
        "report_campaigns",
        json!({"sort_by": "name", "sort_dir": "asc"}),
    )
    .await
    .unwrap();
    let camp_arr = camps["campaigns"].as_array().unwrap();
    assert_eq!(camp_arr.len(), 2);
    assert_eq!(camp_arr[0]["name"], "Camp One");
    assert_eq!(camp_arr[0]["engagement"]["replies"], 1);
    assert_eq!(camp_arr[0]["engagement"]["bounces"], 1);
    assert_eq!(camp_arr[0]["engagement"]["reply_rate"], 1.0);
    assert_eq!(camp_arr[1]["name"], "Camp Two");
    assert_eq!(camp_arr[1]["engagement"]["replies"], 0);
    assert_eq!(camp_arr[1]["engagement"]["bounces"], 0);
    assert_eq!(camp_arr[1]["engagement"]["reply_rate"], 0.0);
    assert_eq!(camps["summary"]["unique_contacts_delivered"], 1);
    assert_eq!(camps["summary"]["unique_contacts_replied"], 1);
    assert_eq!(camps["summary"]["reply_rate"], 1.0);

    // 6. report_query Campaigns also attributes strictly and deduplicates unique contacts across groups & summary.
    let rq_camp = run(
        &db,
        &agent,
        "report_query",
        json!({
            "dataset": "campaigns",
            "group_by": ["status"],
            "measures": [
                {"op": "count", "alias": "campaigns"},
                {"op": "sum", "field": "replies", "alias": "replies"},
                {"op": "rate", "field": "reply_rate", "alias": "reply_rate"}
            ]
        }),
    )
    .await
    .unwrap();
    assert_eq!(rq_camp["rows"][0]["campaigns"], 2);
    assert_eq!(rq_camp["rows"][0]["replies"], 1);
    assert_eq!(rq_camp["rows"][0]["reply_rate"], 1.0);
    assert_eq!(rq_camp["summary"]["totals"]["reply_rate"], 1.0);

    // 7. report_query Funnel rejects unsupported filter fields, non-eq ops, and non-string values.
    assert!(
        run(
            &db,
            &agent,
            "report_query",
            json!({
                "dataset": "funnel",
                "filters": [{"field": "status", "op": "eq", "value": "active"}]
            })
        )
        .await
        .is_err()
    );
    assert!(
        run(
            &db,
            &agent,
            "report_query",
            json!({
                "dataset": "funnel",
                "filters": [{"field": "channel", "op": "neq", "value": "email"}]
            })
        )
        .await
        .is_err()
    );
    assert!(
        run(
            &db,
            &agent,
            "report_query",
            json!({
                "dataset": "funnel",
                "filters": [{"field": "channel", "op": "eq", "value": 123}]
            })
        )
        .await
        .is_err()
    );
}

#[sqlx::test]
async fn bounded_reports_on_157k_events_and_19k_contacts(db: PgPool) {
    let now = Utc::now();
    let w = make_workspace(&db, "Volume 157K WS").await;
    let agent = make_actor(&db, w, "Analyst", false, true).await;

    // 1. Verify open_read_tx sets transaction-local statement_timeout to 12 seconds.
    {
        let mut tx = open_read_tx(&db, &agent).await.unwrap();
        let timeout_secs: f64 = sqlx::query_scalar(
            "SELECT EXTRACT(EPOCH FROM pg_catalog.current_setting('statement_timeout')::interval)::double precision",
        )
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        assert!(
            (timeout_secs - 12.0).abs() < 0.01,
            "unexpected statement_timeout: {timeout_secs}"
        );
        tx.commit().await.unwrap();
    }

    // 2. Bulk-seed 19,000 contacts, 1,000 deal records, and 157,000 events.
    sqlx::query(
        "INSERT INTO contacts(workspace_id, name, email, company, updated_at) \
         SELECT $1, 'Vol Contact ' || g, 'vol' || g || '@volume.example', 'VolCo ' || (g % 100), $2 - ((g % 60) * interval '1 day') \
         FROM generate_series(1, 19000) AS g",
    )
    .bind(w)
    .bind(now)
    .execute(&db)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO records(workspace_id, kind, title, stage, properties, created_at, updated_at) \
         SELECT $1, 'deal', 'Vol Deal ' || g, CASE WHEN g % 2 = 0 THEN 'proposal' ELSE 'discovery' END, \
                jsonb_build_object('amount', (g % 50) * 1000), $2 - ((g % 30) * interval '1 day'), $2 - ((g % 30) * interval '1 day') \
         FROM generate_series(1, 1000) AS g",
    )
    .bind(w)
    .bind(now)
    .execute(&db)
    .await
    .unwrap();

    sqlx::query(
        r#"WITH c AS (
            SELECT array_agg(id ORDER BY id) AS ids FROM contacts WHERE workspace_id = $1
        ),
        r AS (
            SELECT array_agg(id ORDER BY id) AS ids FROM records WHERE workspace_id = $1
        )
        INSERT INTO events(workspace_id, actor_id, contact_id, kind, detail, created_at)
        SELECT
            $1,
            $2,
            c.ids[((g - 1) % 19000) + 1],
            CASE
                WHEN g % 25 = 0 THEN 'message.inbound'
                WHEN g % 10 = 0 THEN 'twenty.history'
                ELSE 'memory.added'
            END,
            CASE
                WHEN g % 25 = 0 THEN jsonb_build_object('source', 'unipile', 'channel', 'email', 'body', 'Reply ' || g)
                WHEN g % 10 = 0 THEN jsonb_build_object('source', 'twenty', 'twenty', jsonb_build_object('emails_sent', 1, 'notes', 1))
                WHEN g % 100 = 1 THEN jsonb_build_object('id', (r.ids[((g / 100) % 1000) + 1])::text, 'source', 'comet')
                WHEN g % 100 = 2 THEN jsonb_build_object('record_id', (r.ids[((g / 100) % 1000) + 1])::text, 'source', 'comet')
                ELSE jsonb_build_object('source', 'agent', 'text', 'Note ' || g)
            END,
            $3 - ((g % 30) * interval '1 day')
        FROM generate_series(1, 157000) AS g
        CROSS JOIN c
        CROSS JOIN r"#,
    )
    .bind(w)
    .bind(agent.id)
    .bind(now)
    .execute(&db)
    .await
    .unwrap();

    sqlx::query("ANALYZE contacts").execute(&db).await.unwrap();
    sqlx::query("ANALYZE records").execute(&db).await.unwrap();
    sqlx::query("ANALYZE events").execute(&db).await.unwrap();

    // 3. Exercise every previously quadratic query at 157K events / 19K contacts / 1K records.
    for kind in ["any", "outbound", "reply", "twenty"] {
        let cf = run(
            &db,
            &agent,
            "contact_filter",
            json!({
                "activity_window": {"last_days": 7, "kinds": [kind]},
                "limit": 10
            }),
        )
        .await
        .unwrap();
        assert!(
            cf["total"].as_i64().unwrap() > 0,
            "expected matches for contact_filter activity_window kind={kind}"
        );
    }

    let rf = run(
        &db,
        &agent,
        "record_filter",
        json!({
            "kind": "deal",
            "activity_window": {"last_days": 7, "kinds": ["any"]},
            "limit": 10
        }),
    )
    .await
    .unwrap();
    assert!(rf["total"].as_i64().unwrap() > 0);

    let funnel = run(
        &db,
        &agent,
        "report_funnel",
        json!({"date_range": {"preset": "last_7_days"}}),
    )
    .await
    .unwrap();
    assert_eq!(funnel["stages"][0]["count"], 19000);

    let deliv = run(
        &db,
        &agent,
        "report_delivery",
        json!({"date_range": {"preset": "last_7_days"}}),
    )
    .await
    .unwrap();
    assert!(
        deliv["totals"]["twenty_history"]["outbound"]
            .as_i64()
            .unwrap()
            > 0
    );

    let reps = run(
        &db,
        &agent,
        "report_replies",
        json!({"date_range": {"preset": "last_7_days"}}),
    )
    .await
    .unwrap();
    assert!(reps["totals"]["native_replies"].as_i64().unwrap() > 0);

    let camps = run(&db, &agent, "report_campaigns", json!({}))
        .await
        .unwrap();
    assert_eq!(camps["summary"]["campaigns_count"], 0);

    let pipe = run(&db, &agent, "report_pipeline", json!({"kind": "deal"}))
        .await
        .unwrap();
    assert_eq!(pipe["summary"]["record_count"], 1000);

    let rq_deals = run(
        &db,
        &agent,
        "report_query",
        json!({"question": "Deal pipeline value by stage"}),
    )
    .await
    .unwrap();
    assert_eq!(rq_deals["summary"]["matched_rows"], 1000);

    let rq_contacts = run(
        &db,
        &agent,
        "report_query",
        json!({"dataset": "contacts", "group_by": ["company"], "limit": 5}),
    )
    .await
    .unwrap();
    assert_eq!(rq_contacts["summary"]["matched_rows"], 19000);
}

#[sqlx::test]
async fn report_query_deliveries_rate_uses_attempted_weight_and_excludes_twenty_confirmed(
    db: PgPool,
) {
    let now = Utc::now();
    let sent_at = now - ChronoDuration::seconds(3600);
    let w = make_workspace(&db, "Delivery Rate Denominator WS").await;
    let owner = make_actor(&db, w, "Owner", true, true).await;
    let agent = make_actor(&db, w, "Agent", false, true).await;
    let live_sender = make_live_unipile_sender(
        &db,
        w,
        "Live Email",
        "email",
        "live-rate@sender.example",
        "env:UNIPILE_DELIV_RATE_1",
    )
    .await;
    let sim_sender = make_sender(&db, w, "Sim Email", "email", "sim-rate@sender.example").await;

    let c1 = make_contact(&db, w, "C1", "c1@rate.example", "Acme", false, now).await;
    let c2 = make_contact(&db, w, "C2", "c2@rate.example", "Acme", false, now).await;
    let c3 = make_contact(&db, w, "C3", "c3@rate.example", "Acme", false, now).await;
    let c4 = make_contact(&db, w, "C4", "c4@rate.example", "Acme", false, now).await;

    let (aud, camp) =
        make_audience_and_campaign(&db, w, owner.id, "Rate Camp", "active", &[c1, c2, c4]).await;
    let (p1, t1) = make_plan_with_touch(
        &db,
        w,
        camp,
        aud,
        c1,
        agent.id,
        live_sender,
        "c1@rate.example",
        true,
        sent_at,
    )
    .await;
    let (p2, t2) = make_plan_with_touch(
        &db,
        w,
        camp,
        aud,
        c2,
        agent.id,
        sim_sender,
        "c2@rate.example",
        true,
        sent_at,
    )
    .await;
    let (p4, t4) = make_plan_with_touch(
        &db,
        w,
        camp,
        aud,
        c4,
        agent.id,
        sim_sender,
        "c4@rate.example",
        true,
        sent_at,
    )
    .await;

    // 1 live delivered action, 1 failed touch action, 1 pending one-off action, 1 simulated touch action.
    let _act_live = insert_live_action(
        &db,
        w,
        agent.id,
        c1,
        live_sender,
        p1,
        t1,
        "c1@rate.example",
        "delivered",
        sent_at,
    )
    .await;
    sqlx::query(
        "INSERT INTO actions(workspace_id, actor_id, contact_id, contact_version, recipient, subject, body, status, channel, sender_id, plan_id, plan_version, touch_id, created_at) \
         VALUES($1, $2, $3, 1, 'c2@rate.example', 'Hi', 'Body', 'failed', 'email', $4, $5, 1, $6, $7)",
    )
    .bind(w)
    .bind(agent.id)
    .bind(c2)
    .bind(sim_sender)
    .bind(p2)
    .bind(t2)
    .bind(sent_at)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO actions(workspace_id, actor_id, contact_id, contact_version, recipient, subject, body, status, channel, created_at) \
         VALUES($1, $2, $3, 1, 'c3@rate.example', 'Hi', 'Body', 'pending', 'email', $4)",
    )
    .bind(w)
    .bind(agent.id)
    .bind(c3)
    .bind(sent_at)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO actions(workspace_id, actor_id, contact_id, contact_version, recipient, subject, body, status, channel, sender_id, plan_id, plan_version, touch_id, created_at) \
         VALUES($1, $2, $3, 1, 'c4@rate.example', 'Hi', 'Body', 'simulated', 'email', $4, $5, 1, $6, $7)",
    )
    .bind(w)
    .bind(agent.id)
    .bind(c4)
    .bind(sim_sender)
    .bind(p4)
    .bind(t4)
    .bind(sent_at)
    .execute(&db)
    .await
    .unwrap();

    // Broadcast edition with 1 delivered, 1 bounced, and 2 unsent (queued + skipped) rows.
    let ed_id: Uuid = sqlx::query_scalar(
        "INSERT INTO broadcast_editions(workspace_id, actor_id, topic, subject, body_text, scheduled_at, max_recipients, recipient_count, content_sha256, status, authorized_by, authorized_at, authorized_content_sha256) \
         VALUES($1, $2, 'news', 'Update', 'Hello', $3, 100, 4, 'rate123', 'completed', $4, $3, 'rate123') RETURNING id",
    )
    .bind(w)
    .bind(agent.id)
    .bind(sent_at)
    .bind(owner.id)
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO broadcast_deliveries(workspace_id, contact_id, edition_id, contact_version, subscription_updated_at, recipient, topic, status, sent_at, created_at) \
         VALUES($1, $2, $3, 1, $4, 'c1@rate.example', 'news', 'delivered', $4, $4), \
               ($1, $5, $3, 1, $4, 'c2@rate.example', 'news', 'bounced', $4, $4), \
               ($1, $6, $3, 1, $4, 'c3@rate.example', 'news', 'queued', NULL, $4), \
               ($1, $7, $3, 1, $4, 'c4@rate.example', 'news', 'skipped', NULL, $4)",
    )
    .bind(w)
    .bind(c1)
    .bind(ed_id)
    .bind(sent_at)
    .bind(c2)
    .bind(c3)
    .bind(c4)
    .execute(&db)
    .await
    .unwrap();

    // Unattributed Twenty outbound counter (5 emails_sent: demonstrates sending only, not confirmed delivery).
    add_event(
        &db,
        w,
        agent.id,
        Some(c1),
        "twenty.history",
        json!({"source": "twenty", "twenty": {"emails_sent": 5}}),
        sent_at,
    )
    .await;

    // 1. Default (include_simulated=false): pending action, simulated action, unsent broadcasts, and Twenty
    // counters must not affect delivery_rate (2 confirmed / 4 attempted = 0.5).
    let rq = run(
        &db,
        &agent,
        "report_query",
        json!({
            "dataset": "deliveries",
            "measures": [
                {"op": "count", "alias": "total"},
                {"op": "sum", "field": "delivered", "alias": "delivered"},
                {"op": "sum", "field": "failed", "alias": "failed"},
                {"op": "rate", "field": "delivery_rate", "alias": "delivery_rate"}
            ]
        }),
    )
    .await
    .unwrap();
    assert_eq!(rq["rows"][0]["total"], 12);
    assert_eq!(rq["rows"][0]["delivered"], 2);
    assert_eq!(rq["rows"][0]["failed"], 2);
    assert_eq!(rq["rows"][0]["delivery_rate"], 0.5);

    // 2. Opting into include_simulated=true includes the simulated action in both numerator and denominator (3 / 5 = 0.6),
    // while still excluding pending action, unsent broadcasts, and Twenty counters.
    let rq_sim = run(
        &db,
        &agent,
        "report_query",
        json!({
            "dataset": "deliveries",
            "include_simulated": true,
            "measures": [
                {"op": "count", "alias": "total"},
                {"op": "sum", "field": "delivered", "alias": "delivered"},
                {"op": "rate", "field": "delivery_rate", "alias": "delivery_rate"}
            ]
        }),
    )
    .await
    .unwrap();
    assert_eq!(rq_sim["rows"][0]["total"], 13);
    assert_eq!(rq_sim["rows"][0]["delivered"], 3);
    assert_eq!(rq_sim["rows"][0]["delivery_rate"], 0.6);

    // 3. Per-source breakdown confirms pending one_off, unsent broadcasts, and Twenty counters behave accurately.
    let rq_by_src = run(
        &db,
        &agent,
        "report_query",
        json!({
            "dataset": "deliveries",
            "group_by": ["source"],
            "measures": [
                {"op": "count", "alias": "total"},
                {"op": "sum", "field": "delivered", "alias": "delivered"},
                {"op": "rate", "field": "delivery_rate", "alias": "delivery_rate"}
            ]
        }),
    )
    .await
    .unwrap();
    let src_row = |name: &str| {
        rq_by_src["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["source"] == name)
            .unwrap()
            .clone()
    };
    let camp_row = src_row("campaign");
    assert_eq!(camp_row["delivered"], 1);
    assert_eq!(camp_row["delivery_rate"], 0.5);

    let one_off_row = src_row("one_off");
    assert_eq!(one_off_row["total"], 1);
    assert_eq!(one_off_row["delivered"], 0);
    assert!(one_off_row["delivery_rate"].is_null());

    let bcast_row = src_row("broadcast");
    assert_eq!(bcast_row["total"], 4);
    assert_eq!(bcast_row["delivered"], 1);
    assert_eq!(bcast_row["delivery_rate"], 0.5);

    let tw_row = src_row("twenty");
    assert_eq!(tw_row["total"], 5);
    assert_eq!(tw_row["delivered"], 0);
    assert!(tw_row["delivery_rate"].is_null());

    // 4. report_delivery agrees: Twenty group is unconfirmed (sending only) and rates match report_query.
    let deliv = run(
        &db,
        &agent,
        "report_delivery",
        json!({"group_by": "source"}),
    )
    .await
    .unwrap();
    assert_eq!(deliv["totals"]["confirmation_rate"], 0.5);
    assert_eq!(deliv["totals"]["broadcasts"]["delivery_rate"], 0.5);
    let tw_grp = deliv["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["group"] == "twenty")
        .unwrap();
    assert_eq!(tw_grp["total"], 5);
    assert_eq!(tw_grp["confirmed"], 0);
    assert_eq!(tw_grp["unconfirmed"], 5);
}

#[sqlx::test]
async fn impossible_import_dates_fall_back_to_event_time(db: PgPool) {
    let w = make_workspace(&db, "calendar").await;
    let agent = make_actor(&db, w, "Reader", false, true).await;
    let now = Utc::now();
    let c = make_contact(
        &db,
        w,
        "Imported",
        "imported@example.invalid",
        "",
        false,
        now,
    )
    .await;
    let record = make_record(&db, w, "deal", "Demo", "open", None, json!({}), now).await;
    add_event(
        &db,
        w,
        agent.id,
        Some(c),
        "memory.added",
        json!({
            "source":"Twenty CRM","occurred_at":"2026-02-31T00:00:00Z","record_id":record
        }),
        now,
    )
    .await;
    for (name, items) in [("contact_filter", "contacts"), ("record_filter", "records")] {
        let result = run(
            &db,
            &agent,
            name,
            json!({"activity_window":{"last_days": 1, "kinds":["memory"]}}),
        )
        .await
        .unwrap();
        assert_eq!(result[items].as_array().unwrap().len(), 1);
    }
    run(&db, &agent, "report_funnel", json!({})).await.unwrap();
}
