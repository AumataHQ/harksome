//! Unit and disposable PostgreSQL (`#[sqlx::test]`) tests for `src/conversations.rs`.
//! All workspaces, actors, contacts, addresses, and message bodies are fictional.

use super::*;
use chrono::TimeZone;
use sha2::{Digest, Sha256};

fn ts(year: i32, month: u32, day: u32, hour: u32, min: u32, sec: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(year, month, day, hour, min, sec)
        .single()
        .unwrap()
}

async fn make_workspace(db: &PgPool, name: &str) -> Uuid {
    sqlx::query_scalar("INSERT INTO workspaces(name) VALUES($1) RETURNING id")
        .bind(name)
        .fetch_one(db)
        .await
        .unwrap()
}

#[allow(clippy::too_many_arguments)]
async fn make_actor(
    db: &PgPool,
    workspace_id: Uuid,
    name: &str,
    human: bool,
    enabled: bool,
    can_write: bool,
    can_publish: bool,
    send_mode: &str,
    autonomy_mode: &str,
) -> crate::Actor {
    let key_hash = Sha256::digest(Uuid::new_v4().as_bytes()).to_vec();
    sqlx::query_as(
        r#"INSERT INTO actors(
               workspace_id, name, key_hash, human, enabled,
               can_write, can_publish, send_mode, autonomy_mode
           )
           VALUES($1, $2, $3, $4, $5, $6, $7, $8, $9)
           RETURNING id, workspace_id, name, human, can_write, can_publish, send_mode, autonomy_mode"#,
    )
    .bind(workspace_id)
    .bind(name)
    .bind(key_hash)
    .bind(human)
    .bind(enabled)
    .bind(can_write)
    .bind(can_publish)
    .bind(send_mode)
    .bind(autonomy_mode)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn make_contact(
    db: &PgPool,
    workspace_id: Uuid,
    name: &str,
    email: &str,
    company: &str,
    notes: &str,
) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO contacts(workspace_id, name, email, company, notes) \
         VALUES($1, $2, $3, $4, $5) RETURNING id",
    )
    .bind(workspace_id)
    .bind(name)
    .bind(email)
    .bind(company)
    .bind(notes)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn set_contact_address(
    db: &PgPool,
    workspace_id: Uuid,
    contact_id: Uuid,
    channel: &str,
    address: &str,
) {
    sqlx::query(
        "INSERT INTO contact_addresses(workspace_id, contact_id, channel, address) \
         VALUES($1, $2, $3, $4) \
         ON CONFLICT(workspace_id, contact_id, channel) DO UPDATE SET address = excluded.address",
    )
    .bind(workspace_id)
    .bind(contact_id)
    .bind(channel)
    .bind(address)
    .execute(db)
    .await
    .unwrap();
}

async fn make_sender(
    db: &PgPool,
    workspace_id: Uuid,
    name: &str,
    channel: &str,
    address: &str,
    provider: &str,
    enabled: bool,
) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO sender_accounts(workspace_id, name, channel, address, provider, enabled) \
         VALUES($1, $2, $3, $4, $5, $6) RETURNING id",
    )
    .bind(workspace_id)
    .bind(name)
    .bind(channel)
    .bind(address)
    .bind(provider)
    .bind(enabled)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn insert_opt_out_guard(
    db: &PgPool,
    workspace_id: Uuid,
    sender_id: Uuid,
    contact_id: Uuid,
    channel: &str,
) {
    let inbound_id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO inbound_events(
               dedup_key, provider_account_id, channel, event_kind,
               workspace_id, sender_id, contact_id, occurred_at,
               opt_out, opt_out_reason, association_status, raw_payload
           )
           VALUES($1, 'acc_fictional_guard', $2, 'opt_out', $3, $4, $5, now(), true, 'stop', 'matched', '{}'::jsonb)
           RETURNING id"#,
    )
    .bind(format!("dedup:{}", Uuid::new_v4()))
    .bind(if channel == "all" { "email" } else { channel })
    .bind(workspace_id)
    .bind(sender_id)
    .bind(contact_id)
    .fetch_one(db)
    .await
    .unwrap();

    sqlx::query(
        r#"INSERT INTO dispatch_guards(
               workspace_id, contact_id, channel, reason,
               contact_version, inbound_event_id, occurred_at, active
           )
           VALUES($1, $2, $3, 'opt_out', 1, $4, now(), true)"#,
    )
    .bind(workspace_id)
    .bind(contact_id)
    .bind(channel)
    .bind(inbound_id)
    .execute(db)
    .await
    .unwrap();
}

async fn owner_cmd(db: &PgPool, owner: &crate::Actor, name: &str, args: Value) -> Value {
    let key = Uuid::new_v4().to_string();
    crate::crm::run(db, owner, name, args, Some(&key))
        .await
        .unwrap()
}

async fn agent_cmd(db: &PgPool, agent: &crate::Actor, name: &str, mut args: Value) -> Value {
    args.as_object_mut()
        .unwrap()
        .insert("request_id".to_owned(), json!(Uuid::new_v4().to_string()));
    crate::crm::run(db, agent, name, args, None).await.unwrap()
}

#[test]
fn tool_schemas_are_strict_and_omit_workspace_id() {
    let list = tools();
    let names: Vec<&str> = list.iter().map(|t| &*t.name).collect();
    assert_eq!(
        names,
        vec![
            "conversation_list",
            "conversation_thread",
            "conversation_reply"
        ]
    );

    for tool in &list {
        let schema = &tool.input_schema;
        assert_eq!(schema.get("type"), Some(&json!("object")));
        assert_eq!(schema.get("additionalProperties"), Some(&json!(false)));
        let props = schema
            .get("properties")
            .and_then(Value::as_object)
            .expect("properties object");
        assert!(
            !props.contains_key("workspace_id"),
            "{} must not declare workspace_id (injected by router)",
            tool.name
        );
        assert!(schema.get("required").and_then(Value::as_array).is_some());
    }

    let reply_schema = &list[2].input_schema;
    assert_eq!(
        reply_schema["properties"]["channel"]["enum"],
        json!(["email", "linkedin"])
    );
    assert_eq!(
        reply_schema["properties"]["replace"]["type"],
        json!("boolean")
    );
    assert_eq!(
        reply_schema["properties"]["replace"]["default"],
        json!(false)
    );
    let reply_tool_json = serde_json::to_value(&list[2]).unwrap();
    let reply_desc = reply_tool_json["description"].as_str().unwrap_or("");
    assert!(reply_desc.contains("replace"), "{reply_desc}");
    assert!(reply_desc.contains("merged"), "{reply_desc}");
    assert_eq!(
        reply_schema["required"],
        json!([
            "request_id",
            "contact_id",
            "contact_version",
            "channel",
            "body"
        ])
    );
}

#[test]
fn cursor_round_trip_and_tamper_rejection() {
    let contact_a = Uuid::new_v4();
    let contact_b = Uuid::new_v4();
    let at = DateTime::from_timestamp_micros(1_930_000_123_456_789).unwrap();

    let list_cur = encode_list_cursor(true, at, contact_a).unwrap();
    let (has_msg, decoded_at, decoded_c) = decode_list_cursor(&list_cur).unwrap();
    assert!(has_msg);
    assert_eq!(decoded_at, at);
    assert_eq!(decoded_c, contact_a);

    let thread_cur =
        encode_thread_cursor("asc", contact_a, at, "event:00000000000000000042").unwrap();
    let (t_at, t_key) = decode_thread_cursor(&thread_cur, "asc", contact_a).unwrap();
    assert_eq!(t_at, at);
    assert_eq!(t_key, "event:00000000000000000042");

    // Cross-tool, wrong-order, wrong-contact, empty, and malformed cursors all fail closed.
    assert!(decode_list_cursor(&thread_cur).is_err());
    assert!(decode_thread_cursor(&list_cur, "asc", contact_a).is_err());
    assert!(decode_thread_cursor(&thread_cur, "desc", contact_a).is_err());
    assert!(decode_thread_cursor(&thread_cur, "asc", contact_b).is_err());
    assert!(decode_list_cursor("").is_err());
    assert!(decode_list_cursor("not-valid-base64!!!").is_err());
    assert!(decode_thread_cursor(&"a".repeat(MAX_CURSOR_BYTES + 1), "asc", contact_a).is_err());
}

#[sqlx::test]
async fn unified_list_and_chronological_thread_preserve_twenty_context_as_non_inbound(db: PgPool) {
    let w = make_workspace(&db, "Acme Workspace").await;
    let owner = make_actor(&db, w, "Owner", true, true, true, true, "deny", "review").await;
    let agent = make_actor(&db, w, "Agent", false, true, true, true, "review", "review").await;

    let alice = make_contact(
        &db,
        w,
        "Alice Mercer",
        "alice@mercer.example.invalid",
        "Mercer Co",
        "Key buyer from Twenty migration",
    )
    .await;
    set_contact_address(
        &db,
        w,
        alice,
        "linkedin",
        "https://www.linkedin.com/in/alice-mercer/",
    )
    .await;
    let bob = make_contact(
        &db,
        w,
        "Bob Chen",
        "bob@chen.example.invalid",
        "Chen Labs",
        "",
    )
    .await;
    let carol = make_contact(
        &db,
        w,
        "Carol Patel",
        "carol@patel.example.invalid",
        "Patel Studio",
        "",
    )
    .await;
    let _dave = make_contact(
        &db,
        w,
        "Dave Quiet",
        "dave@quiet.example.invalid",
        "Quiet LLC",
        "",
    )
    .await;

    let email_sender = make_sender(
        &db,
        w,
        "Desk Email",
        "email",
        "desk@acme.example.invalid",
        "simulation",
        true,
    )
    .await;
    let li_sender = make_sender(
        &db,
        w,
        "Founder LinkedIn",
        "linkedin",
        "https://www.linkedin.com/in/founder-acme/",
        "simulation",
        true,
    )
    .await;

    // 1. Imported Twenty historical task + note for Alice (earliest chronological context).
    let twenty_task_id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO records(workspace_id, kind, title, stage, notes, properties, created_at, updated_at)
           VALUES($1, 'task', 'Review migration checklist', 'DONE', 'Completed before switchover', $2, $3, $3)
           RETURNING id"#,
    )
    .bind(w)
    .bind(json!({
        "source": "twenty",
        "twenty_id": "tw_task_1",
        "occurred_at": "2031-01-10T09:00:00Z",
        "due_at": "2031-01-12T17:00:00Z"
    }))
    .bind(ts(2031, 3, 1, 0, 0, 0))
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO record_contacts(workspace_id, record_id, contact_id) VALUES($1, $2, $3)",
    )
    .bind(w)
    .bind(twenty_task_id)
    .bind(alice)
    .execute(&db)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO events(workspace_id, actor_id, contact_id, kind, detail, created_at) \
         VALUES($1, $2, $3, 'memory.added', $4, $5)",
    )
    .bind(w)
    .bind(owner.id)
    .bind(alice)
    .bind(json!({
        "category": "note",
        "source": "twenty",
        "title": "Discovery call note",
        "text": "Imported Twenty call notes about Q2 budget",
        "twenty_note_id": "tw_note_1",
        "occurred_at": "2031-01-15T14:30:00Z"
    }))
    .bind(ts(2031, 3, 1, 0, 1, 0))
    .execute(&db)
    .await
    .unwrap();

    // 2. Outbound one-off email for Alice (2031-02-01T10:00:00Z).
    sqlx::query(
        r#"INSERT INTO actions(
               workspace_id, actor_id, contact_id, contact_version,
               recipient, subject, body, status, channel, created_at
           )
           VALUES($1, $2, $3, 1, 'alice@mercer.example.invalid', 'Intro', 'Hello Alice', 'simulated', 'email', $4)"#,
    )
    .bind(w)
    .bind(agent.id)
    .bind(alice)
    .bind(ts(2031, 2, 1, 10, 0, 0))
    .execute(&db)
    .await
    .unwrap();

    // 3. Real Unipile inbound email reply for Alice (2031-02-02T11:00:00Z).
    sqlx::query(
        "INSERT INTO events(workspace_id, actor_id, contact_id, kind, detail, created_at) \
         VALUES($1, $2, $3, 'message.inbound', $4, $5)",
    )
    .bind(w)
    .bind(owner.id)
    .bind(alice)
    .bind(json!({
        "source": "unipile",
        "channel": "email",
        "sender_id": email_sender,
        "subject": "Re: Intro",
        "body": "Thanks, let us connect on LinkedIn too.",
        "provider_thread_id": "thr_email_alice",
        "provider_message_id": "em_alice_1",
        "occurred_at": "2031-02-02T11:00:00Z",
        "opt_out": false
    }))
    .bind(ts(2031, 2, 2, 11, 0, 5))
    .execute(&db)
    .await
    .unwrap();

    // 4. LinkedIn invitation + real LinkedIn inbound for Alice (2031-02-03 & 2031-02-04).
    sqlx::query(
        r#"INSERT INTO linkedin_invitations(
               workspace_id, contact_id, contact_version, sender_id,
               canonical_member_id, public_identifier, linkedin_url,
               note_draft, message_draft, status, prepared_by_actor_id,
               accepted_source, prepared_at, sent_at, accepted_at
           )
           VALUES($1, $2, 1, $3, 'ACoAAAFictional001', 'alice-mercer',
                  'https://www.linkedin.com/in/alice-mercer/',
                  'Nice meeting you over email!', 'Following up here', 'accepted',
                  $4, 'owner_recorded', $5, $6, $7)"#,
    )
    .bind(w)
    .bind(alice)
    .bind(li_sender)
    .bind(agent.id)
    .bind(ts(2031, 2, 3, 9, 0, 0))
    .bind(ts(2031, 2, 3, 10, 0, 0))
    .bind(ts(2031, 2, 3, 12, 0, 0))
    .execute(&db)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO events(workspace_id, actor_id, contact_id, kind, detail, created_at) \
         VALUES($1, $2, $3, 'message.inbound', $4, $5)",
    )
    .bind(w)
    .bind(owner.id)
    .bind(alice)
    .bind(json!({
        "source": "unipile",
        "channel": "linkedin",
        "sender_id": li_sender,
        "body": "Accepted! Happy to chat Thursday.",
        "provider_thread_id": "chat_li_alice",
        "provider_message_id": "li_in_1",
        "occurred_at": "2031-02-04T15:00:00Z",
        "opt_out": false
    }))
    .bind(ts(2031, 2, 4, 15, 0, 2))
    .execute(&db)
    .await
    .unwrap();

    // 5. Real Resend newsletter broadcast for Alice (2031-02-05T08:00:00Z) + simulated edition (2031-02-06T08:00:00Z).
    let digest = "a".repeat(64);
    let be_id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO broadcast_editions(
               workspace_id, actor_id, topic, subject, heading, preheader, body_text,
               scheduled_at, max_recipients, recipient_count, content_sha256, status,
               authorized_by, authorized_at, authorized_content_sha256
           )
           VALUES($1, $2, 'product-updates', 'February Update', 'Heading', 'Pre', 'Full newsletter body',
                  $3, 10, 1, $4, 'completed', $5, $3, $4)
           RETURNING id"#,
    )
    .bind(w)
    .bind(agent.id)
    .bind(ts(2031, 2, 5, 8, 0, 0))
    .bind(&digest)
    .bind(owner.id)
    .fetch_one(&db)
    .await
    .unwrap();

    sqlx::query(
        r#"INSERT INTO broadcast_deliveries(
               workspace_id, contact_id, edition_id, contact_version, subscription_updated_at,
               recipient, topic, status, provider_message_id, sent_at, opened_at, created_at
           )
           VALUES($1, $2, $3, 1, $4, 'alice@mercer.example.invalid', 'product-updates',
                  'delivered', 're_msg_alice_1', $4, $5, $4)"#,
    )
    .bind(w)
    .bind(alice)
    .bind(be_id)
    .bind(ts(2031, 2, 5, 8, 0, 0))
    .bind(ts(2031, 2, 5, 9, 0, 0))
    .execute(&db)
    .await
    .unwrap();

    let sim_ed: Uuid = sqlx::query_scalar(
        "INSERT INTO editions(workspace_id, actor_id, topic, subject, body, created_at) \
         VALUES($1, $2, 'digest', 'Sim Digest', 'Sim newsletter body', $3) RETURNING id",
    )
    .bind(w)
    .bind(agent.id)
    .bind(ts(2031, 2, 6, 8, 0, 0))
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO actions(
               workspace_id, actor_id, contact_id, contact_version,
               recipient, subject, body, status, edition_id, created_at
           )
           VALUES($1, $2, $3, 1, 'alice@mercer.example.invalid', 'Sim Digest', 'Sim newsletter body', 'simulated', $4, $5)"#,
    )
    .bind(w)
    .bind(agent.id)
    .bind(alice)
    .bind(sim_ed)
    .bind(ts(2031, 2, 6, 8, 0, 0))
    .execute(&db)
    .await
    .unwrap();

    // 6. Bob: only an owner-simulated inbound reply (not real inbound!).
    owner_cmd(
        &db,
        &owner,
        "inbound_record",
        json!({"contact_id": bob, "body": "Simulated owner test reply"}),
    )
    .await;

    // 7. Carol: ONLY imported Twenty notes & tasks (plus defensive Twenty-tagged message.inbound).
    // Even with a very recent timestamp, Carol must NEVER be treated as real inbound.
    let carol_task: Uuid = sqlx::query_scalar(
        r#"INSERT INTO records(workspace_id, kind, title, stage, notes, properties, created_at, updated_at)
           VALUES($1, 'task', 'Twenty renewal reminder', 'TODO', 'Imported from Twenty CRM', $2, $3, $3)
           RETURNING id"#,
    )
    .bind(w)
    .bind(json!({"source": "twenty", "twenty_task_id": "tw_task_carol", "occurred_at": "2035-01-01T10:00:00Z"}))
    .bind(ts(2035, 1, 1, 10, 0, 0))
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO record_contacts(workspace_id, record_id, contact_id) VALUES($1, $2, $3)",
    )
    .bind(w)
    .bind(carol_task)
    .bind(carol)
    .execute(&db)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO events(workspace_id, actor_id, contact_id, kind, detail, created_at) \
         VALUES($1, $2, $3, 'memory.added', $4, $5)",
    )
    .bind(w)
    .bind(owner.id)
    .bind(carol)
    .bind(json!({
        "category": "note",
        "source": "twenty",
        "text": "Imported Twenty note for Carol",
        "occurred_at": "2035-01-02T10:00:00Z"
    }))
    .bind(ts(2035, 1, 2, 10, 0, 0))
    .execute(&db)
    .await
    .unwrap();

    // Defensive check: even a mis-tagged message.inbound with source="twenty" is demoted to context.
    sqlx::query(
        "INSERT INTO events(workspace_id, actor_id, contact_id, kind, detail, created_at) \
         VALUES($1, $2, $3, 'message.inbound', $4, $5)",
    )
    .bind(w)
    .bind(owner.id)
    .bind(carol)
    .bind(json!({
        "source": "twenty_import",
        "body": "Legacy Twenty activity must not count as real inbound",
        "occurred_at": "2035-01-03T10:00:00Z"
    }))
    .bind(ts(2035, 1, 3, 10, 0, 0))
    .execute(&db)
    .await
    .unwrap();

    // --- Verify conversation_list ---
    let list = run(&db, &agent, "conversation_list", json!({}))
        .await
        .unwrap();
    let rows = list["conversations"].as_array().unwrap();
    // Dave has zero messages and zero historical context, so only Alice, Bob, Carol appear.
    assert_eq!(rows.len(), 3);
    // Contacts with real/simulated messages (Bob, Alice) ALWAYS rank ahead of context-only Carol,
    // even though Carol's Twenty context timestamp is in 2035.
    assert_eq!(rows[2]["contact_id"], carol.to_string());

    let alice_row = rows
        .iter()
        .find(|r| r["contact_id"] == alice.to_string())
        .unwrap();
    assert_eq!(alice_row["email_available"], true);
    assert_eq!(alice_row["contact"]["email_available"], true);
    assert_eq!(
        alice_row["channels"],
        json!(["email", "linkedin", "newsletter"])
    );
    assert_eq!(alice_row["has_messages"], true);
    assert_eq!(alice_row["has_real_inbound"], true);
    assert_eq!(alice_row["message_count"], 6);
    assert_eq!(alice_row["inbound_count"], 2);
    assert_eq!(alice_row["real_inbound_count"], 2);
    assert_eq!(alice_row["outbound_count"], 2);
    assert_eq!(alice_row["outbound_sent_count"], 2);
    assert_eq!(alice_row["outbound_simulated_count"], 2);
    assert_eq!(alice_row["outbound_pending_count"], 0);
    assert_eq!(
        alice_row["last_outbound_at"],
        json!(ts(2031, 2, 5, 8, 0, 0))
    );
    assert_eq!(alice_row["historical_context_count"], 2);
    assert_eq!(alice_row["twenty_context_count"], 2);

    let bob_row = rows
        .iter()
        .find(|r| r["contact_id"] == bob.to_string())
        .unwrap();
    assert_eq!(bob_row["email_available"], true);
    assert_eq!(bob_row["has_messages"], true);
    assert_eq!(bob_row["inbound_count"], 1);
    assert_eq!(bob_row["real_inbound_count"], 0);
    assert_eq!(bob_row["has_real_inbound"], false);
    assert_eq!(bob_row["outbound_count"], 0);
    assert_eq!(bob_row["outbound_sent_count"], 0);
    assert_eq!(bob_row["outbound_simulated_count"], 0);
    assert_eq!(bob_row["outbound_pending_count"], 0);
    assert!(bob_row["last_outbound_at"].is_null());

    let carol_row = &rows[2];
    assert_eq!(carol_row["email_available"], true);
    assert_eq!(carol_row["has_messages"], false);
    assert_eq!(carol_row["has_real_inbound"], false);
    assert_eq!(carol_row["message_count"], 0);
    assert_eq!(carol_row["inbound_count"], 0);
    assert_eq!(carol_row["real_inbound_count"], 0);
    assert_eq!(carol_row["outbound_count"], 0);
    assert_eq!(carol_row["outbound_sent_count"], 0);
    assert_eq!(carol_row["outbound_simulated_count"], 0);
    assert_eq!(carol_row["outbound_pending_count"], 0);
    assert!(carol_row["last_outbound_at"].is_null());
    assert_eq!(carol_row["historical_context_count"], 3);
    assert_eq!(carol_row["twenty_context_count"], 3);
    assert!(carol_row["last_inbound_at"].is_null());
    assert!(carol_row["last_real_inbound_at"].is_null());
    assert!(carol_row["last_direction"].is_null());
    assert!(carol_row["last_channel"].is_null());

    // Filtering by has_real_inbound=true returns ONLY Alice (excludes simulated Bob and Twenty-only Carol).
    let real_only = run(
        &db,
        &agent,
        "conversation_list",
        json!({"has_real_inbound": true}),
    )
    .await
    .unwrap();
    let real_rows = real_only["conversations"].as_array().unwrap();
    assert_eq!(real_rows.len(), 1);
    assert_eq!(real_rows[0]["contact_id"], alice.to_string());

    // Filtering by direction=inbound excludes Twenty-only Carol.
    let inbound_only = run(
        &db,
        &agent,
        "conversation_list",
        json!({"direction": "inbound"}),
    )
    .await
    .unwrap();
    let inbound_ids: Vec<&str> = inbound_only["conversations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["contact_id"].as_str().unwrap())
        .collect();
    assert!(inbound_ids.contains(&alice.to_string().as_str()));
    assert!(inbound_ids.contains(&bob.to_string().as_str()));
    assert!(!inbound_ids.contains(&carol.to_string().as_str()));

    // Filtering by channel=linkedin + direction=inbound returns only Alice.
    let li_in = run(
        &db,
        &agent,
        "conversation_list",
        json!({"channel": "linkedin", "direction": "inbound"}),
    )
    .await
    .unwrap();
    assert_eq!(li_in["conversations"].as_array().unwrap().len(), 1);
    assert_eq!(li_in["conversations"][0]["contact_id"], alice.to_string());

    // include_context_only=false excludes Carol.
    let no_ctx_only = run(
        &db,
        &agent,
        "conversation_list",
        json!({"include_context_only": false}),
    )
    .await
    .unwrap();
    assert_eq!(no_ctx_only["conversations"].as_array().unwrap().len(), 2);

    // --- Verify conversation_thread (chronological order, by email & by contact_id) ---
    let by_email = run(
        &db,
        &agent,
        "conversation_thread",
        json!({"email": "ALICE@MERCER.EXAMPLE.INVALID"}),
    )
    .await
    .unwrap();
    assert_eq!(by_email["contact"]["id"], alice.to_string());
    assert_eq!(
        by_email["contact"]["notes"],
        "Key buyer from Twenty migration"
    );
    assert_eq!(by_email["contact"]["email_available"], true);
    assert_eq!(by_email["email_available"], true);
    assert_eq!(by_email["order"], "asc");

    let items = by_email["items"].as_array().unwrap();
    assert_eq!(items.len(), 8);

    // Exact chronological order from 2031-01-10 through 2031-02-06:
    let summary: Vec<(&str, &str, &str, bool, bool, bool)> = items
        .iter()
        .map(|it| {
            (
                it["channel"].as_str().unwrap(),
                it["direction"].as_str().unwrap(),
                it["kind"].as_str().unwrap(),
                it["historical_context"].as_bool().unwrap(),
                it["imported_from_twenty"].as_bool().unwrap(),
                it["is_real_inbound"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            ("crm", "context", "task", true, true, false),
            ("crm", "context", "note", true, true, false),
            ("email", "outbound", "message", false, false, false),
            ("email", "inbound", "message", false, false, true),
            (
                "linkedin",
                "outbound",
                "linkedin_invitation",
                false,
                false,
                false
            ),
            ("linkedin", "inbound", "message", false, false, true),
            ("newsletter", "outbound", "newsletter", false, false, false),
            ("newsletter", "outbound", "newsletter", false, false, false),
        ]
    );

    // include_historical_context=false omits the two Twenty items.
    let no_hist = run(
        &db,
        &agent,
        "conversation_thread",
        json!({"contact_id": alice, "include_historical_context": false}),
    )
    .await
    .unwrap();
    assert_eq!(no_hist["items"].as_array().unwrap().len(), 6);
    assert!(
        no_hist["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|it| it["historical_context"] == false)
    );

    // Carol's thread shows all three Twenty items strictly as historical context, never real inbound.
    let carol_thread = run(
        &db,
        &agent,
        "conversation_thread",
        json!({"contact_id": carol}),
    )
    .await
    .unwrap();
    let carol_items = carol_thread["items"].as_array().unwrap();
    assert_eq!(carol_items.len(), 3);
    for it in carol_items {
        assert_eq!(it["channel"], "crm");
        assert_eq!(it["direction"], "context");
        assert_eq!(it["historical_context"], true);
        assert_eq!(it["imported_from_twenty"], true);
        assert_eq!(it["is_real_inbound"], false);
    }

    // Reject providing both or neither contact_id and email.
    assert!(
        run(&db, &agent, "conversation_thread", json!({}))
            .await
            .is_err()
    );
    assert!(
        run(
            &db,
            &agent,
            "conversation_thread",
            json!({"contact_id": alice, "email": "alice@mercer.example.invalid"})
        )
        .await
        .is_err()
    );
}

#[sqlx::test]
async fn cursor_pagination_is_complete_and_tie_safe_for_list_and_thread(db: PgPool) {
    let w = make_workspace(&db, "Paging Workspace").await;
    let owner = make_actor(&db, w, "Owner", true, true, true, true, "deny", "review").await;
    let agent = make_actor(&db, w, "Agent", false, true, true, true, "review", "review").await;

    // Create 5 contacts whose latest outbound email shares the EXACT same timestamp (tie-breaker stress test).
    let same_ts = ts(2031, 4, 1, 12, 0, 0);
    let mut contacts = Vec::new();
    for idx in 0..5 {
        let c = make_contact(
            &db,
            w,
            &format!("Person {idx}"),
            &format!("p{idx}@paging.example.invalid"),
            "Paging Co",
            "",
        )
        .await;
        sqlx::query(
            r#"INSERT INTO actions(
                   workspace_id, actor_id, contact_id, contact_version,
                   recipient, subject, body, status, channel, created_at
               )
               VALUES($1, $2, $3, 1, $4, 'Tie', 'Body', 'simulated', 'email', $5)"#,
        )
        .bind(w)
        .bind(agent.id)
        .bind(c)
        .bind(format!("p{idx}@paging.example.invalid"))
        .bind(same_ts)
        .execute(&db)
        .await
        .unwrap();
        contacts.push(c);
    }

    // Full unpaged conversation_list vs paged by limit=2.
    let full = run(&db, &agent, "conversation_list", json!({"limit": 100}))
        .await
        .unwrap();
    let expected_ids: Vec<String> = full["conversations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["contact_id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(expected_ids.len(), 5);

    let mut paged_ids = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut args = json!({"limit": 2});
        if let Some(c) = &cursor {
            args["cursor"] = json!(c);
        }
        let page = run(&db, &agent, "conversation_list", args).await.unwrap();
        for row in page["conversations"].as_array().unwrap() {
            paged_ids.push(row["contact_id"].as_str().unwrap().to_owned());
        }
        if page["has_more"] == false {
            assert!(page["next_cursor"].is_null());
            break;
        }
        cursor = Some(page["next_cursor"].as_str().unwrap().to_owned());
    }
    assert_eq!(paged_ids, expected_ids);

    // Seed 4 thread items on contacts[0] all sharing the exact same timestamp across actions, events, and records.
    let target = contacts[0];
    for idx in 0..2 {
        sqlx::query(
            "INSERT INTO events(workspace_id, actor_id, contact_id, kind, detail, created_at) \
             VALUES($1, $2, $3, 'message.inbound', $4, $5)",
        )
        .bind(w)
        .bind(owner.id)
        .bind(target)
        .bind(json!({
            "source": "unipile",
            "channel": "email",
            "body": format!("Tie reply {idx}"),
            "occurred_at": "2031-04-01T12:00:00Z"
        }))
        .bind(same_ts)
        .execute(&db)
        .await
        .unwrap();
    }
    let task_id: Uuid = sqlx::query_scalar(
        "INSERT INTO records(workspace_id, kind, title, notes, properties, created_at, updated_at) \
         VALUES($1, 'task', 'Tie task', 'Tie note', $2, $3, $3) RETURNING id",
    )
    .bind(w)
    .bind(json!({"source": "twenty", "occurred_at": "2031-04-01T12:00:00Z"}))
    .bind(same_ts)
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO record_contacts(workspace_id, record_id, contact_id) VALUES($1, $2, $3)",
    )
    .bind(w)
    .bind(task_id)
    .bind(target)
    .execute(&db)
    .await
    .unwrap();

    for order in ["asc", "desc"] {
        let full_t = run(
            &db,
            &agent,
            "conversation_thread",
            json!({"contact_id": target, "order": order, "limit": 100}),
        )
        .await
        .unwrap();
        let expected_item_ids: Vec<String> = full_t["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(expected_item_ids.len(), 4);

        let mut paged_item_ids = Vec::new();
        let mut t_cursor: Option<String> = None;
        let mut first_page_cursor: Option<String> = None;
        loop {
            let mut args = json!({"contact_id": target, "order": order, "limit": 2});
            if let Some(c) = &t_cursor {
                args["cursor"] = json!(c);
            }
            let page = run(&db, &agent, "conversation_thread", args).await.unwrap();
            for row in page["items"].as_array().unwrap() {
                paged_item_ids.push(row["id"].as_str().unwrap().to_owned());
            }
            if page["has_more"] == false {
                assert!(page["next_cursor"].is_null());
                break;
            }
            let next = page["next_cursor"].as_str().unwrap().to_owned();
            if first_page_cursor.is_none() {
                first_page_cursor = Some(next.clone());
            }
            t_cursor = Some(next);
        }
        assert_eq!(paged_item_ids, expected_item_ids);

        // Wrong contact or opposite order cursor must be rejected.
        let sample = first_page_cursor.unwrap();
        let wrong_order = if order == "asc" { "desc" } else { "asc" };
        assert!(
            run(
                &db,
                &agent,
                "conversation_thread",
                json!({"contact_id": target, "order": wrong_order, "cursor": sample})
            )
            .await
            .is_err()
        );
        assert!(
            run(
                &db,
                &agent,
                "conversation_thread",
                json!({"contact_id": contacts[1], "order": order, "cursor": sample})
            )
            .await
            .is_err()
        );
    }
}

#[sqlx::test]
async fn rls_isolates_workspaces_and_rejects_disabled_agents_and_unknown_args(db: PgPool) {
    let ws_a = make_workspace(&db, "Tenant A").await;
    let ws_b = make_workspace(&db, "Tenant B").await;

    let agent_a = make_actor(
        &db, ws_a, "Agent A", false, true, true, false, "review", "review",
    )
    .await;
    let disabled_a = make_actor(
        &db,
        ws_a,
        "Disabled A",
        false,
        false,
        true,
        false,
        "review",
        "review",
    )
    .await;
    let agent_b = make_actor(
        &db, ws_b, "Agent B", false, true, true, false, "review", "review",
    )
    .await;

    let contact_a = make_contact(&db, ws_a, "Alpha", "alpha@a.example.invalid", "A Co", "").await;
    let contact_b = make_contact(&db, ws_b, "Beta", "beta@b.example.invalid", "B Co", "").await;

    sqlx::query(
        r#"INSERT INTO actions(workspace_id, actor_id, contact_id, contact_version, recipient, subject, body, status)
           VALUES($1, $2, $3, 1, 'alpha@a.example.invalid', 'Subj A', 'Body A', 'simulated')"#,
    )
    .bind(ws_a)
    .bind(agent_a.id)
    .bind(contact_a)
    .execute(&db)
    .await
    .unwrap();

    sqlx::query(
        r#"INSERT INTO actions(workspace_id, actor_id, contact_id, contact_version, recipient, subject, body, status)
           VALUES($1, $2, $3, 1, 'beta@b.example.invalid', 'Subj B', 'Body B', 'simulated')"#,
    )
    .bind(ws_b)
    .bind(agent_b.id)
    .bind(contact_b)
    .execute(&db)
    .await
    .unwrap();

    // Agent A sees ONLY Tenant A conversations.
    let list_a = run(&db, &agent_a, "conversation_list", json!({}))
        .await
        .unwrap();
    let convs = list_a["conversations"].as_array().unwrap();
    assert_eq!(convs.len(), 1);
    assert_eq!(convs[0]["contact_id"], contact_a.to_string());

    // Agent A cannot read Tenant B thread by id or email.
    assert!(
        run(
            &db,
            &agent_a,
            "conversation_thread",
            json!({"contact_id": contact_b})
        )
        .await
        .is_err()
    );
    assert!(
        run(
            &db,
            &agent_a,
            "conversation_thread",
            json!({"email": "beta@b.example.invalid"})
        )
        .await
        .is_err()
    );

    // Agent A cannot propose a reply to Tenant B's contact.
    assert!(
        run(
            &db,
            &agent_a,
            "conversation_reply",
            json!({
                "request_id": "cross-tenant-1",
                "contact_id": contact_b,
                "contact_version": 1,
                "channel": "email",
                "subject": "Hi",
                "body": "Should fail"
            })
        )
        .await
        .is_err()
    );

    // Disabled agent fails closed.
    assert!(
        run(&db, &disabled_a, "conversation_list", json!({}))
            .await
            .is_err()
    );

    // Unknown tool and unknown argument are rejected.
    assert!(
        run(&db, &agent_a, "conversation_unknown", json!({}))
            .await
            .is_err()
    );
    assert!(
        run(
            &db,
            &agent_a,
            "conversation_list",
            json!({"workspace_id": ws_b})
        )
        .await
        .is_err()
    );
}

#[sqlx::test]
async fn conversation_reply_email_delegates_to_message_send_and_plan_save_with_idempotency(
    db: PgPool,
) {
    let w = make_workspace(&db, "Reply Email Workspace").await;
    let owner = make_actor(&db, w, "Owner", true, true, true, true, "deny", "review").await;
    let agent = make_actor(
        &db, w, "Agent", false, true, true, false, "review", "review",
    )
    .await;

    let alice = make_contact(
        &db,
        w,
        "Alice",
        "alice@reply.example.invalid",
        "Reply Co",
        "",
    )
    .await;
    let other = make_contact(
        &db,
        w,
        "Other",
        "other@reply.example.invalid",
        "Other Co",
        "",
    )
    .await;
    let email_sender = make_sender(
        &db,
        w,
        "Desk Email",
        "email",
        "desk@reply.example.invalid",
        "simulation",
        true,
    )
    .await;

    // 1. Default email reply delegates to crm::run("message_send") with idempotency.
    let req = json!({
        "request_id": "reply-email-1",
        "contact_id": alice,
        "contact_version": 1,
        "channel": "email",
        "subject": "Re: Intro",
        "body": "Here are the details you requested."
    });
    let first = run(&db, &agent, "conversation_reply", req.clone())
        .await
        .unwrap();
    assert_eq!(first["proposed"], true);
    assert_eq!(first["channel"], "email");
    assert_eq!(first["mode"], "message_send");
    assert_eq!(first["delegated_tool"], "message_send");
    assert_eq!(first["requires_approval"], true);
    assert_eq!(first["result"]["status"], "pending");
    assert!(first["handoff"].is_null());

    // Exact retry returns identical action id without creating a duplicate action.
    let retry = run(&db, &agent, "conversation_reply", req).await.unwrap();
    assert_eq!(retry["result"]["id"], first["result"]["id"]);
    let action_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM actions WHERE workspace_id = $1 AND contact_id = $2",
    )
    .bind(w)
    .bind(alice)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(action_count, 1);

    // Reusing request_id with different body fails closed.
    let conflict = run(
        &db,
        &agent,
        "conversation_reply",
        json!({
            "request_id": "reply-email-1",
            "contact_id": alice,
            "contact_version": 1,
            "channel": "email",
            "subject": "Re: Intro",
            "body": "Different body must conflict"
        }),
    )
    .await
    .unwrap_err();
    assert!(
        conflict
            .to_string()
            .contains("Idempotency key belongs to a different intent"),
        "{conflict}"
    );

    // Stale contact_version fails closed.
    assert!(
        run(
            &db,
            &agent,
            "conversation_reply",
            json!({
                "request_id": "reply-stale-ver",
                "contact_id": alice,
                "contact_version": 99,
                "channel": "email",
                "subject": "Re: Intro",
                "body": "Should fail"
            })
        )
        .await
        .is_err()
    );

    // 2. Email reply with campaign_id delegates to crm::run("plan_save").
    let audience = agent_cmd(
        &db,
        &agent,
        "audience_save",
        json!({"name": "Reply Audience", "contact_ids": [alice, other]}),
    )
    .await;
    let campaign = agent_cmd(
        &db,
        &agent,
        "campaign_save",
        json!({"name": "Follow-up Campaign", "audience_id": audience["id"]}),
    )
    .await;

    let plan_req = json!({
        "request_id": "reply-plan-create-1",
        "contact_id": alice,
        "contact_version": 1,
        "channel": "email",
        "subject": "Re: Demo",
        "body": "Scheduled email reply via plan_save",
        "campaign_id": campaign["id"],
        "sender_id": email_sender,
        "due_at": "2031-05-01T10:00:00Z"
    });
    let plan_out = run(&db, &agent, "conversation_reply", plan_req.clone())
        .await
        .unwrap();
    assert_eq!(plan_out["proposed"], true);
    assert_eq!(plan_out["mode"], "plan_save");
    assert_eq!(plan_out["delegated_tool"], "plan_save");
    assert_eq!(plan_out["requires_approval"], true);
    assert_eq!(plan_out["result"]["approval"], "pending");

    // Idempotent retry of plan_save replays exact plan id.
    let plan_retry = run(&db, &agent, "conversation_reply", plan_req)
        .await
        .unwrap();
    assert_eq!(plan_retry["result"]["id"], plan_out["result"]["id"]);

    // 3. Revising an existing plan via plan_id + plan_version works, and cross-contact plan_id is rejected.
    let plan_id = plan_out["result"]["id"].as_str().unwrap();
    let plan_ver = plan_out["result"]["version"].as_i64().unwrap();
    assert!(
        run(
            &db,
            &agent,
            "conversation_reply",
            json!({
                "request_id": "wrong-contact-plan",
                "contact_id": other,
                "contact_version": 1,
                "channel": "email",
                "subject": "Re: Demo",
                "body": "Cross-contact plan must fail",
                "plan_id": plan_id,
                "plan_version": plan_ver,
                "sender_id": email_sender,
                "due_at": "2031-05-02T10:00:00Z"
            })
        )
        .await
        .is_err()
    );

    let revised = run(
        &db,
        &agent,
        "conversation_reply",
        json!({
            "request_id": "reply-plan-revise-1",
            "contact_id": alice,
            "contact_version": 1,
            "channel": "email",
            "subject": "Re: Demo (updated)",
            "body": "Revised reply copy",
            "plan_id": plan_id,
            "plan_version": plan_ver,
            "plan_status": "active",
            "sender_id": email_sender,
            "due_at": "2031-05-02T10:00:00Z"
        }),
    )
    .await
    .unwrap();
    assert_eq!(revised["delegated_tool"], "plan_save");
    assert_eq!(revised["result"]["version"], plan_ver + 1);
    assert_eq!(revised["result"]["touches"].as_array().unwrap().len(), 2);

    // 4. Active opt-out dispatch guard blocks new replies.
    insert_opt_out_guard(&db, w, email_sender, other, "email").await;
    let opted_err = run(
        &db,
        &agent,
        "conversation_reply",
        json!({
            "request_id": "reply-opted-out",
            "contact_id": other,
            "contact_version": 1,
            "channel": "email",
            "subject": "Hi",
            "body": "Must be blocked"
        }),
    )
    .await
    .unwrap_err();
    assert!(opted_err.to_string().contains("opted out"), "{opted_err}");

    // 5. Suppressed contact blocks replies.
    owner_cmd(
        &db,
        &owner,
        "contact_update",
        json!({"id": alice, "version": 1, "suppressed": true}),
    )
    .await;
    assert!(
        run(
            &db,
            &agent,
            "conversation_reply",
            json!({
                "request_id": "reply-suppressed",
                "contact_id": alice,
                "contact_version": 2,
                "channel": "email",
                "subject": "Hi",
                "body": "Must be blocked"
            })
        )
        .await
        .is_err()
    );
}

#[sqlx::test]
async fn conversation_reply_linkedin_exposes_plans_handoff_and_delegates_only_when_safe(
    db: PgPool,
) {
    let w = make_workspace(&db, "LinkedIn Handoff Workspace").await;
    let _owner = make_actor(&db, w, "Owner", true, true, true, true, "deny", "review").await;
    let agent = make_actor(
        &db, w, "Agent", false, true, true, false, "review", "review",
    )
    .await;

    let alice = make_contact(
        &db,
        w,
        "Alice Lin",
        "alice@lin.example.invalid",
        "Lin Corp",
        "",
    )
    .await;
    set_contact_address(
        &db,
        w,
        alice,
        "linkedin",
        "https://www.linkedin.com/in/alice-lin/",
    )
    .await;

    let li_sim_sender = make_sender(
        &db,
        w,
        "Sim LinkedIn",
        "linkedin",
        "https://www.linkedin.com/in/founder-sim/",
        "simulation",
        true,
    )
    .await;
    let li_unipile_disabled = make_sender(
        &db,
        w,
        "Live LinkedIn (disabled)",
        "linkedin",
        "https://www.linkedin.com/in/founder-live/",
        "unipile",
        false,
    )
    .await;

    let audience = agent_cmd(
        &db,
        &agent,
        "audience_save",
        json!({"name": "LI Audience", "contact_ids": [alice]}),
    )
    .await;
    let campaign = agent_cmd(
        &db,
        &agent,
        "campaign_save",
        json!({"name": "LI Follow-up", "audience_id": audience["id"]}),
    )
    .await;

    // 1. LinkedIn with subject is refused (must never trigger InMail unintentionally).
    assert!(
        run(
            &db,
            &agent,
            "conversation_reply",
            json!({
                "request_id": "li-subj-1",
                "contact_id": alice,
                "contact_version": 1,
                "channel": "linkedin",
                "subject": "Accidental InMail Subject",
                "body": "Hello on LinkedIn"
            })
        )
        .await
        .is_err()
    );

    // 2. LinkedIn with mode=message_send is refused.
    assert!(
        run(
            &db,
            &agent,
            "conversation_reply",
            json!({
                "request_id": "li-msg-mode-1",
                "contact_id": alice,
                "contact_version": 1,
                "channel": "linkedin",
                "mode": "message_send",
                "body": "Hello on LinkedIn"
            })
        )
        .await
        .is_err()
    );

    // 3. LinkedIn without campaign/plan/sender/due_at returns read-only plans_handoff (zero writes).
    let handoff = run(
        &db,
        &agent,
        "conversation_reply",
        json!({
            "request_id": "li-handoff-1",
            "contact_id": alice,
            "contact_version": 1,
            "channel": "linkedin",
            "body": "Great connecting with you!"
        }),
    )
    .await
    .unwrap();
    assert_eq!(handoff["proposed"], false);
    assert_eq!(handoff["channel"], "linkedin");
    assert_eq!(handoff["mode"], "plans_handoff");
    assert!(handoff["delegated_tool"].is_null());
    assert_eq!(handoff["handoff"]["kind"], "plans_handoff");
    assert_eq!(handoff["handoff"]["linkedin_authorized"], false);
    let blockers: Vec<&str> = handoff["handoff"]["blockers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b.as_str().unwrap())
        .collect();
    assert!(blockers.contains(&"missing_campaign_or_plan"));
    assert!(blockers.contains(&"missing_sender_id"));
    assert!(blockers.contains(&"missing_due_at"));
    assert_eq!(
        handoff["handoff"]["eligible_campaigns"][0]["id"],
        campaign["id"]
    );
    assert!(handoff["handoff"]["suggested_plan_save"].is_object());
    // Ensure zero secrets / credential_ref leaked in eligible_senders.
    for s in handoff["handoff"]["eligible_senders"].as_array().unwrap() {
        assert!(s.get("credential_ref").is_none());
    }
    let plans_after_handoff: i64 =
        sqlx::query_scalar("SELECT count(*) FROM outreach_plans WHERE workspace_id = $1")
            .bind(w)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(plans_after_handoff, 0);

    // 4. LinkedIn targeting a disabled Unipile sender returns plans_handoff (zero writes, zero provider calls).
    let disabled_handoff = run(
        &db,
        &agent,
        "conversation_reply",
        json!({
            "request_id": "li-disabled-sender-1",
            "contact_id": alice,
            "contact_version": 1,
            "channel": "linkedin",
            "body": "Hello!",
            "campaign_id": campaign["id"],
            "sender_id": li_unipile_disabled,
            "due_at": "2031-05-03T10:00:00Z"
        }),
    )
    .await
    .unwrap();
    assert_eq!(disabled_handoff["proposed"], false);
    assert_eq!(disabled_handoff["mode"], "plans_handoff");
    assert!(
        disabled_handoff["handoff"]["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b == "sender_not_enabled_linkedin")
    );

    // 5. LinkedIn with complete safe simulation plan target delegates to crm::run("plan_save") with idempotency.
    let li_plan_req = json!({
        "request_id": "li-plan-save-1",
        "contact_id": alice,
        "contact_version": 1,
        "channel": "linkedin",
        "body": "Thanks for connecting — happy to share notes.",
        "campaign_id": campaign["id"],
        "sender_id": li_sim_sender,
        "due_at": "2031-05-04T10:00:00Z"
    });
    let li_saved = run(&db, &agent, "conversation_reply", li_plan_req.clone())
        .await
        .unwrap();
    assert_eq!(li_saved["proposed"], true);
    assert_eq!(li_saved["channel"], "linkedin");
    assert_eq!(li_saved["mode"], "plan_save");
    assert_eq!(li_saved["delegated_tool"], "plan_save");
    assert_eq!(li_saved["requires_approval"], true);
    assert_eq!(li_saved["result"]["approval"], "pending");

    // Idempotent retry replays the saved plan without duplicating rows.
    let li_retry = run(&db, &agent, "conversation_reply", li_plan_req)
        .await
        .unwrap();
    assert_eq!(li_retry["result"]["id"], li_saved["result"]["id"]);
}

#[sqlx::test]
async fn invalid_calendar_timestamps_fall_back_without_failing_list_or_thread(db: PgPool) {
    let w = make_workspace(&db, "Invalid Dates Workspace").await;
    let owner = make_actor(&db, w, "Owner", true, true, true, true, "deny", "review").await;
    let agent = make_actor(
        &db, w, "Agent", false, true, true, false, "review", "review",
    )
    .await;
    let contact = make_contact(
        &db,
        w,
        "Tariq InvalidDate",
        "tariq@dates.example.invalid",
        "Dates Co",
        "",
    )
    .await;

    // 1. Contact-linked task with impossible calendar date 2026-02-30T00:00:00Z -> falls back to r.created_at.
    let bad_feb_task: Uuid = sqlx::query_scalar(
        r#"INSERT INTO records(workspace_id, kind, title, stage, notes, properties, created_at, updated_at)
           VALUES($1, 'task', 'Impossible Feb 30 task', 'TODO', 'Should fall back to created_at', $2, $3, $3)
           RETURNING id"#,
    )
    .bind(w)
    .bind(json!({"source": "twenty", "occurred_at": "2026-02-30T00:00:00Z"}))
    .bind(ts(2031, 6, 1, 12, 0, 0))
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO record_contacts(workspace_id, record_id, contact_id) VALUES($1, $2, $3)",
    )
    .bind(w)
    .bind(bad_feb_task)
    .bind(contact)
    .execute(&db)
    .await
    .unwrap();

    // 2. Contact-linked task whose occurred_at is impossible, but twenty_created_at is valid.
    let fallback_prop_task: Uuid = sqlx::query_scalar(
        r#"INSERT INTO records(workspace_id, kind, title, stage, notes, properties, created_at, updated_at)
           VALUES($1, 'task', 'Fallback property task', 'TODO', 'Uses valid twenty_created_at', $2, $3, $3)
           RETURNING id"#,
    )
    .bind(w)
    .bind(json!({
        "source": "twenty",
        "occurred_at": "2026-02-30T00:00:00Z",
        "twenty_created_at": "2031-06-02T12:00:00Z"
    }))
    .bind(ts(2031, 6, 10, 0, 0, 0))
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO record_contacts(workspace_id, record_id, contact_id) VALUES($1, $2, $3)",
    )
    .bind(w)
    .bind(fallback_prop_task)
    .bind(contact)
    .execute(&db)
    .await
    .unwrap();

    // 3. Contact-linked task with year 0000 -> pg_input_is_valid returns false, falls back to r.created_at.
    let year_zero_task: Uuid = sqlx::query_scalar(
        r#"INSERT INTO records(workspace_id, kind, title, stage, notes, properties, created_at, updated_at)
           VALUES($1, 'task', 'Year zero task', 'TODO', 'Should fall back to created_at', $2, $3, $3)
           RETURNING id"#,
    )
    .bind(w)
    .bind(json!({"occurred_at": "0000-01-01T00:00:00Z"}))
    .bind(ts(2031, 6, 3, 12, 0, 0))
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO record_contacts(workspace_id, record_id, contact_id) VALUES($1, $2, $3)",
    )
    .bind(w)
    .bind(year_zero_task)
    .bind(contact)
    .execute(&db)
    .await
    .unwrap();

    // 4. Context event with out-of-range timezone offset +23:00 -> falls back to e.created_at.
    sqlx::query(
        "INSERT INTO events(workspace_id, actor_id, contact_id, kind, detail, created_at) \
         VALUES($1, $2, $3, 'memory.added', $4, $5)",
    )
    .bind(w)
    .bind(owner.id)
    .bind(contact)
    .bind(json!({
        "source": "twenty",
        "text": "Invalid tz offset note",
        "occurred_at": "2026-02-28T00:00:00+23:00"
    }))
    .bind(ts(2031, 6, 4, 12, 0, 0))
    .execute(&db)
    .await
    .unwrap();

    // 5. Inbound message event with impossible date 2026-02-30T00:00:00Z -> falls back to e.created_at.
    sqlx::query(
        "INSERT INTO events(workspace_id, actor_id, contact_id, kind, detail, created_at) \
         VALUES($1, $2, $3, 'message.inbound', $4, $5)",
    )
    .bind(w)
    .bind(owner.id)
    .bind(contact)
    .bind(json!({
        "source": "unipile",
        "channel": "email",
        "body": "Inbound with impossible date",
        "occurred_at": "2026-02-30T00:00:00Z"
    }))
    .bind(ts(2031, 6, 5, 12, 0, 0))
    .execute(&db)
    .await
    .unwrap();

    let list = run(&db, &agent, "conversation_list", json!({}))
        .await
        .unwrap();
    let convs = list["conversations"].as_array().unwrap();
    assert_eq!(convs.len(), 1);
    assert_eq!(convs[0]["contact_id"], contact.to_string());
    assert_eq!(convs[0]["historical_context_count"], 4);
    assert_eq!(convs[0]["last_message_at"], json!(ts(2031, 6, 5, 12, 0, 0)));

    let thread = run(
        &db,
        &agent,
        "conversation_thread",
        json!({"contact_id": contact, "order": "asc"}),
    )
    .await
    .unwrap();
    let items = thread["items"].as_array().unwrap();
    assert_eq!(items.len(), 5);
    let timestamps: Vec<Value> = items.iter().map(|it| it["occurred_at"].clone()).collect();
    assert_eq!(
        timestamps,
        vec![
            json!(ts(2031, 6, 1, 12, 0, 0)),
            json!(ts(2031, 6, 2, 12, 0, 0)),
            json!(ts(2031, 6, 3, 12, 0, 0)),
            json!(ts(2031, 6, 4, 12, 0, 0)),
            json!(ts(2031, 6, 5, 12, 0, 0)),
        ]
    );
}

#[sqlx::test]
async fn conversation_list_separates_outbound_sent_simulated_pending_and_ignores_unsent(
    db: PgPool,
) {
    let w = make_workspace(&db, "Outbound Counts Workspace").await;
    let owner = make_actor(&db, w, "Owner", true, true, true, true, "deny", "review").await;
    let agent = make_actor(&db, w, "Agent", false, true, true, true, "review", "review").await;

    let unsent_only = make_contact(
        &db,
        w,
        "Unsent Only",
        "unsent@counts.example.invalid",
        "Counts Co",
        "",
    )
    .await;
    let rejected_only = make_contact(
        &db,
        w,
        "Rejected Only",
        "rejected@counts.example.invalid",
        "Counts Co",
        "",
    )
    .await;
    let mixed = make_contact(
        &db,
        w,
        "Mixed Real",
        "mixed@counts.example.invalid",
        "Counts Co",
        "",
    )
    .await;

    let li_sender = make_sender(
        &db,
        w,
        "LI Sender",
        "linkedin",
        "https://www.linkedin.com/in/counts-founder/",
        "simulation",
        true,
    )
    .await;

    // 1. unsent_only: pending, rejected, cancelled, simulated actions + prepared/cancelled LI + pending/rejected/cancelled broadcasts.
    for (status, at) in [
        ("pending", ts(2031, 7, 5, 10, 0, 0)),
        ("rejected", ts(2031, 7, 6, 10, 0, 0)),
        ("cancelled", ts(2031, 7, 7, 10, 0, 0)),
        ("simulated", ts(2031, 7, 8, 10, 0, 0)),
    ] {
        sqlx::query(
            r#"INSERT INTO actions(
                   workspace_id, actor_id, contact_id, contact_version,
                   recipient, subject, body, status, channel, created_at
               )
               VALUES($1, $2, $3, 1, 'unsent@counts.example.invalid', 'Draft', 'Body', $4, 'email', $5)"#,
        )
        .bind(w)
        .bind(agent.id)
        .bind(unsent_only)
        .bind(status)
        .bind(at)
        .execute(&db)
        .await
        .unwrap();
    }

    sqlx::query(
        r#"INSERT INTO linkedin_invitations(
               workspace_id, contact_id, contact_version, sender_id,
               canonical_member_id, public_identifier, linkedin_url,
               note_draft, status, prepared_by_actor_id, prepared_at
           )
           VALUES($1, $2, 1, $3, 'ACoAAAOutbound001', 'unsent-only',
                  'https://www.linkedin.com/in/unsent-only/',
                  'Prepared note', 'prepared', $4, $5)"#,
    )
    .bind(w)
    .bind(unsent_only)
    .bind(li_sender)
    .bind(agent.id)
    .bind(ts(2031, 7, 9, 10, 0, 0))
    .execute(&db)
    .await
    .unwrap();

    sqlx::query(
        r#"INSERT INTO linkedin_invitations(
               workspace_id, contact_id, contact_version, sender_id,
               canonical_member_id, public_identifier, linkedin_url,
               note_draft, status, prepared_by_actor_id, prepared_at, decided_at
           )
           VALUES($1, $2, 1, $3, 'ACoAAAOutbound002', 'unsent-only-cancelled',
                  'https://www.linkedin.com/in/unsent-only-cancelled/',
                  'Cancelled note', 'cancelled', $4, $5, $5)"#,
    )
    .bind(w)
    .bind(unsent_only)
    .bind(li_sender)
    .bind(agent.id)
    .bind(ts(2031, 7, 10, 10, 0, 0))
    .execute(&db)
    .await
    .unwrap();

    let digest = "b".repeat(64);
    let pending_ed: Uuid = sqlx::query_scalar(
        r#"INSERT INTO broadcast_editions(
               workspace_id, actor_id, topic, subject, body_text,
               scheduled_at, max_recipients, recipient_count, content_sha256, status
           )
           VALUES($1, $2, 'news', 'Pending News', 'Body', $3, 10, 1, $4, 'pending_authorization')
           RETURNING id"#,
    )
    .bind(w)
    .bind(agent.id)
    .bind(ts(2031, 7, 11, 10, 0, 0))
    .bind(&digest)
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO broadcast_deliveries(
               workspace_id, contact_id, edition_id, contact_version, subscription_updated_at,
               recipient, topic, status, created_at
           )
           VALUES($1, $2, $3, 1, $4, 'unsent@counts.example.invalid', 'news', 'pending', $4)"#,
    )
    .bind(w)
    .bind(unsent_only)
    .bind(pending_ed)
    .bind(ts(2031, 7, 11, 10, 0, 0))
    .execute(&db)
    .await
    .unwrap();

    let rejected_ed: Uuid = sqlx::query_scalar(
        r#"INSERT INTO broadcast_editions(
               workspace_id, actor_id, topic, subject, body_text,
               scheduled_at, max_recipients, recipient_count, content_sha256, status
           )
           VALUES($1, $2, 'news', 'Rejected News', 'Body', $3, 10, 1, $4, 'rejected')
           RETURNING id"#,
    )
    .bind(w)
    .bind(agent.id)
    .bind(ts(2031, 7, 12, 10, 0, 0))
    .bind(&digest)
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO broadcast_deliveries(
               workspace_id, contact_id, edition_id, contact_version, subscription_updated_at,
               recipient, topic, status, created_at
           )
           VALUES($1, $2, $3, 1, $4, 'unsent@counts.example.invalid', 'news', 'rejected', $4)"#,
    )
    .bind(w)
    .bind(unsent_only)
    .bind(rejected_ed)
    .bind(ts(2031, 7, 12, 10, 0, 0))
    .execute(&db)
    .await
    .unwrap();

    let cancelled_ed: Uuid = sqlx::query_scalar(
        r#"INSERT INTO broadcast_editions(
               workspace_id, actor_id, topic, subject, body_text,
               scheduled_at, max_recipients, recipient_count, content_sha256,
               status, cancelled_by, cancelled_at
           )
           VALUES($1, $2, 'news', 'Cancelled News', 'Body', $3, 10, 1, $4, 'cancelled', $5, $3)
           RETURNING id"#,
    )
    .bind(w)
    .bind(agent.id)
    .bind(ts(2031, 7, 13, 10, 0, 0))
    .bind(&digest)
    .bind(owner.id)
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO broadcast_deliveries(
               workspace_id, contact_id, edition_id, contact_version, subscription_updated_at,
               recipient, topic, status, created_at
           )
           VALUES($1, $2, $3, 1, $4, 'unsent@counts.example.invalid', 'news', 'cancelled', $4)"#,
    )
    .bind(w)
    .bind(unsent_only)
    .bind(cancelled_ed)
    .bind(ts(2031, 7, 13, 10, 0, 0))
    .execute(&db)
    .await
    .unwrap();

    // 2. rejected_only: only rejected & cancelled drafts -> must not appear as a conversation.
    for status in ["rejected", "cancelled"] {
        sqlx::query(
            r#"INSERT INTO actions(
                   workspace_id, actor_id, contact_id, contact_version,
                   recipient, subject, body, status, channel, created_at
               )
               VALUES($1, $2, $3, 1, 'rejected@counts.example.invalid', 'No', 'Body', $4, 'email', $5)"#,
        )
        .bind(w)
        .bind(agent.id)
        .bind(rejected_only)
        .bind(status)
        .bind(ts(2031, 7, 14, 10, 0, 0))
        .execute(&db)
        .await
        .unwrap();
    }

    // 3. mixed: 2 real sends (2031-07-01 broadcast + 2031-07-02 LI sent) plus newer simulated/pending/rejected items.
    let sent_ed: Uuid = sqlx::query_scalar(
        r#"INSERT INTO broadcast_editions(
               workspace_id, actor_id, topic, subject, body_text,
               scheduled_at, max_recipients, recipient_count, content_sha256,
               status, authorized_by, authorized_at, authorized_content_sha256
           )
           VALUES($1, $2, 'news', 'Sent News', 'Body', $3, 10, 1, $4, 'completed', $5, $3, $4)
           RETURNING id"#,
    )
    .bind(w)
    .bind(agent.id)
    .bind(ts(2031, 7, 1, 10, 0, 0))
    .bind(&digest)
    .bind(owner.id)
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO broadcast_deliveries(
               workspace_id, contact_id, edition_id, contact_version, subscription_updated_at,
               recipient, topic, status, provider_message_id, sent_at, created_at
           )
           VALUES($1, $2, $3, 1, $4, 'mixed@counts.example.invalid', 'news', 'delivered', 're_mixed_1', $4, $4)"#,
    )
    .bind(w)
    .bind(mixed)
    .bind(sent_ed)
    .bind(ts(2031, 7, 1, 10, 0, 0))
    .execute(&db)
    .await
    .unwrap();

    sqlx::query(
        r#"INSERT INTO linkedin_invitations(
               workspace_id, contact_id, contact_version, sender_id,
               canonical_member_id, public_identifier, linkedin_url,
               note_draft, status, prepared_by_actor_id, prepared_at, sent_at
           )
           VALUES($1, $2, 1, $3, 'ACoAAAOutbound003', 'mixed-contact',
                  'https://www.linkedin.com/in/mixed-contact/',
                  'Sent note', 'sent', $4, $5, $6)"#,
    )
    .bind(w)
    .bind(mixed)
    .bind(li_sender)
    .bind(agent.id)
    .bind(ts(2031, 7, 2, 9, 0, 0))
    .bind(ts(2031, 7, 2, 10, 0, 0))
    .execute(&db)
    .await
    .unwrap();

    for (status, at) in [
        ("simulated", ts(2031, 7, 20, 10, 0, 0)),
        ("pending", ts(2031, 7, 21, 10, 0, 0)),
        ("rejected", ts(2031, 7, 22, 10, 0, 0)),
    ] {
        sqlx::query(
            r#"INSERT INTO actions(
                   workspace_id, actor_id, contact_id, contact_version,
                   recipient, subject, body, status, channel, created_at
               )
               VALUES($1, $2, $3, 1, 'mixed@counts.example.invalid', 'Later', 'Body', $4, 'email', $5)"#,
        )
        .bind(w)
        .bind(agent.id)
        .bind(mixed)
        .bind(status)
        .bind(at)
        .execute(&db)
        .await
        .unwrap();
    }

    let list = run(&db, &agent, "conversation_list", json!({}))
        .await
        .unwrap();
    let rows = list["conversations"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .all(|r| r["contact_id"] != rejected_only.to_string())
    );

    let unsent_row = rows
        .iter()
        .find(|r| r["contact_id"] == unsent_only.to_string())
        .unwrap();
    assert_eq!(unsent_row["outbound_count"], 0);
    assert_eq!(unsent_row["outbound_sent_count"], 0);
    assert_eq!(unsent_row["outbound_simulated_count"], 1);
    assert_eq!(unsent_row["outbound_pending_count"], 3);
    assert!(unsent_row["last_outbound_at"].is_null());

    let mixed_row = rows
        .iter()
        .find(|r| r["contact_id"] == mixed.to_string())
        .unwrap();
    assert_eq!(mixed_row["outbound_count"], 2);
    assert_eq!(mixed_row["outbound_sent_count"], 2);
    assert_eq!(mixed_row["outbound_simulated_count"], 1);
    assert_eq!(mixed_row["outbound_pending_count"], 1);
    assert_eq!(
        mixed_row["last_outbound_at"],
        json!(ts(2031, 7, 2, 10, 0, 0))
    );

    // direction=outbound matches ONLY contacts with real sent outbound messages.
    let outbound_only = run(
        &db,
        &agent,
        "conversation_list",
        json!({"direction": "outbound"}),
    )
    .await
    .unwrap();
    let out_rows = outbound_only["conversations"].as_array().unwrap();
    assert_eq!(out_rows.len(), 1);
    assert_eq!(out_rows[0]["contact_id"], mixed.to_string());
}

#[sqlx::test]
async fn conversation_reply_with_plan_id_merges_existing_steps_by_default_and_supports_explicit_replace(
    db: PgPool,
) {
    let w = make_workspace(&db, "Plan Merge Workspace").await;
    let owner = make_actor(&db, w, "Owner", true, true, true, true, "deny", "review").await;
    let agent = make_actor(
        &db, w, "Agent", false, true, true, false, "review", "review",
    )
    .await;
    let contact = make_contact(
        &db,
        w,
        "Nadia Sequence",
        "nadia@seq.example.invalid",
        "Seq Co",
        "",
    )
    .await;
    let email_sender = make_sender(
        &db,
        w,
        "Seq Desk",
        "email",
        "desk@seq.example.invalid",
        "simulation",
        true,
    )
    .await;

    let audience = agent_cmd(
        &db,
        &agent,
        "audience_save",
        json!({"name": "Seq Audience", "contact_ids": [contact]}),
    )
    .await;
    let campaign = agent_cmd(
        &db,
        &agent,
        "campaign_save",
        json!({"name": "Seq Campaign", "audience_id": audience["id"]}),
    )
    .await;

    // Create a 2-step plan and have the owner approve v1.
    let initial = agent_cmd(
        &db,
        &agent,
        "plan_save",
        json!({
            "campaign_id": campaign["id"],
            "contact_id": contact,
            "contact_version": 1,
            "touches": [
                {
                    "channel": "email",
                    "sender_id": email_sender,
                    "subject": "Step 1",
                    "body": "First sequence touch",
                    "due_at": "2031-08-01T10:00:00Z"
                },
                {
                    "channel": "email",
                    "sender_id": email_sender,
                    "subject": "Step 2",
                    "body": "Second sequence touch",
                    "due_at": "2031-08-05T10:00:00Z"
                }
            ]
        }),
    )
    .await;
    let plan_id: Uuid = initial["id"].as_str().unwrap().parse().unwrap();
    let touch1_id: Uuid = initial["touches"][0]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let touch2_id: Uuid = initial["touches"][1]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let approved = owner_cmd(
        &db,
        &owner,
        "plan_decide",
        json!({"id": plan_id, "version": 1, "approve": true}),
    )
    .await;
    assert_eq!(approved["approval"], "approved");

    // Mark step 1 as already acted on (delivered in simulation) while step 2 remains unsent.
    sqlx::query(
        r#"INSERT INTO actions(
               workspace_id, actor_id, contact_id, contact_version,
               recipient, subject, body, status, channel,
               sender_id, plan_id, plan_version, touch_id
           )
           SELECT p.workspace_id, p.actor_id, p.contact_id, p.contact_version,
                  t.recipient, t.subject, t.body, 'simulated', t.channel,
                  t.sender_id, p.id, p.version, t.id
           FROM outreach_plans p
           JOIN plan_touches t
             ON t.workspace_id = p.workspace_id AND t.plan_id = p.id
           WHERE p.workspace_id = $1 AND p.id = $2 AND t.id = $3"#,
    )
    .bind(w)
    .bind(plan_id)
    .bind(touch1_id)
    .execute(&db)
    .await
    .unwrap();

    // replace without plan_id is rejected.
    assert!(
        run(
            &db,
            &agent,
            "conversation_reply",
            json!({
                "request_id": "replace-without-plan",
                "contact_id": contact,
                "contact_version": 1,
                "channel": "email",
                "subject": "No plan",
                "body": "Must fail",
                "replace": true
            })
        )
        .await
        .is_err()
    );

    // 1. Default (replace omitted / false) merges with remaining unsent step 2 and invalidates prior approval.
    let merge_req = json!({
        "request_id": "reply-plan-merge-1",
        "contact_id": contact,
        "contact_version": 1,
        "channel": "email",
        "subject": "Step 3 reply",
        "body": "Contextual 1:1 reply added to sequence",
        "plan_id": plan_id,
        "plan_version": 1,
        "sender_id": email_sender,
        "due_at": "2031-08-03T10:00:00Z"
    });
    let merged = run(&db, &agent, "conversation_reply", merge_req.clone())
        .await
        .unwrap();
    assert_eq!(merged["proposed"], true);
    assert_eq!(merged["delegated_tool"], "plan_save");
    assert_eq!(merged["requires_approval"], true);
    assert_eq!(merged["result"]["version"], 2);
    assert_eq!(merged["result"]["approval"], "invalidated");

    let merged_touches = merged["result"]["touches"].as_array().unwrap();
    assert_eq!(merged_touches.len(), 3);
    assert_eq!(merged_touches[0]["id"], touch1_id.to_string());
    assert!(!merged_touches[0]["delivery_id"].is_null());
    assert_eq!(merged_touches[1]["subject"], "Step 3 reply");
    assert!(merged_touches[1]["delivery_id"].is_null());
    assert_eq!(merged_touches[2]["id"], touch2_id.to_string());
    assert_eq!(merged_touches[2]["subject"], "Step 2");
    assert_eq!(merged_touches[2]["body"], "Second sequence touch");
    assert!(merged_touches[2]["delivery_id"].is_null());

    // Exact idempotent retry replays v2 cleanly without duplicating touches.
    let merge_retry = run(&db, &agent, "conversation_reply", merge_req)
        .await
        .unwrap();
    assert_eq!(merge_retry["result"]["version"], 2);
    assert_eq!(
        merge_retry["result"]["touches"].as_array().unwrap().len(),
        3
    );

    // Reusing the same request_id with replace=true conflicts.
    let merge_conflict = run(
        &db,
        &agent,
        "conversation_reply",
        json!({
            "request_id": "reply-plan-merge-1",
            "contact_id": contact,
            "contact_version": 1,
            "channel": "email",
            "subject": "Step 3 reply",
            "body": "Contextual 1:1 reply added to sequence",
            "plan_id": plan_id,
            "plan_version": 1,
            "replace": true,
            "sender_id": email_sender,
            "due_at": "2031-08-03T10:00:00Z"
        }),
    )
    .await
    .unwrap_err();
    assert!(
        merge_conflict
            .to_string()
            .contains("Idempotency key belongs to a different intent"),
        "{merge_conflict}"
    );

    // 2. Explicit replace=true replaces remaining undelivered steps while preserving delivered history.
    let reapproved = owner_cmd(
        &db,
        &owner,
        "plan_decide",
        json!({"id": plan_id, "version": 2, "approve": true}),
    )
    .await;
    assert_eq!(reapproved["approval"], "approved");

    let replace_req = json!({
        "request_id": "reply-plan-replace-1",
        "contact_id": contact,
        "contact_version": 1,
        "channel": "email",
        "subject": "Step 4 replacement",
        "body": "Replaces all remaining unsent steps",
        "plan_id": plan_id,
        "plan_version": 2,
        "replace": true,
        "sender_id": email_sender,
        "due_at": "2031-08-04T10:00:00Z"
    });
    let replaced = run(&db, &agent, "conversation_reply", replace_req.clone())
        .await
        .unwrap();
    assert_eq!(replaced["proposed"], true);
    assert_eq!(replaced["requires_approval"], true);
    assert_eq!(replaced["result"]["version"], 3);
    assert_eq!(replaced["result"]["approval"], "invalidated");

    let replaced_touches = replaced["result"]["touches"].as_array().unwrap();
    assert_eq!(replaced_touches.len(), 2);
    assert_eq!(replaced_touches[0]["id"], touch1_id.to_string());
    assert!(!replaced_touches[0]["delivery_id"].is_null());
    assert_eq!(replaced_touches[1]["subject"], "Step 4 replacement");
    assert!(replaced_touches[1]["delivery_id"].is_null());

    // Exact idempotent retry of replace=true succeeds, while switching to replace=false conflicts.
    let replace_retry = run(&db, &agent, "conversation_reply", replace_req)
        .await
        .unwrap();
    assert_eq!(replace_retry["result"]["version"], 3);

    let replace_conflict = run(
        &db,
        &agent,
        "conversation_reply",
        json!({
            "request_id": "reply-plan-replace-1",
            "contact_id": contact,
            "contact_version": 1,
            "channel": "email",
            "subject": "Step 4 replacement",
            "body": "Replaces all remaining unsent steps",
            "plan_id": plan_id,
            "plan_version": 2,
            "replace": false,
            "sender_id": email_sender,
            "due_at": "2031-08-04T10:00:00Z"
        }),
    )
    .await
    .unwrap_err();
    assert!(
        replace_conflict
            .to_string()
            .contains("Idempotency key belongs to a different intent"),
        "{replace_conflict}"
    );
}

#[sqlx::test]
async fn conversation_results_report_email_available_for_placeholder_and_real_emails(db: PgPool) {
    let w = make_workspace(&db, "Email Availability Workspace").await;
    let owner = make_actor(&db, w, "Owner", true, true, true, true, "deny", "review").await;
    let agent = make_actor(
        &db, w, "Agent", false, true, true, false, "review", "review",
    )
    .await;

    let real_contact = make_contact(
        &db,
        w,
        "Real Email",
        "real@avail.example.invalid",
        "Real Co",
        "",
    )
    .await;
    let placeholder_contact = make_contact(
        &db,
        w,
        "No Email",
        "twenty-42@no-email.invalid",
        "Twenty Co",
        "",
    )
    .await;
    set_contact_address(
        &db,
        w,
        placeholder_contact,
        "linkedin",
        "https://www.linkedin.com/in/no-email-contact/",
    )
    .await;

    for (cid, ch, body) in [
        (real_contact, "email", "Hello from real email"),
        (placeholder_contact, "linkedin", "Hello from LinkedIn only"),
    ] {
        sqlx::query(
            "INSERT INTO events(workspace_id, actor_id, contact_id, kind, detail, created_at) \
             VALUES($1, $2, $3, 'message.inbound', $4, $5)",
        )
        .bind(w)
        .bind(owner.id)
        .bind(cid)
        .bind(json!({"source": "unipile", "channel": ch, "body": body}))
        .bind(ts(2031, 9, 1, 10, 0, 0))
        .execute(&db)
        .await
        .unwrap();
    }

    let list = run(&db, &agent, "conversation_list", json!({}))
        .await
        .unwrap();
    let rows = list["conversations"].as_array().unwrap();
    assert_eq!(rows.len(), 2);

    let real_row = rows
        .iter()
        .find(|r| r["contact_id"] == real_contact.to_string())
        .unwrap();
    assert_eq!(real_row["email_available"], true);
    assert_eq!(real_row["contact"]["email_available"], true);
    assert_eq!(
        real_row["contact"]["addresses"]["email"],
        "real@avail.example.invalid"
    );

    let placeholder_row = rows
        .iter()
        .find(|r| r["contact_id"] == placeholder_contact.to_string())
        .unwrap();
    assert_eq!(placeholder_row["email_available"], false);
    assert_eq!(placeholder_row["contact"]["email_available"], false);
    assert!(
        placeholder_row["contact"]["addresses"]
            .get("email")
            .is_none()
    );
    assert_eq!(
        placeholder_row["contact"]["addresses"]["linkedin"],
        "https://www.linkedin.com/in/no-email-contact/"
    );

    let thread = run(
        &db,
        &agent,
        "conversation_thread",
        json!({"contact_id": placeholder_contact}),
    )
    .await
    .unwrap();
    assert_eq!(thread["email_available"], false);
    assert_eq!(thread["contact"]["email_available"], false);
    assert!(thread["contact"]["addresses"].get("email").is_none());
    assert_eq!(
        thread["contact"]["addresses"]["linkedin"],
        "https://www.linkedin.com/in/no-email-contact/"
    );

    // Email reply to a placeholder contact is refused; LinkedIn handoff exposes email_available=false.
    assert!(
        run(
            &db,
            &agent,
            "conversation_reply",
            json!({
                "request_id": "placeholder-email-1",
                "contact_id": placeholder_contact,
                "contact_version": 1,
                "channel": "email",
                "subject": "Hi",
                "body": "Cannot send email"
            })
        )
        .await
        .is_err()
    );

    let handoff = run(
        &db,
        &agent,
        "conversation_reply",
        json!({
            "request_id": "placeholder-li-1",
            "contact_id": placeholder_contact,
            "contact_version": 1,
            "channel": "linkedin",
            "body": "Following up on LinkedIn"
        }),
    )
    .await
    .unwrap();
    assert_eq!(handoff["mode"], "plans_handoff");
    assert_eq!(handoff["handoff"]["contact"]["email_available"], false);
}
