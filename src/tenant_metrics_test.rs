//! Unit and disposable PostgreSQL tests for `src/tenant_metrics.rs` and `0024_meter.sql`.
//! All people, organizations, and addresses are fictional.

use super::*;
use std::collections::BTreeSet;

fn unique_key_hash() -> Vec<u8> {
    let mut bytes = Vec::with_capacity(32);
    bytes.extend_from_slice(Uuid::new_v4().as_bytes());
    bytes.extend_from_slice(Uuid::new_v4().as_bytes());
    bytes
}

async fn insert_org(
    db: &PgPool,
    name: &str,
    kind: &str,
    owner_email: Option<&str>,
    plan: &str,
    status: &str,
) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO organizations(name, kind, owner_email, plan, status) \
         VALUES($1, $2, $3, $4, $5) RETURNING id",
    )
    .bind(name)
    .bind(kind)
    .bind(owner_email)
    .bind(plan)
    .bind(status)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn insert_workspace(db: &PgPool, org: Uuid, name: &str, brand: Value) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO workspaces(name, organization_id, brand) VALUES($1, $2, $3) RETURNING id",
    )
    .bind(name)
    .bind(org)
    .bind(brand)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn insert_actor(db: &PgPool, ws: Uuid, name: &str, human: bool, enabled: bool) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO actors(workspace_id, name, key_hash, human, enabled, can_write, send_mode) \
         VALUES($1, $2, $3, $4, $5, true, $6) RETURNING id",
    )
    .bind(ws)
    .bind(name)
    .bind(unique_key_hash())
    .bind(human)
    .bind(enabled)
    .bind(if human { "deny" } else { "review" })
    .fetch_one(db)
    .await
    .unwrap()
}

async fn insert_member(
    db: &PgPool,
    ws: Uuid,
    name: &str,
    email: &str,
    role: &str,
    human: bool,
    enabled: bool,
) -> Uuid {
    let actor = insert_actor(db, ws, name, human, enabled).await;
    sqlx::query(
        "INSERT INTO workspace_members(workspace_id, actor_id, email, role) \
         VALUES($1, $2, $3, $4)",
    )
    .bind(ws)
    .bind(actor)
    .bind(email)
    .bind(role)
    .execute(db)
    .await
    .unwrap();
    actor
}

async fn insert_contact(db: &PgPool, ws: Uuid, name: &str, email: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO contacts(workspace_id, name, email) VALUES($1, $2, $3) RETURNING id",
    )
    .bind(ws)
    .bind(name)
    .bind(email)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn insert_campaign(
    db: &PgPool,
    ws: Uuid,
    contact: Uuid,
    name: &str,
    status: &str,
) -> (Uuid, Uuid) {
    let audience: Uuid =
        sqlx::query_scalar("INSERT INTO audiences(workspace_id, name) VALUES($1, $2) RETURNING id")
            .bind(ws)
            .bind(format!("{name} audience"))
            .fetch_one(db)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO audience_members(workspace_id, audience_id, contact_id) VALUES($1, $2, $3)",
    )
    .bind(ws)
    .bind(audience)
    .bind(contact)
    .execute(db)
    .await
    .unwrap();
    let campaign: Uuid = sqlx::query_scalar(
        "INSERT INTO campaigns(workspace_id, audience_id, name, status) \
         VALUES($1, $2, $3, $4) RETURNING id",
    )
    .bind(ws)
    .bind(audience)
    .bind(name)
    .bind(status)
    .fetch_one(db)
    .await
    .unwrap();
    (audience, campaign)
}

async fn insert_broadcast_delivery(
    db: &PgPool,
    ws: Uuid,
    actor: Uuid,
    contact: Uuid,
    status: &str,
    prior_month: bool,
) {
    let sha = "a".repeat(64);
    let edition: Uuid = sqlx::query_scalar(
        "INSERT INTO broadcast_editions(\
             workspace_id, actor_id, topic, subject, body_text, scheduled_at, \
             max_recipients, recipient_count, content_sha256, status, \
             authorized_by, authorized_at, authorized_content_sha256\
         ) VALUES(\
             $1, $2, 'weekly', 'Weekly Update', 'Hello there', now(), \
             10, 1, $3, 'sending', $2, now(), $3\
         ) RETURNING id",
    )
    .bind(ws)
    .bind(actor)
    .bind(&sha)
    .fetch_one(db)
    .await
    .unwrap();

    if prior_month {
        sqlx::query(
            "INSERT INTO broadcast_deliveries(\
                 workspace_id, contact_id, edition_id, contact_version, subscription_updated_at, \
                 recipient, topic, status, sent_at, created_at\
             ) VALUES(\
                 $1, $2, $3, 1, now(), 'c@example.invalid', 'weekly', $4, \
                 (date_trunc('month', now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC') - interval '1 second', \
                 (date_trunc('month', now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC') - interval '1 day'\
             )",
        )
        .bind(ws)
        .bind(contact)
        .bind(edition)
        .bind(status)
        .execute(db)
        .await
        .unwrap();
    } else {
        sqlx::query(
            "INSERT INTO broadcast_deliveries(\
                 workspace_id, contact_id, edition_id, contact_version, subscription_updated_at, \
                 recipient, topic, status, sent_at\
             ) VALUES(\
                 $1, $2, $3, 1, now(), 'c@example.invalid', 'weekly', $4, now()\
             )",
        )
        .bind(ws)
        .bind(contact)
        .bind(edition)
        .bind(status)
        .execute(db)
        .await
        .unwrap();
    }
}

#[test]
fn normalize_email_handles_case_whitespace_and_malformed_inputs() {
    assert_eq!(
        normalize_email("  Alice.Owner@Example.Invalid  ").as_deref(),
        Some("alice.owner@example.invalid")
    );
    assert!(normalize_email("").is_none());
    assert!(normalize_email("   \t  ").is_none());
    assert!(normalize_email("alice\0@example.invalid").is_none());
    assert!(normalize_email("alice\n@example.invalid").is_none());
    assert!(normalize_email("alice\r@example.invalid").is_none());
    assert!(normalize_email(&"a".repeat(321)).is_none());
    assert!(normalize_email(&format!("{}a@b.co", " ".repeat(2_000))).is_none());
}

#[test]
fn sanitize_title_and_bound_text_handle_utf8_control_chars_and_huge_strings() {
    assert_eq!(
        sanitize_title("  Hello\r\n\tworld   from   Comet  ", 200, "Reply"),
        "Hello world from Comet"
    );
    assert_eq!(sanitize_title(" \0\r\n\t ", 200, "Reply"), "Reply");
    assert_eq!(sanitize_title("abcd ef", 5, "Reply"), "abcd");
    assert_eq!(sanitize_title("abcd ef", 6, "Reply"), "abcd e");

    let emojis = "🚀".repeat(500);
    let clipped = sanitize_title(&emojis, MAX_TITLE_CHARS, "Reply");
    assert_eq!(clipped.chars().count(), MAX_TITLE_CHARS);

    assert_eq!(bound_text("Acme\nCorp", 64, "Fallback"), "Acme Corp");
    assert_eq!(bound_text("\0\r\n", 64, "Fallback"), "Fallback");
    let huge_name = "é".repeat(1_000);
    assert_eq!(
        bound_text(&huge_name, MAX_NAME_CHARS, "").chars().count(),
        MAX_NAME_CHARS
    );
}

#[test]
fn parse_brand_guards_malformed_and_huge_payloads() {
    assert_eq!(
        parse_brand(r##"{"primary":"#112233","name":"Acme"}"##),
        json!({"primary": "#112233", "name": "Acme"})
    );
    assert_eq!(parse_brand("{}"), json!({}));
    assert_eq!(parse_brand("[1, 2, 3]"), json!({}));
    assert_eq!(parse_brand(r#""string""#), json!({}));
    assert_eq!(parse_brand("42"), json!({}));
    assert_eq!(parse_brand("null"), json!({}));
    assert_eq!(parse_brand("{invalid"), json!({}));

    let huge = format!(r#"{{"blob":"{}"}}"#, "x".repeat(MAX_BRAND_BYTES + 10));
    assert_eq!(parse_brand(&huge), json!({}));

    let mut deep = String::new();
    for _ in 0..200 {
        deep.push_str(r#"{"a":"#);
    }
    deep.push('1');
    for _ in 0..200 {
        deep.push('}');
    }
    assert_eq!(parse_brand(&deep), json!({}));
}

#[sqlx::test]
async fn workspaces_scopes_enabled_human_members_and_aggregates_counts(db: PgPool) {
    let agency = insert_org(
        &db,
        "Northstar Agency",
        "agency",
        Some("alice@example.invalid"),
        "agency",
        "active",
    )
    .await;
    let direct = insert_org(
        &db,
        "Solo Direct",
        "direct",
        Some("carol@example.invalid"),
        "trial",
        "trialing",
    )
    .await;

    let ws_main = insert_workspace(
        &db,
        agency,
        "Alpha Client",
        json!({"accent": "#2563eb", "logo": "https://example.invalid/a.png"}),
    )
    .await;
    let ws_empty = insert_workspace(&db, agency, "Beta Client", json!({})).await;
    let ws_disabled = insert_workspace(&db, agency, "Disabled Client", json!({})).await;
    let ws_nonhuman = insert_workspace(&db, agency, "Bot Member Client", json!({})).await;
    let ws_other = insert_workspace(&db, direct, "Carol Workspace", json!({})).await;

    let alice_main = insert_member(
        &db,
        ws_main,
        "Alice Owner",
        "alice@example.invalid",
        "owner",
        true,
        true,
    )
    .await;
    let _bob_disabled = insert_member(
        &db,
        ws_main,
        "Bob Disabled",
        "bob@example.invalid",
        "admin",
        true,
        false,
    )
    .await;
    let agent_main = insert_actor(&db, ws_main, "Outreach Bot", false, true).await;

    let _alice_beta = insert_member(
        &db,
        ws_empty,
        "Alice Approver",
        "alice@example.invalid",
        "approver",
        true,
        true,
    )
    .await;
    let _alice_off = insert_member(
        &db,
        ws_disabled,
        "Alice Disabled",
        "alice@example.invalid",
        "owner",
        true,
        false,
    )
    .await;
    let _alice_bot = insert_member(
        &db,
        ws_nonhuman,
        "Alice NonHuman",
        "alice@example.invalid",
        "operator",
        false,
        true,
    )
    .await;
    let _carol_owner = insert_member(
        &db,
        ws_other,
        "Carol Owner",
        "carol@example.invalid",
        "owner",
        true,
        true,
    )
    .await;

    // Contacts (2 in ws_main)
    let c1 = insert_contact(&db, ws_main, "Priya Shah", "priya@example.invalid").await;
    let c2 = insert_contact(&db, ws_main, "Sam Rivera", "sam@example.invalid").await;

    // Campaigns (2 in ws_main: 1 active, 1 cancelled)
    let (aud1, camp1) = insert_campaign(&db, ws_main, c1, "Spring Launch", "active").await;
    let (aud2, camp2) = insert_campaign(&db, ws_main, c2, "Old Cancelled", "cancelled").await;

    // 1) Pending one-off action (+1) and a simulated action (not pending)
    sqlx::query(
        "INSERT INTO actions(\
             workspace_id, actor_id, contact_id, contact_version, recipient, subject, body, status\
         ) VALUES\
             ($1, $2, $3, 1, 'priya@example.invalid', 'Follow up', 'Hi Priya', 'pending'),\
             ($1, $2, $4, 1, 'sam@example.invalid', 'Already sent', 'Hi Sam', 'simulated')",
    )
    .bind(ws_main)
    .bind(agent_main)
    .bind(c1)
    .bind(c2)
    .execute(&db)
    .await
    .unwrap();

    // 2) Simulated newsletter edition with 2 pending recipient actions -> counts as 1 pending edition
    let sim_ed: Uuid = sqlx::query_scalar(
        "INSERT INTO editions(workspace_id, actor_id, topic, subject, body) \
         VALUES($1, $2, 'notes', 'Monthly Notes', 'Hello subscribers') RETURNING id",
    )
    .bind(ws_main)
    .bind(agent_main)
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO actions(\
             workspace_id, actor_id, contact_id, contact_version, recipient, subject, body, \
             status, edition_id\
         ) VALUES\
             ($1, $2, $3, 1, 'priya@example.invalid', 'Monthly Notes', 'Hi', 'pending', $5),\
             ($1, $2, $4, 1, 'sam@example.invalid', 'Monthly Notes', 'Hi', 'pending', $5)",
    )
    .bind(ws_main)
    .bind(agent_main)
    .bind(c1)
    .bind(c2)
    .bind(sim_ed)
    .execute(&db)
    .await
    .unwrap();

    // 3) Real broadcast newsletter pending_authorization (+1) and rejected (not pending)
    let sha = "b".repeat(64);
    sqlx::query(
        "INSERT INTO broadcast_editions(\
             workspace_id, actor_id, topic, subject, body_text, scheduled_at, \
             max_recipients, recipient_count, content_sha256, status\
         ) VALUES\
             ($1, $2, 'digest', 'Q2 Digest', 'Body', now(), 10, 2, $3, 'pending_authorization'),\
             ($1, $2, 'digest', 'Declined Digest', 'Body', now(), 10, 2, $3, 'rejected')",
    )
    .bind(ws_main)
    .bind(alice_main)
    .bind(&sha)
    .execute(&db)
    .await
    .unwrap();

    // 4) Pending campaign outreach plan (+1) and a plan in a cancelled campaign (not pending)
    sqlx::query(
        "INSERT INTO outreach_plans(\
             workspace_id, campaign_id, audience_id, contact_id, actor_id, contact_version, status\
         ) VALUES\
             ($1, $2, $3, $4, $5, 1, 'active'),\
             ($1, $6, $7, $8, $5, 1, 'active')",
    )
    .bind(ws_main)
    .bind(camp1)
    .bind(aud1)
    .bind(c1)
    .bind(agent_main)
    .bind(camp2)
    .bind(aud2)
    .bind(c2)
    .execute(&db)
    .await
    .unwrap();

    // 5) Prepared LinkedIn invitation (+1)
    let li_sender: Uuid = sqlx::query_scalar(
        "INSERT INTO sender_accounts(workspace_id, name, channel, address) \
         VALUES($1, 'LinkedIn Sim', 'linkedin', 'li-sim-1') RETURNING id",
    )
    .bind(ws_main)
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO linkedin_invitations(\
             workspace_id, contact_id, contact_version, sender_id, canonical_member_id, \
             linkedin_url, status, prepared_by_actor_id\
         ) VALUES(\
             $1, $2, 1, $3, 'ACoAABTestMember01', \
             'https://www.linkedin.com/in/priya-shah/', 'prepared', $4\
         )",
    )
    .bind(ws_main)
    .bind(c1)
    .bind(li_sender)
    .bind(agent_main)
    .execute(&db)
    .await
    .unwrap();

    // Replies (2 inbound + 1 non-reply event)
    sqlx::query(
        "INSERT INTO events(workspace_id, actor_id, contact_id, kind, detail) VALUES\
             ($1, $2, $3, 'message.inbound', '{\"body\":\"Sounds great!\"}'::jsonb),\
             ($1, $2, $4, 'message.inbound', '{\"subject\":\"Re: Hello\",\"body\":\"Yes\"}'::jsonb),\
             ($1, $2, $3, 'contact.created', '{\"name\":\"Priya Shah\"}'::jsonb)",
    )
    .bind(ws_main)
    .bind(alice_main)
    .bind(c1)
    .bind(c2)
    .execute(&db)
    .await
    .unwrap();

    // Case-insensitive + whitespace-trimmed email lookup
    let alice_ws = workspaces(&db, "  ALICE@Example.Invalid  ").await.unwrap();
    let arr = alice_ws.as_array().unwrap();
    assert_eq!(arr.len(), 2);

    assert_eq!(arr[0]["id"], json!(ws_main));
    assert_eq!(arr[0]["name"], "Alpha Client");
    assert_eq!(arr[0]["organization_id"], json!(agency));
    assert_eq!(arr[0]["organization"], "Northstar Agency");
    assert_eq!(arr[0]["kind"], "agency");
    assert_eq!(arr[0]["role"], "owner");
    assert_eq!(arr[0]["contacts"], 2);
    assert_eq!(arr[0]["campaigns"], 2);
    assert_eq!(arr[0]["pending"], 5);
    assert_eq!(arr[0]["replies"], 2);
    assert_eq!(
        arr[0]["brand"],
        json!({"accent": "#2563eb", "logo": "https://example.invalid/a.png"})
    );

    assert_eq!(arr[1]["id"], json!(ws_empty));
    assert_eq!(arr[1]["name"], "Beta Client");
    assert_eq!(arr[1]["role"], "approver");
    assert_eq!(arr[1]["contacts"], 0);
    assert_eq!(arr[1]["campaigns"], 0);
    assert_eq!(arr[1]["pending"], 0);
    assert_eq!(arr[1]["replies"], 0);
    assert_eq!(arr[1]["brand"], json!({}));

    // Disabled member, unknown email, and malformed inputs all return empty array.
    assert_eq!(
        workspaces(&db, "bob@example.invalid").await.unwrap(),
        json!([])
    );
    assert_eq!(workspaces(&db, "").await.unwrap(), json!([]));
    assert_eq!(
        workspaces(&db, "bad\0@example.invalid").await.unwrap(),
        json!([])
    );
    assert_eq!(
        workspaces(&db, &"x".repeat(50_000)).await.unwrap(),
        json!([])
    );

    // Carol only sees her own direct workspace.
    let carol_ws = workspaces(&db, "carol@example.invalid").await.unwrap();
    let carol_arr = carol_ws.as_array().unwrap();
    assert_eq!(carol_arr.len(), 1);
    assert_eq!(carol_arr[0]["id"], json!(ws_other));
    assert_eq!(carol_arr[0]["kind"], "direct");
    assert_eq!(carol_arr[0]["role"], "owner");
}

#[sqlx::test]
async fn inbox_unifies_pending_approvals_and_replies_scoped_and_capped_at_100(db: PgPool) {
    let org = insert_org(&db, "Acme Org", "agency", None, "agency", "active").await;
    let ws1 = insert_workspace(&db, org, "Workspace One", json!({})).await;
    let ws2 = insert_workspace(&db, org, "Workspace Two", json!({})).await;
    let ws_disabled = insert_workspace(&db, org, "Disabled WS", json!({})).await;
    let ws_secret = insert_workspace(&db, org, "Unauthorized WS", json!({})).await;

    let alice1 = insert_member(
        &db,
        ws1,
        "Alice One",
        "alice@example.invalid",
        "owner",
        true,
        true,
    )
    .await;
    let agent1 = insert_actor(&db, ws1, "Bot One", false, true).await;
    let alice2 = insert_member(
        &db,
        ws2,
        "Alice Two",
        "alice@example.invalid",
        "approver",
        true,
        true,
    )
    .await;
    let alice_off = insert_member(
        &db,
        ws_disabled,
        "Alice Off",
        "alice@example.invalid",
        "owner",
        true,
        false,
    )
    .await;
    let carol = insert_member(
        &db,
        ws_secret,
        "Carol Secret",
        "carol@example.invalid",
        "owner",
        true,
        true,
    )
    .await;

    let c1 = insert_contact(&db, ws1, "Priya Shah", "priya@example.invalid").await;
    let c2 = insert_contact(&db, ws2, "Sam Rivera", "sam@example.invalid").await;
    let c_off = insert_contact(&db, ws_disabled, "Hidden Off", "off@example.invalid").await;
    let c_sec = insert_contact(&db, ws_secret, "Hidden Secret", "sec@example.invalid").await;

    // ws1: pending one-off message, pending broadcast, pending campaign plan
    sqlx::query(
        "INSERT INTO actions(\
             workspace_id, actor_id, contact_id, contact_version, recipient, subject, body, status\
         ) VALUES($1, $2, $3, 1, 'priya@example.invalid', 'One-off draft', 'Hi', 'pending')",
    )
    .bind(ws1)
    .bind(agent1)
    .bind(c1)
    .execute(&db)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO broadcast_editions(\
             workspace_id, actor_id, topic, subject, body_text, scheduled_at, \
             max_recipients, recipient_count, content_sha256, status\
         ) VALUES($1, $2, 'news', 'May Newsletter', 'Body', now(), 10, 1, $3, 'pending_authorization')",
    )
    .bind(ws1)
    .bind(alice1)
    .bind("c".repeat(64))
    .execute(&db)
    .await
    .unwrap();

    let (aud1, camp1) = insert_campaign(&db, ws1, c1, "Q2 Outreach", "active").await;
    sqlx::query(
        "INSERT INTO outreach_plans(\
             workspace_id, campaign_id, audience_id, contact_id, actor_id, contact_version\
         ) VALUES($1, $2, $3, $4, $5, 1)",
    )
    .bind(ws1)
    .bind(camp1)
    .bind(aud1)
    .bind(c1)
    .bind(agent1)
    .execute(&db)
    .await
    .unwrap();

    // ws2: inbound reply
    sqlx::query(
        "INSERT INTO events(workspace_id, actor_id, contact_id, kind, detail) \
         VALUES($1, $2, $3, 'message.inbound', '{\"subject\":\"Re: Demo\",\"body\":\"Count me in\"}'::jsonb)",
    )
    .bind(ws2)
    .bind(alice2)
    .bind(c2)
    .execute(&db)
    .await
    .unwrap();

    // Disabled and unauthorized workspaces: MUST NOT leak into Alice's inbox
    sqlx::query(
        "INSERT INTO events(workspace_id, actor_id, contact_id, kind, detail) VALUES\
             ($1, $2, $3, 'message.inbound', '{\"body\":\"Disabled secret reply\"}'::jsonb),\
             ($4, $5, $6, 'message.inbound', '{\"body\":\"Unauthorized secret reply\"}'::jsonb)",
    )
    .bind(ws_disabled)
    .bind(alice_off)
    .bind(c_off)
    .bind(ws_secret)
    .bind(carol)
    .bind(c_sec)
    .execute(&db)
    .await
    .unwrap();

    let res = inbox(&db, "ALICE@EXAMPLE.INVALID").await.unwrap();
    let items = res["items"].as_array().unwrap();
    assert_eq!(items.len(), 4);

    let ws_ids: BTreeSet<String> = items
        .iter()
        .map(|i| i["workspace_id"].as_str().unwrap().to_owned())
        .collect();
    assert!(ws_ids.contains(&ws1.to_string()));
    assert!(ws_ids.contains(&ws2.to_string()));
    assert!(!ws_ids.contains(&ws_disabled.to_string()));
    assert!(!ws_ids.contains(&ws_secret.to_string()));

    let kinds: BTreeSet<&str> = items.iter().map(|i| i["kind"].as_str().unwrap()).collect();
    assert_eq!(
        kinds,
        BTreeSet::from(["campaign", "message", "newsletter", "reply"])
    );
    for item in items {
        let obj = item.as_object().unwrap();
        assert_eq!(obj.len(), 5);
        assert!(obj["workspace_id"].is_string());
        assert!(obj["workspace"].is_string());
        assert!(obj["kind"].is_string());
        assert!(obj["title"].is_string());
        assert!(obj["at"].is_string());
    }

    // Flood 120 additional replies to verify unified max-100 cap and descending time order.
    sqlx::query(
        "INSERT INTO events(workspace_id, actor_id, contact_id, kind, detail, created_at) \
         SELECT $1, $2, $3, 'message.inbound', \
                jsonb_build_object('body', 'Reply #' || g::text), \
                now() + make_interval(secs => g) \
         FROM generate_series(1, 120) AS g",
    )
    .bind(ws1)
    .bind(alice1)
    .bind(c1)
    .execute(&db)
    .await
    .unwrap();

    let capped = inbox(&db, "alice@example.invalid").await.unwrap();
    let capped_items = capped["items"].as_array().unwrap();
    assert_eq!(capped_items.len(), 100);
    assert_eq!(capped_items[0]["title"], "Reply #120");
    assert_eq!(capped_items[99]["title"], "Reply #21");
}

#[sqlx::test]
async fn usage_and_meter_track_org_consumption_actual_emails_and_atomic_api_calls(db: PgPool) {
    let org1 = insert_org(&db, "Org One", "agency", None, "agency", "active").await;
    let org2 = insert_org(&db, "Org Two", "direct", None, "starter", "active").await;

    let ws1 = insert_workspace(&db, org1, "Org1 WS1", json!({})).await;
    let ws2 = insert_workspace(&db, org1, "Org1 WS2", json!({})).await;
    let ws_other = insert_workspace(&db, org2, "Org2 WS", json!({})).await;

    // Seats count distinct enabled people across the organization, including a shared owner just once.
    // Disabled human member and non-human agent do NOT count.
    let alice1 = insert_member(
        &db,
        ws1,
        "Alice One",
        "alice@example.invalid",
        "owner",
        true,
        true,
    )
    .await;
    let _bob1 = insert_member(
        &db,
        ws1,
        "Bob One",
        "bob@example.invalid",
        "operator",
        true,
        true,
    )
    .await;
    let _disabled1 = insert_member(
        &db,
        ws1,
        "Disabled User",
        "off@example.invalid",
        "viewer",
        true,
        false,
    )
    .await;
    let agent1 = insert_actor(&db, ws1, "Bot Agent", false, true).await;
    let _alice2 = insert_member(
        &db,
        ws2,
        "Alice Two",
        "alice@example.invalid",
        "owner",
        true,
        true,
    )
    .await;
    let carol = insert_member(
        &db,
        ws_other,
        "Carol Other",
        "carol@example.invalid",
        "owner",
        true,
        true,
    )
    .await;

    // Contacts: 2 in ws1 + 1 in ws2 = 3 for org1; 1 in ws_other for org2.
    let c1 = insert_contact(&db, ws1, "Contact 1", "c1@example.invalid").await;
    let _c2 = insert_contact(&db, ws1, "Contact 2", "c2@example.invalid").await;
    let _c3 = insert_contact(&db, ws2, "Contact 3", "c3@example.invalid").await;
    let c_other = insert_contact(&db, ws_other, "Other Contact", "co@example.invalid").await;

    // Broadcast deliveries in ws1:
    // Counted (3): delivered, accepted, unsubscribed in current month.
    // Excluded: pending, failed, blocked, cancelled, and prior-month delivered.
    insert_broadcast_delivery(&db, ws1, alice1, c1, "delivered", false).await;
    insert_broadcast_delivery(&db, ws1, alice1, c1, "accepted", false).await;
    insert_broadcast_delivery(&db, ws1, alice1, c1, "unsubscribed", false).await;
    insert_broadcast_delivery(&db, ws1, alice1, c1, "pending", false).await;
    insert_broadcast_delivery(&db, ws1, alice1, c1, "failed", false).await;
    insert_broadcast_delivery(&db, ws1, alice1, c1, "blocked", false).await;
    insert_broadcast_delivery(&db, ws1, alice1, c1, "cancelled", false).await;
    insert_broadcast_delivery(&db, ws1, alice1, c1, "delivered", true).await;

    // Broadcast delivery in org2 (must stay scoped to org2).
    insert_broadcast_delivery(&db, ws_other, carol, c_other, "delivered", false).await;

    // Simulated action in ws1 (must NOT count as actual delivery).
    sqlx::query(
        "INSERT INTO actions(\
             workspace_id, actor_id, contact_id, contact_version, recipient, subject, body, status\
         ) VALUES($1, $2, $3, 1, 'c1@example.invalid', 'Simulated', 'Body', 'simulated')",
    )
    .bind(ws1)
    .bind(agent1)
    .bind(c1)
    .execute(&db)
    .await
    .unwrap();

    // Live Unipile email (+1) and live Unipile LinkedIn (0, non-email) via actions + delivery_jobs.
    let live_email_sender: Uuid = sqlx::query_scalar(
        "INSERT INTO sender_accounts(\
             workspace_id, name, channel, address, provider, credential_ref, enabled, live_authorized\
         ) VALUES(\
             $1, 'Live Mail', 'email', 'live@example.invalid', 'unipile', \
             'env:UNIPILE_LIVE_TEST_MAILBOX', true, true\
         ) RETURNING id",
    )
    .bind(ws1)
    .fetch_one(&db)
    .await
    .unwrap();
    let live_li_sender: Uuid = sqlx::query_scalar(
        "INSERT INTO sender_accounts(\
             workspace_id, name, channel, address, provider, credential_ref, enabled, live_authorized\
         ) VALUES(\
             $1, 'Live LI', 'linkedin', 'live-li-1', 'unipile', \
             'env:UNIPILE_LIVE_TEST_LINKEDIN', true, true\
         ) RETURNING id",
    )
    .bind(ws1)
    .fetch_one(&db)
    .await
    .unwrap();

    let (aud, camp) = insert_campaign(&db, ws1, c1, "Live Campaign", "active").await;
    let plan: Uuid = sqlx::query_scalar(
        "INSERT INTO outreach_plans(\
             workspace_id, campaign_id, audience_id, contact_id, actor_id, contact_version\
         ) VALUES($1, $2, $3, $4, $5, 1) RETURNING id",
    )
    .bind(ws1)
    .bind(camp)
    .bind(aud)
    .bind(c1)
    .bind(agent1)
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO plan_versions(workspace_id, id, version, actor_id, snapshot) \
         VALUES($1, $2, 1, $3, '{}'::jsonb)",
    )
    .bind(ws1)
    .bind(plan)
    .bind(agent1)
    .execute(&db)
    .await
    .unwrap();

    let email_touch: Uuid = sqlx::query_scalar(
        "INSERT INTO plan_touches(\
             workspace_id, plan_id, contact_id, channel, sender_id, recipient, subject, body, due_at\
         ) VALUES(\
             $1, $2, $3, 'email', $4, 'c1@example.invalid', 'Live Hi', 'Body', now()\
         ) RETURNING id",
    )
    .bind(ws1)
    .bind(plan)
    .bind(c1)
    .bind(live_email_sender)
    .fetch_one(&db)
    .await
    .unwrap();
    let li_touch: Uuid = sqlx::query_scalar(
        "INSERT INTO plan_touches(\
             workspace_id, plan_id, contact_id, channel, sender_id, recipient, subject, body, due_at\
         ) VALUES(\
             $1, $2, $3, 'linkedin', $4, 'li-c1', '', 'Body', now()\
         ) RETURNING id",
    )
    .bind(ws1)
    .bind(plan)
    .bind(c1)
    .bind(live_li_sender)
    .fetch_one(&db)
    .await
    .unwrap();

    let live_email_action: Uuid = sqlx::query_scalar(
        "INSERT INTO actions(\
             workspace_id, actor_id, contact_id, contact_version, recipient, subject, body, \
             status, channel, sender_id, plan_id, plan_version, touch_id\
         ) VALUES(\
             $1, $2, $3, 1, 'c1@example.invalid', 'Live Hi', 'Body', \
             'dispatching', 'email', $4, $5, 1, $6\
         ) RETURNING id",
    )
    .bind(ws1)
    .bind(agent1)
    .bind(c1)
    .bind(live_email_sender)
    .bind(plan)
    .bind(email_touch)
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO delivery_jobs(workspace_id, action_id, provider, last_attempt_at) \
         VALUES($1, $2, 'unipile', now())",
    )
    .bind(ws1)
    .bind(live_email_action)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE actions SET status = 'delivered', decided_at = now() \
         WHERE workspace_id = $1 AND id = $2",
    )
    .bind(ws1)
    .bind(live_email_action)
    .execute(&db)
    .await
    .unwrap();

    let live_li_action: Uuid = sqlx::query_scalar(
        "INSERT INTO actions(\
             workspace_id, actor_id, contact_id, contact_version, recipient, subject, body, \
             status, channel, sender_id, plan_id, plan_version, touch_id\
         ) VALUES(\
             $1, $2, $3, 1, 'li-c1', '', 'Body', \
             'dispatching', 'linkedin', $4, $5, 1, $6\
         ) RETURNING id",
    )
    .bind(ws1)
    .bind(agent1)
    .bind(c1)
    .bind(live_li_sender)
    .bind(plan)
    .bind(li_touch)
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO delivery_jobs(workspace_id, action_id, provider, last_attempt_at) \
         VALUES($1, $2, 'unipile', now())",
    )
    .bind(ws1)
    .bind(live_li_action)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE actions SET status = 'delivered', decided_at = now() \
         WHERE workspace_id = $1 AND id = $2",
    )
    .bind(ws1)
    .bind(live_li_action)
    .execute(&db)
    .await
    .unwrap();

    // Linked unipile_deliveries row (must NOT double-count live_email_action) plus 1 standalone (+1).
    let body_hash = vec![1u8; 32];
    sqlx::query(
        "INSERT INTO unipile_deliveries(\
             workspace_id, correlation_id, sender_id, provider_account_id, action_id, \
             channel, operation, recipient, subject, body_sha256, status, provider_message_id\
         ) VALUES\
             ($1, 'corr-linked', $2, 'acc-1', $3, 'email', 'email_send', 'c1@example.invalid', \
              'Live Hi', $4, 'sent', 'msg-linked'),\
             ($1, 'corr-standalone', $2, 'acc-1', NULL, 'email', 'email_send', \
              'c1@example.invalid', 'Standalone', $4, 'sent', 'msg-standalone')",
    )
    .bind(ws1)
    .bind(live_email_sender)
    .bind(live_email_action)
    .bind(&body_hash)
    .execute(&db)
    .await
    .unwrap();

    // Prior-month API usage row (must NOT count in current UTC month).
    sqlx::query(
        "INSERT INTO workspace_api_usage(workspace_id, day, api_calls) \
         VALUES($1, date_trunc('month', now() AT TIME ZONE 'UTC')::date - 1, 999)",
    )
    .bind(ws1)
    .execute(&db)
    .await
    .unwrap();

    // Atomic concurrent increments on ws1 (12 calls) + sequential on ws2 (3) + ws_other (4).
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..12 {
        let pool = db.clone();
        set.spawn(async move { meter(&pool, ws1).await });
    }
    while let Some(joined) = set.join_next().await {
        joined.unwrap().unwrap();
    }
    for _ in 0..3 {
        meter(&db, ws2).await.unwrap();
    }
    for _ in 0..4 {
        meter(&db, ws_other).await.unwrap();
    }
    // Nonexistent workspace must not fail or crash.
    meter(&db, Uuid::new_v4()).await.unwrap();

    let u1 = usage(&db, org1).await.unwrap();
    assert_eq!(
        u1,
        json!({
            "workspaces": 2,
            "seats": 2,
            "contacts": 3,
            "emails": 5,
            "api_calls": 15,
        })
    );

    let u2 = usage(&db, org2).await.unwrap();
    assert_eq!(
        u2,
        json!({
            "workspaces": 1,
            "seats": 1,
            "contacts": 1,
            "emails": 1,
            "api_calls": 4,
        })
    );

    let missing = usage(&db, Uuid::new_v4()).await.unwrap();
    assert_eq!(
        missing,
        json!({
            "workspaces": 0,
            "seats": 0,
            "contacts": 0,
            "emails": 0,
            "api_calls": 0,
        })
    );
}

#[sqlx::test]
async fn platform_returns_non_pii_organization_metrics(db: PgPool) {
    let agency = insert_org(
        &db,
        "Northstar Agency",
        "agency",
        Some("secret-owner@agency.invalid"),
        "agency",
        "active",
    )
    .await;
    let direct = insert_org(
        &db,
        "Solo Studio",
        "direct",
        Some("private-founder@solo.invalid"),
        "trial",
        "trialing",
    )
    .await;

    let ws1 = insert_workspace(&db, agency, "Client A", json!({})).await;
    let ws2 = insert_workspace(&db, agency, "Client B", json!({})).await;

    insert_member(
        &db,
        ws1,
        "Owner A",
        "owner-a@agency.invalid",
        "owner",
        true,
        true,
    )
    .await;
    insert_member(
        &db,
        ws1,
        "Disabled A",
        "disabled-a@agency.invalid",
        "viewer",
        true,
        false,
    )
    .await;
    insert_actor(&db, ws1, "Bot A", false, true).await;
    insert_member(
        &db,
        ws2,
        "Admin B",
        "admin-b@agency.invalid",
        "admin",
        true,
        true,
    )
    .await;

    insert_contact(&db, ws1, "Person One", "p1@client.invalid").await;
    insert_contact(&db, ws1, "Person Two", "p2@client.invalid").await;
    insert_contact(&db, ws2, "Person Three", "p3@client.invalid").await;

    let res = platform(&db).await.unwrap();
    let serialized = serde_json::to_string(&res).unwrap();
    assert!(!serialized.contains('@'));
    assert!(!serialized.contains("owner_email"));
    assert!(!serialized.contains("secret-owner"));
    assert!(!serialized.contains("private-founder"));
    assert!(!serialized.contains("Person One"));

    let orgs = res["organizations"].as_array().unwrap();
    assert_eq!(orgs.len(), 2);

    let first = orgs
        .iter()
        .find(|o| o["name"] == "Northstar Agency")
        .unwrap();
    assert_eq!(first.as_object().unwrap().len(), 7);
    assert_eq!(
        *first,
        json!({
            "name": "Northstar Agency",
            "kind": "agency",
            "plan": "agency",
            "status": "active",
            "workspaces": 2,
            "seats": 2,
            "contacts": 3,
        })
    );

    let second = orgs.iter().find(|o| o["name"] == "Solo Studio").unwrap();
    assert_eq!(second.as_object().unwrap().len(), 7);
    assert_eq!(
        *second,
        json!({
            "name": "Solo Studio",
            "kind": "direct",
            "plan": "trial",
            "status": "trialing",
            "workspaces": 0,
            "seats": 0,
            "contacts": 0,
        })
    );
    assert_ne!(agency, direct);
}

#[sqlx::test]
async fn malformed_and_huge_database_data_does_not_crash(db: PgPool) {
    let org = insert_org(&db, "Resilience Org", "direct", None, "trial", "trialing").await;
    let ws1 = insert_workspace(&db, org, "Resilience One", json!({})).await;
    let ws2 = insert_workspace(&db, org, "Resilience Two", json!({})).await;
    let owner = insert_member(
        &db,
        ws1,
        "Owner",
        "owner@example.invalid",
        "owner",
        true,
        true,
    )
    .await;
    let contact = insert_contact(&db, ws1, "Fallback Contact", "fc@example.invalid").await;

    // Insert malformed and oversized inbound event details directly.
    let huge_body = format!("Hello\r\n\t{}", "A".repeat(100_000));
    sqlx::query(
        "INSERT INTO events(workspace_id, actor_id, contact_id, kind, detail) VALUES\
             ($1, $2, $3, 'message.inbound', '[1,2,3]'::jsonb),\
             ($1, $2, $3, 'message.inbound', '42'::jsonb),\
             ($1, $2, $3, 'message.inbound', '{\"subject\":123,\"body\":{\"nested\":true}}'::jsonb),\
             ($1, $2, $3, 'message.inbound', jsonb_build_object('body', $4::text))",
    )
    .bind(ws1)
    .bind(owner)
    .bind(contact)
    .bind(&huge_body)
    .execute(&db)
    .await
    .unwrap();

    let inbox_res = inbox(&db, "owner@example.invalid").await.unwrap();
    let items = inbox_res["items"].as_array().unwrap();
    assert_eq!(items.len(), 4);
    for item in items {
        let title = item["title"].as_str().unwrap();
        assert!(!title.is_empty());
        assert!(title.chars().count() <= MAX_TITLE_CHARS);
        assert!(!title.chars().any(char::is_control));
    }

    // If migration 0019 permits large brand JSON objects, verify workspaces() safely caps to {}.
    let huge_brand = json!({ "blob": "z".repeat(70_000) });
    if sqlx::query("UPDATE workspaces SET brand = $2 WHERE id = $1")
        .bind(ws1)
        .bind(&huge_brand)
        .execute(&db)
        .await
        .is_ok()
    {
        let ws_list = workspaces(&db, "owner@example.invalid").await.unwrap();
        let row = ws_list
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["id"] == json!(ws1))
            .unwrap();
        assert_eq!(row["brand"], json!({}));
    }

    // Saturate daily api_calls at i64::MAX across two workspaces without overflow errors.
    sqlx::query(
        "INSERT INTO workspace_api_usage(workspace_id, day, api_calls) VALUES\
             ($1, (now() AT TIME ZONE 'UTC')::date, $3),\
             ($2, (now() AT TIME ZONE 'UTC')::date, $3)",
    )
    .bind(ws1)
    .bind(ws2)
    .bind(i64::MAX)
    .execute(&db)
    .await
    .unwrap();

    meter(&db, ws1).await.unwrap();
    let u = usage(&db, org).await.unwrap();
    assert_eq!(u["api_calls"], json!(i64::MAX));
}
