//! Disposable-DB tests for Unipile inbound authentication, deduplication, out-of-order delivery,
//! replay after downtime, missing associations, opt-out suppression, stop conditions and MCP revision.
use super::*;
use crate::{Actor, crm};
use axum::http::HeaderValue;
use chrono::Duration;

const TEST_HMAC_SECRET: &str = "fictional-unipile-hmac-secret-32b";
const TEST_AUTH_TOKEN: &str = "fictional-unipile-auth-token-32b";

struct Fixture {
    db: PgPool,
    owner: Actor,
    agent: Actor,
}

impl Fixture {
    async fn new(db: &PgPool) -> Self {
        let w: Uuid =
            sqlx::query_scalar("INSERT INTO workspaces(name) VALUES('Fictional') RETURNING id")
                .fetch_one(db)
                .await
                .unwrap();
        Self {
            db: db.clone(),
            owner: make_actor(db, w, "Owner", true).await,
            agent: make_actor(db, w, "Planner", false).await,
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

    async fn refused(&self, a: &Actor, name: &str, v: Value) -> String {
        crate::public_error(&self.send(a, name, v).await.expect_err(name))
    }

    async fn person(&self, name: &str, email: &str) -> Value {
        self.ask("contact_create", json!({"name": name, "email": email}))
            .await
    }

    async fn sender(&self, channel: &str, address: &str) -> Value {
        self.own(
            "sender_save",
            json!({"name": format!("{channel} sender"), "channel": channel, "address": address}),
        )
        .await
    }

    async fn campaign(&self, contacts: &[&Value]) -> (Value, Value) {
        let ids: Vec<_> = contacts.iter().map(|c| &c["id"]).collect();
        let audience = self
            .ask(
                "audience_save",
                json!({"name": "Pilot", "contact_ids": ids}),
            )
            .await;
        let campaign = self
            .ask(
                "campaign_save",
                json!({"name": "Spring", "audience_id": audience["id"], "status": "active"}),
            )
            .await;
        (audience, campaign)
    }

    async fn approve(&self, plan: &Value) -> Value {
        self.own(
            "plan_decide",
            json!({"id": plan["id"], "version": plan["version"], "approve": true}),
        )
        .await
    }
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

/// Disposable test mock matching migration 0007's `unipile_accounts` contract.
async fn create_mock_unipile_accounts(db: &PgPool) {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS unipile_accounts ( \
            workspace_id uuid NOT NULL, \
            sender_id uuid NOT NULL, \
            provider_account_id text UNIQUE NOT NULL, \
            disconnected_at timestamptz \
         )",
    )
    .execute(db)
    .await
    .unwrap();
}

async fn bind_unipile_account(
    db: &PgPool,
    workspace_id: Uuid,
    sender: &Value,
    provider_account_id: &str,
    disconnected_at: Option<DateTime<Utc>>,
) {
    let sender_id: Uuid = sender["id"].as_str().unwrap().parse().unwrap();
    sqlx::query(
        "INSERT INTO unipile_accounts(workspace_id, sender_id, provider_account_id, disconnected_at) VALUES($1, $2, $3, $4)",
    )
    .bind(workspace_id)
    .bind(sender_id)
    .bind(provider_account_id)
    .bind(disconnected_at)
    .execute(db)
    .await
    .unwrap();
}

fn hmac_config() -> InboundConfig {
    InboundConfig {
        enabled: true,
        webhook_secret: Some(TEST_HMAC_SECRET.into()),
        auth_token: None,
        max_skew_secs: 300,
        reconcile_interval_ms: 0,
    }
}

fn sign_headers(secret: &str, raw_body: &[u8], ts: DateTime<Utc>) -> HeaderMap {
    let t_str = ts.timestamp().to_string();
    let mac = hmac_sha256(secret.as_bytes(), &[t_str.as_bytes(), b".", raw_body]);
    let value = format!("t={t_str},v0={}", hex_encode(&mac));
    let mut headers = HeaderMap::new();
    headers.insert("unipile-signature", HeaderValue::from_str(&value).unwrap());
    headers
}

async fn deliver_signed(
    db: &PgPool,
    config: &InboundConfig,
    payload: &Value,
    now: DateTime<Utc>,
) -> WebhookResponse {
    let raw = serde_json::to_vec(payload).unwrap();
    let headers = sign_headers(config.webhook_secret.as_deref().unwrap(), &raw, now);
    ingest_webhook(db, config, &headers, &raw, now).await
}

async fn record_delivery(db: &PgPool, plan: &Value, touch: &Value) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO actions(workspace_id,actor_id,contact_id,contact_version,recipient,subject,body,status,channel,sender_id,plan_id,plan_version,touch_id) \
         SELECT p.workspace_id,p.actor_id,p.contact_id,p.contact_version,t.recipient,t.subject,t.body,'simulated',t.channel,t.sender_id,p.id,p.version,t.id \
         FROM outreach_plans p JOIN plan_touches t ON t.workspace_id=p.workspace_id AND t.plan_id=p.id \
         WHERE p.id=$1 AND t.id=$2 RETURNING id",
    )
    .bind(plan["id"].as_str().unwrap().parse::<Uuid>().unwrap())
    .bind(touch["id"].as_str().unwrap().parse::<Uuid>().unwrap())
    .fetch_one(db)
    .await
    .unwrap()
}

#[test]
fn rfc4231_hmac_sha256_vectors() {
    // Test Case 1
    let key1 = [0x0bu8; 20];
    assert_eq!(
        hex_encode(&hmac_sha256(&key1, &[b"Hi There"])),
        "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    );
    // Test Case 2
    assert_eq!(
        hex_encode(&hmac_sha256(b"Jefe", &[b"what do ya want for nothing?"])),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
    // Test Case 3
    let key3 = [0xaau8; 20];
    let data3 = [0xddu8; 50];
    assert_eq!(
        hex_encode(&hmac_sha256(&key3, &[&data3])),
        "773ea91e36800e46854db8ebd09181a72959098b3ef8c122d9635514ced565fe"
    );
    // Test Case 6 (131-byte key > 64-byte SHA-256 block size)
    let key6 = [0xaau8; 131];
    assert_eq!(
        hex_encode(&hmac_sha256(
            &key6,
            &[b"Test Using Larger Than Block-Size Key - Hash Key First"]
        )),
        "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
    );
    // Split parts must hash identically to concatenated bytes.
    assert_eq!(
        hmac_sha256(b"secret", &[b"1710662400", b".", b"{\"a\":1}"]),
        hmac_sha256(b"secret", &[b"1710662400.{\"a\":1}"])
    );
}

#[test]
fn opt_out_detection_rules_and_quoted_footer_safety() {
    for body in [
        "STOP",
        "  stop.  ",
        "Unsubscribe!",
        "opt-out",
        "OPT OUT",
        "QUIT",
        "<div>STOP</div>",
        "<p>Please unsubscribe me from these emails.</p>",
        "Please unsubscribe me from your outreach.",
        "Do not contact me again please.",
        "Can you take me off your list?",
        "Stop emailing this address.",
        "No more messages thanks.",
    ] {
        assert!(
            detect_opt_out("", body, false).is_some(),
            "Expected opt-out for: {body}"
        );
    }
    assert_eq!(
        detect_opt_out("Unsubscribe", "See subject", false),
        Some("subject:opt_out")
    );
    assert_eq!(
        detect_opt_out("", "Normal text", true),
        Some("provider:explicit_opt_out")
    );

    // Non-opt-outs, including quoted footers from our own outbound message (plain and HTML).
    for body in [
        "Sounds great, let's meet Thursday!\n\nOn Mon, Jan 1 2031, Desk wrote:\n> Reply STOP to unsubscribe.",
        "<p>Sounds great, let's meet Thursday!</p><blockquote><p>Reply STOP to unsubscribe.</p></blockquote>",
        "Interested! Send pricing.\n-----Original Message-----\nReply UNSUBSCRIBE to opt out.",
        "Can we stop by your office next week?",
        "Let's cancel Monday and meet Tuesday instead.",
        "Please do not unsubscribe me, I want to keep receiving updates.",
        "Let's end the call at 3pm.",
    ] {
        assert!(
            detect_opt_out("Re: Intro", body, false).is_none(),
            "Unexpected opt-out for: {body}"
        );
    }
}

#[test]
fn inbound_config_parsing_fails_closed_on_invalid_or_missing_secrets() {
    // Default disabled even if a secret is staged.
    let disabled = InboundConfig::parse(None, None, Some(TEST_HMAC_SECRET), None).unwrap();
    assert!(!disabled.is_active());
    let disabled_zero =
        InboundConfig::parse(Some("0"), None, Some(TEST_HMAC_SECRET), None).unwrap();
    assert!(!disabled_zero.is_active());

    // Invalid boolean or skew rejected.
    assert!(InboundConfig::parse(Some("maybe"), None, None, None).is_err());
    assert!(InboundConfig::parse(Some("0"), Some("0"), None, None).is_err());
    assert!(InboundConfig::parse(Some("0"), Some("999999"), None, None).is_err());

    // Enabled without secret, or with short/newline secret, rejected.
    assert!(InboundConfig::parse(Some("1"), None, None, None).is_err());
    assert!(InboundConfig::parse(Some("1"), None, Some("too-short"), None).is_err());
    assert!(
        InboundConfig::parse(Some("1"), None, Some("valid-len-secret\nwith-nl"), None).is_err()
    );

    // Valid configs succeed.
    let ok = InboundConfig::parse(
        Some("true"),
        Some("600"),
        Some(TEST_HMAC_SECRET),
        Some(TEST_AUTH_TOKEN),
    )
    .unwrap();
    assert!(ok.is_active());
    assert_eq!(ok.max_skew_secs, 600);
}

#[sqlx::test]
async fn webhook_auth_fails_closed_by_default_and_enforces_all_configured_checks(db: PgPool) {
    let now = Utc::now();
    let payload = json!({
        "id": "evt_auth_1",
        "account_id": "acc_unknown",
        "type": "message.new",
        "payload": {"id": "m1", "chat_id": "c1", "text": "hi"}
    });
    let raw = serde_json::to_vec(&payload).unwrap();

    // 1. Disabled by default -> 503 Service Unavailable.
    let disabled = InboundConfig::disabled();
    let headers = sign_headers(TEST_HMAC_SECRET, &raw, now);
    let resp = ingest_webhook(&db, &disabled, &headers, &raw, now).await;
    assert_eq!(resp.status, StatusCode::SERVICE_UNAVAILABLE);

    // 2. HMAC mode rejects missing, tampered, wrong-secret, expired, future, malformed headers.
    let hmac_only = hmac_config();
    assert_eq!(
        ingest_webhook(&db, &hmac_only, &HeaderMap::new(), &raw, now)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    let wrong_secret = sign_headers("wrong-secret-0123456789abcdef", &raw, now);
    assert_eq!(
        ingest_webhook(&db, &hmac_only, &wrong_secret, &raw, now)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    let mut tampered = raw.clone();
    tampered.push(b' ');
    assert_eq!(
        ingest_webhook(&db, &hmac_only, &headers, &tampered, now)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    let expired = sign_headers(TEST_HMAC_SECRET, &raw, now - Duration::seconds(301));
    assert_eq!(
        ingest_webhook(&db, &hmac_only, &expired, &raw, now)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    let future = sign_headers(TEST_HMAC_SECRET, &raw, now + Duration::seconds(301));
    assert_eq!(
        ingest_webhook(&db, &hmac_only, &future, &raw, now)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    let mut malformed = HeaderMap::new();
    malformed.insert(
        "unipile-signature",
        HeaderValue::from_static("t=123,v0=nothex"),
    );
    assert_eq!(
        ingest_webhook(&db, &hmac_only, &malformed, &raw, now)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );

    // 3. Unipile-Auth mode (v1 custom header).
    let auth_only = InboundConfig {
        enabled: true,
        webhook_secret: None,
        auth_token: Some(TEST_AUTH_TOKEN.into()),
        max_skew_secs: 300,
        reconcile_interval_ms: 0,
    };
    assert_eq!(
        ingest_webhook(&db, &auth_only, &HeaderMap::new(), &raw, now)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    let mut good_auth = HeaderMap::new();
    good_auth.insert("unipile-auth", HeaderValue::from_static(TEST_AUTH_TOKEN));
    assert_eq!(
        ingest_webhook(&db, &auth_only, &good_auth, &raw, now)
            .await
            .status,
        StatusCode::OK
    );

    // 4. Both configured: requires BOTH headers (never downgrades HMAC to static header).
    let both = InboundConfig {
        enabled: true,
        webhook_secret: Some(TEST_HMAC_SECRET.into()),
        auth_token: Some(TEST_AUTH_TOKEN.into()),
        max_skew_secs: 300,
        reconcile_interval_ms: 0,
    };
    assert_eq!(
        ingest_webhook(&db, &both, &headers, &raw, now).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        ingest_webhook(&db, &both, &good_auth, &raw, now)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    let mut combined = headers.clone();
    combined.insert("unipile-auth", HeaderValue::from_static(TEST_AUTH_TOKEN));
    assert_eq!(
        ingest_webhook(&db, &both, &combined, &raw, now)
            .await
            .status,
        StatusCode::OK
    );

    // 5. Oversized payload and malformed JSON rejected cleanly.
    let huge = vec![b'a'; MAX_BODY_BYTES + 1];
    assert_eq!(
        ingest_webhook(&db, &hmac_only, &HeaderMap::new(), &huge, now)
            .await
            .status,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    let bad_json = b"{not-json";
    let bad_headers = sign_headers(TEST_HMAC_SECRET, bad_json, now);
    assert_eq!(
        ingest_webhook(&db, &hmac_only, &bad_headers, bad_json, now)
            .await
            .status,
        StatusCode::BAD_REQUEST
    );
    // JSON-escaped NUL character rejected cleanly with 400 instead of 503 Postgres error.
    let nul_json = br#"{"account_id":"acc_1","event":"mail_received","body":"hi\u0000there"}"#;
    let nul_headers = sign_headers(TEST_HMAC_SECRET, nul_json, now);
    assert_eq!(
        ingest_webhook(&db, &hmac_only, &nul_headers, nul_json, now)
            .await
            .status,
        StatusCode::BAD_REQUEST
    );
}

#[sqlx::test]
async fn deferred_unipile_accounts_table_fails_closed_without_migration_0007(db: PgPool) {
    // Notice: we deliberately DO NOT create `unipile_accounts` in this test.
    let f = Fixture::new(&db).await;
    let c = f.person("Priya", "priya@juniper.example").await;
    let now = Utc::now();
    let cfg = hmac_config();
    let payload = json!({
        "email_id": "mail_deferred_1",
        "account_id": "acc_before_0007",
        "workspace_id": f.owner.workspace_id,
        "event": "mail_received",
        "date": now.to_rfc3339(),
        "from_attendee": {"identifier": "priya@juniper.example"},
        "subject": "Re: Hello",
        "body_plain": "Sounds interesting"
    });
    let resp = deliver_signed(&db, &cfg, &payload, now).await;
    assert_eq!(resp.status, StatusCode::OK);
    assert_eq!(resp.body, json!({"ok": true, "outcome": "unmatched"}));

    // Retrying the same unmatched webhook deduplicates cleanly.
    let retry = deliver_signed(&db, &cfg, &payload, now).await;
    assert_eq!(retry.body, json!({"ok": true, "outcome": "duplicate"}));

    let row: (Option<Uuid>, String) = sqlx::query_as(
        "SELECT workspace_id, association_status FROM inbound_events WHERE provider_account_id = 'acc_before_0007'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(row, (None, "unmatched_account".into()));
    // Contact and workspace events must remain untouched.
    let ctx = f.ask("contact_context", json!({"id": c["id"]})).await;
    assert_eq!(ctx["contact"]["version"], 1);
    assert_eq!(f.ask("reply_list", json!({})).await["replies"], json!([]));
}

#[sqlx::test]
async fn never_trusts_payload_workspace_and_isolates_tenants(db: PgPool) {
    create_mock_unipile_accounts(&db).await;
    let a = Fixture::new(&db).await;
    let b = Fixture::new(&db).await;
    let ca = a.person("Robin A", "shared@example.invalid").await;
    let cb = b.person("Robin B", "shared@example.invalid").await;
    let sa = a.sender("email", "desk-a@example.invalid").await;
    let sb = b.sender("email", "desk-b@example.invalid").await;
    bind_unipile_account(&db, a.owner.workspace_id, &sa, "acc_workspace_a", None).await;
    bind_unipile_account(&db, b.owner.workspace_id, &sb, "acc_workspace_b", None).await;

    let (_, camp_a) = a.campaign(&[&ca]).await;
    let (_, camp_b) = b.campaign(&[&cb]).await;
    let touch = |s: &Value| json!([{"channel":"email","sender_id":s["id"],"subject":"Hi","body":"Follow up","due_at":"2031-03-04T10:00:00Z"}]);
    let pa = a
        .ask("plan_save", json!({"campaign_id":camp_a["id"],"contact_id":ca["id"],"contact_version":ca["version"],"touches":touch(&sa)}))
        .await;
    let pb = b
        .ask("plan_save", json!({"campaign_id":camp_b["id"],"contact_id":cb["id"],"contact_version":cb["version"],"touches":touch(&sb)}))
        .await;
    a.approve(&pa).await;
    b.approve(&pb).await;

    let now = Utc::now();
    let cfg = hmac_config();
    // Maliciously claim Workspace B in the payload while authenticating with acc_workspace_a.
    let spoofed = json!({
        "id": "evt_spoof_ws",
        "created_at": now.to_rfc3339(),
        "account_id": "acc_workspace_a",
        "account_provider": "GOOGLE",
        "workspace_id": b.owner.workspace_id,
        "workspace": b.owner.workspace_id,
        "tenant_id": b.owner.workspace_id,
        "type": "email.new",
        "payload": {
            "id": "email_spoof_1",
            "thread_id": "thr_spoof_1",
            "from_attendee": {"identifier": "shared@example.invalid"},
            "to_attendees": [{"identifier": "desk-a@example.invalid"}],
            "role": "inbox",
            "subject": "Re: Hi",
            "body_plain": "STOP emailing me",
            "date": now.to_rfc3339(),
            "workspace_id": b.owner.workspace_id
        }
    });
    let resp = deliver_signed(&db, &cfg, &spoofed, now).await;
    assert_eq!(resp.body, json!({"ok": true, "outcome": "processed"}));

    // Workspace A was updated and stopped; Workspace B is 100% untouched.
    let pa_after = a.ask("plan_get", json!({"id": pa["id"]})).await;
    assert_eq!(pa_after["status"], "stopped");
    assert_eq!(pa_after["approval"], "invalidated");
    let ca_after = a.ask("contact_context", json!({"id": ca["id"]})).await;
    assert_eq!(ca_after["contact"]["suppressed"], true);

    let pb_after = b.ask("plan_get", json!({"id": pb["id"]})).await;
    assert_eq!(pb_after["status"], "active");
    assert_eq!(pb_after["approval"], "approved");
    let cb_after = b.ask("contact_context", json!({"id": cb["id"]})).await;
    assert_eq!(cb_after["contact"]["suppressed"], false);
    assert_eq!(cb_after["contact"]["version"], 1);
    assert_eq!(b.ask("reply_list", json!({})).await["replies"], json!([]));
}

#[sqlx::test]
async fn duplicate_retries_concurrent_deliveries_and_message_level_replay_dedup(db: PgPool) {
    create_mock_unipile_accounts(&db).await;
    let f = Fixture::new(&db).await;
    let c = f.person("Sam", "sam@northline.example").await;
    let s = f.sender("email", "desk@example.invalid").await;
    bind_unipile_account(&db, f.owner.workspace_id, &s, "acc_dup_1", None).await;
    let (_, camp) = f.campaign(&[&c]).await;
    let p = f.ask("plan_save", json!({
        "campaign_id": camp["id"],
        "contact_id": c["id"],
        "contact_version": c["version"],
        "touches": [{"channel":"email","sender_id":s["id"],"subject":"Hi","body":"Touch 1","due_at":"2031-03-04T10:00:00Z"}]
    })).await;
    f.approve(&p).await;

    let now = Utc::now();
    let cfg = hmac_config();
    let payload = json!({
        "id": "evt_concurrent_1",
        "created_at": now.to_rfc3339(),
        "account_id": "acc_dup_1",
        "account_provider": "GOOGLE",
        "type": "email.new",
        "payload": {
            "id": "mail_stable_msg_42",
            "thread_id": "thr_dup_1",
            "from_attendee": {"identifier": "sam@northline.example"},
            "to_attendees": [{"identifier": "desk@example.invalid"}],
            "role": "inbox",
            "subject": "Re: Hi",
            "body_plain": "Let's chat next week",
            "date": now.to_rfc3339()
        }
    });

    // Fire 6 concurrent identical webhook retries.
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..6 {
        let db2 = db.clone();
        let cfg2 = cfg.clone();
        let p2 = payload.clone();
        set.spawn(async move { deliver_signed(&db2, &cfg2, &p2, now).await });
    }
    let mut outcomes = Vec::new();
    while let Some(res) = set.join_next().await {
        let resp = res.unwrap();
        assert_eq!(resp.status, StatusCode::OK);
        outcomes.push(resp.body["outcome"].as_str().unwrap().to_owned());
    }
    assert_eq!(
        outcomes
            .iter()
            .filter(|s| s.as_str() == "processed")
            .count(),
        1
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|s| s.as_str() == "duplicate")
            .count(),
        5
    );

    // Contact version bumped once, plan stopped once, single inbound event.
    let ctx = f.ask("contact_context", json!({"id": c["id"]})).await;
    assert_eq!(ctx["contact"]["version"], 2);
    let replies = f.ask("reply_list", json!({"contact_id": c["id"]})).await;
    assert_eq!(replies["replies"].as_array().unwrap().len(), 1);
    let plan_after = f.ask("plan_get", json!({"id": p["id"]})).await;
    assert_eq!(plan_after["status"], "stopped");
    assert_eq!(plan_after["version"], 2);

    // Agent revises plan and owner approves v3.
    let revised = f.ask("plan_save", json!({
        "id": p["id"],
        "version": plan_after["version"],
        "contact_version": ctx["contact"]["version"],
        "status": "active",
        "touches": [{"channel":"email","sender_id":s["id"],"subject":"Re: Hi","body":"Tuesday works!","due_at":"2031-03-05T10:00:00Z"}]
    })).await;
    let approved = f.approve(&revised).await;
    assert_eq!(approved["approval"], "approved");

    // Post-downtime replay arrives under a BRAND-NEW webhook `id` for the SAME `mail_stable_msg_42`.
    let mut replay_new_evt = payload.clone();
    replay_new_evt["id"] = json!("evt_replayed_after_downtime_99");
    let replay_resp = deliver_signed(&db, &cfg, &replay_new_evt, now + Duration::seconds(30)).await;
    assert_eq!(
        replay_resp.body,
        json!({"ok": true, "outcome": "duplicate"})
    );

    // Revised approved plan MUST remain active and approved!
    let still_good = f.ask("plan_get", json!({"id": p["id"]})).await;
    assert_eq!(still_good["status"], "active");
    assert_eq!(still_good["approval"], "approved");
    assert_eq!(still_good["version"], revised["version"]);
}

#[sqlx::test]
async fn out_of_order_events_and_replay_after_downtime_preserve_order_and_opt_out(db: PgPool) {
    create_mock_unipile_accounts(&db).await;
    let f = Fixture::new(&db).await;
    let c = f.person("Jamie", "jamie@atlas.example").await;
    let s = f.sender("linkedin", "desk-li").await;
    f.own(
        "contact_address_set",
        json!({"contact_id": c["id"], "version": c["version"], "channel": "linkedin", "address": "li-jamie-123"}),
    )
    .await;
    bind_unipile_account(&db, f.owner.workspace_id, &s, "acc_li_ooo", None).await;

    let pre_downtime_cursor = f
        .ask("events_since", json!({"after": 0, "limit": 100}))
        .await["cursor"]
        .as_i64()
        .unwrap();

    let cfg = hmac_config();
    let recovery_now = Utc::now();
    // Simulate messages that occurred hours earlier during downtime, delivered out of order upon recovery.
    let t0 = recovery_now - Duration::hours(4);
    let t1 = recovery_now - Duration::hours(3);
    let t2 = recovery_now - Duration::hours(2);
    let t3 = recovery_now - Duration::hours(1);

    let msg = |evt: &str, mid: &str, occurred: DateTime<Utc>, text: &str| {
        json!({
            "id": evt,
            "created_at": occurred.to_rfc3339(),
            "account_id": "acc_li_ooo",
            "account_provider": "LINKEDIN",
            "type": "message.new",
            "payload": {
                "id": mid,
                "chat_id": "chat_ooo_1",
                "sender_id": "li-jamie-123",
                "text": text,
                "timestamp": occurred.to_rfc3339(),
                "is_sender": false
            }
        })
    };

    // 1. M2 (t2) arrives first.
    assert_eq!(
        deliver_signed(
            &db,
            &cfg,
            &msg("evt_2", "m2", t2, "Got your second note"),
            recovery_now
        )
        .await
        .body["outcome"],
        "processed"
    );
    // 2. Older M1 (t1 < t2) arrives second -> marked out_of_order, does NOT regress thread last_message_at.
    assert_eq!(
        deliver_signed(
            &db,
            &cfg,
            &msg("evt_1", "m1", t1, "Got your first note"),
            recovery_now
        )
        .await
        .body["outcome"],
        "processed"
    );
    // 3. M3 (t3 > t2, opt-out) arrives third -> suppresses contact and advances thread last_message_at to t3.
    assert_eq!(
        deliver_signed(
            &db,
            &cfg,
            &msg("evt_3", "m3", t3, "Please stop messaging me"),
            recovery_now
        )
        .await
        .body["outcome"],
        "processed"
    );
    // 4. Even older delayed M0 (t0 < t1) arrives AFTER opt-out -> ingested as out_of_order, never undoes opt-out!
    assert_eq!(
        deliver_signed(
            &db,
            &cfg,
            &msg("evt_0", "m0", t0, "Initial question"),
            recovery_now
        )
        .await
        .body["outcome"],
        "processed"
    );
    // 5. Replayed duplicate of M2 signed at recovery_now + 5s -> deduplicated!
    assert_eq!(
        deliver_signed(
            &db,
            &cfg,
            &msg("evt_2_replay", "m2", t2, "Got your second note"),
            recovery_now + Duration::seconds(5)
        )
        .await
        .body["outcome"],
        "duplicate"
    );

    // Thread timestamp stayed at max(t0, t1, t2, t3) == t3.
    let thread_last: DateTime<Utc> = sqlx::query_scalar(
        "SELECT last_message_at FROM inbound_threads WHERE workspace_id = $1 AND provider_thread_id = 'chat_ooo_1'",
    )
    .bind(f.owner.workspace_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(thread_last.timestamp(), t3.timestamp());

    // Contact remains suppressed even though non-opt-out M0 arrived last.
    let ctx = f.ask("contact_context", json!({"id": c["id"]})).await;
    assert_eq!(ctx["contact"]["suppressed"], true);

    // External agent catches up from pre_downtime_cursor using cursor pagination: strictly ordered, no repeats.
    let mut cursor = pre_downtime_cursor;
    let mut seen_replies = Vec::new();
    loop {
        let page = f
            .ask(
                "reply_list",
                json!({"contact_id": c["id"], "after": cursor, "limit": 2}),
            )
            .await;
        let items = page["replies"].as_array().unwrap();
        if items.is_empty() {
            break;
        }
        for item in items {
            let eid = item["id"].as_i64().unwrap();
            assert!(eid > cursor);
            cursor = eid;
            seen_replies.push((
                item["provider_message_id"].as_str().unwrap().to_owned(),
                item["out_of_order"].as_bool().unwrap(),
                item["opt_out"].as_bool().unwrap(),
            ));
        }
    }
    assert_eq!(
        seen_replies,
        vec![
            ("m2".into(), false, false),
            ("m1".into(), true, false),
            ("m3".into(), false, true),
            ("m0".into(), true, false),
        ]
    );
}

#[sqlx::test]
async fn missing_ambiguous_associations_outbound_echoes_and_disconnected_accounts(db: PgPool) {
    create_mock_unipile_accounts(&db).await;
    let f = Fixture::new(&db).await;
    let c1 = f.person("Alex One", "alex1@example.invalid").await;
    let c2 = f.person("Alex Two", "alex2@example.invalid").await;
    let wa = f.sender("whatsapp", "+15550000001").await;
    let mail = f.sender("email", "desk@example.invalid").await;
    let disconnected_li = f.sender("linkedin", "desk-li-old").await;

    // Two contacts intentionally share the same formatted digits on WhatsApp to test ambiguity fail-closed.
    f.own("contact_address_set", json!({"contact_id":c1["id"],"version":c1["version"],"channel":"whatsapp","address":"+1 (555) 010-2222"})).await;
    f.own("contact_address_set", json!({"contact_id":c2["id"],"version":c2["version"],"channel":"whatsapp","address":"15550102222"})).await;
    let c1_after = f.ask("contact_context", json!({"id": c1["id"]})).await["contact"].clone();
    f.own("contact_address_set", json!({"contact_id":c1["id"],"version":c1_after["version"],"channel":"linkedin","address":"li-alex-1"})).await;

    let now = Utc::now();
    bind_unipile_account(&db, f.owner.workspace_id, &wa, "acc_wa_1", None).await;
    bind_unipile_account(&db, f.owner.workspace_id, &mail, "acc_mail_1", None).await;
    bind_unipile_account(
        &db,
        f.owner.workspace_id,
        &disconnected_li,
        "acc_li_disc",
        Some(now - Duration::minutes(10)),
    )
    .await;

    let cfg = hmac_config();

    // 1. Unknown account_id -> unmatched_account, no workspace event.
    let unknown_acc = json!({
        "account_id": "acc_never_registered",
        "event": "mail_received",
        "email_id": "em_unk_acc",
        "date": now.to_rfc3339(),
        "from_attendee": {"identifier": "alex1@example.invalid"},
        "body_plain": "Hello"
    });
    assert_eq!(
        deliver_signed(&db, &cfg, &unknown_acc, now).await.body["outcome"],
        "unmatched"
    );

    // 2. Channel mismatch: email account receives WHATSAPP message -> unmatched_channel, emits inbound.unmatched.
    let wrong_channel = json!({
        "account_id": "acc_mail_1",
        "account_type": "WHATSAPP",
        "event": "message_received",
        "message_id": "m_wrong_ch",
        "chat_id": "chat_wrong",
        "timestamp": now.to_rfc3339(),
        "sender": {"attendee_provider_id": "15550109999@s.whatsapp.net"},
        "message": "Mismatch"
    });
    assert_eq!(
        deliver_signed(&db, &cfg, &wrong_channel, now).await.body["outcome"],
        "unmatched"
    );

    // 3. Unknown contact in known workspace -> unmatched_contact, emits inbound.unmatched.
    let unknown_contact = json!({
        "account_id": "acc_mail_1",
        "event": "mail_received",
        "email_id": "em_unk_contact",
        "date": now.to_rfc3339(),
        "from_attendee": {"identifier": "stranger@unknown.invalid"},
        "subject": "Who is this?",
        "body_plain": "Hello from unknown sender"
    });
    assert_eq!(
        deliver_signed(&db, &cfg, &unknown_contact, now).await.body["outcome"],
        "unmatched"
    );

    // 4. Ambiguous WhatsApp contact -> fails closed, stops neither contact, emits inbound.unmatched.
    let ambiguous = json!({
        "id": "evt_ambig_wa",
        "account_id": "acc_wa_1",
        "account_provider": "WHATSAPP",
        "type": "message.new",
        "payload": {
            "id": "m_ambig_1",
            "chat_id": "chat_ambig_1",
            "sender_id": "15550102222@s.whatsapp.net",
            "text": "STOP",
            "timestamp": now.to_rfc3339(),
            "is_sender": false
        }
    });
    assert_eq!(
        deliver_signed(&db, &cfg, &ambiguous, now).await.body["outcome"],
        "unmatched"
    );
    assert_eq!(
        f.ask("contact_context", json!({"id": c1["id"]})).await["contact"]["suppressed"],
        false
    );
    assert_eq!(
        f.ask("contact_context", json!({"id": c2["id"]})).await["contact"]["suppressed"],
        false
    );

    // 5. Outbound echoes and non-reply events -> ignored cleanly.
    for ignored_payload in [
        json!({
            "account_id": "acc_mail_1",
            "event": "mail_received",
            "email_id": "em_self_1",
            "date": now.to_rfc3339(),
            "from_attendee": {"identifier": "desk@example.invalid"},
            "body_plain": "STOP"
        }),
        json!({
            "account_id": "acc_mail_1",
            "event": "mail_sent",
            "email_id": "em_sent_1",
            "date": now.to_rfc3339(),
            "from_attendee": {"identifier": "alex1@example.invalid"},
            "body_plain": "Sent echo"
        }),
        json!({
            "account_id": "acc_wa_1",
            "account_type": "WHATSAPP",
            "account_info": {"type": "WHATSAPP", "user_id": "15550000001@s.whatsapp.net"},
            "event": "message_received",
            "message_id": "m_echo_v1",
            "chat_id": "c_echo",
            "timestamp": now.to_rfc3339(),
            "sender": {"attendee_provider_id": "15550000001@s.whatsapp.net"},
            "message": "My own outbound message"
        }),
        json!({
            "id": "evt_echo_v2",
            "account_id": "acc_wa_1",
            "account_provider": "WHATSAPP",
            "type": "message.new",
            "payload": {
                "id": "m_echo_v2",
                "chat_id": "c_echo",
                "sender_id": "15550102222@s.whatsapp.net",
                "text": "My outbound v2",
                "timestamp": now.to_rfc3339(),
                "is_sender": true
            }
        }),
        json!({
            "account_id": "acc_wa_1",
            "account_type": "WHATSAPP",
            "event": "message_received",
            "is_event": 1,
            "message_id": "m_sys_evt",
            "chat_id": "c_echo",
            "timestamp": now.to_rfc3339(),
            "sender": {"attendee_provider_id": "15550109999@s.whatsapp.net"},
            "message": "Group name changed"
        }),
    ] {
        assert_eq!(
            deliver_signed(&db, &cfg, &ignored_payload, now).await.body["outcome"],
            "ignored",
            "{ignored_payload}"
        );
    }

    // 6. Disconnected Unipile account still ingests opt-out safely and marks account_disconnected=true.
    let disc_opt_out = json!({
        "account_id": "acc_li_disc",
        "account_type": "LINKEDIN",
        "account_info": {"type": "LINKEDIN", "user_id": "desk-li-old-urn"},
        "event": "message_received",
        "message_id": "m_disc_1",
        "chat_id": "chat_disc_1",
        "timestamp": now.to_rfc3339(),
        "sender": {"attendee_provider_id": "li-alex-1"},
        "message": "Please do not contact me"
    });
    assert_eq!(
        deliver_signed(&db, &cfg, &disc_opt_out, now).await.body["outcome"],
        "processed"
    );
    assert_eq!(
        f.ask("contact_context", json!({"id": c1["id"]})).await["contact"]["suppressed"],
        true
    );

    // Verify inbound.unmatched events were published in order for unmatched_channel, unmatched_contact, ambiguous_contact.
    let evs = f
        .ask("events_since", json!({"after": 0, "limit": 100}))
        .await;
    let unmatched_reasons: Vec<_> = evs["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "inbound.unmatched")
        .map(|e| e["detail"]["reason"].as_str().unwrap())
        .collect();
    assert_eq!(
        unmatched_reasons,
        vec![
            "unmatched_channel",
            "unmatched_contact",
            "ambiguous_contact"
        ]
    );
}

#[sqlx::test]
async fn plan_stop_conditions_opt_out_suppression_and_atomic_dispatch_guards(db: PgPool) {
    create_mock_unipile_accounts(&db).await;
    let f = Fixture::new(&db).await;
    let ca = f.person("Priya", "priya@juniper.example").await;
    let cb = f.person("Noor", "noor@tern.example").await;
    let cc = f.person("Drew", "drew@orbit.example").await;

    let email_sender = f.sender("email", "desk@example.invalid").await;
    let li_sender = f.sender("linkedin", "desk-li").await;
    let wa_sender = f.sender("whatsapp", "+15550000009").await;

    let ca_li = f.own("contact_address_set", json!({"contact_id":ca["id"],"version":ca["version"],"channel":"linkedin","address":"priya-li"})).await;
    let cc_wa = f.own("contact_address_set", json!({"contact_id":cc["id"],"version":cc["version"],"channel":"whatsapp","address":"+1 (555) 019-9999"})).await;

    bind_unipile_account(&db, f.owner.workspace_id, &email_sender, "acc_s_mail", None).await;
    bind_unipile_account(&db, f.owner.workspace_id, &li_sender, "acc_s_li", None).await;
    bind_unipile_account(&db, f.owner.workspace_id, &wa_sender, "acc_s_wa", None).await;

    // Campaign 1 (with bounce stop condition for Contact A + normal plan for Contact B)
    let (_, camp1) = f.campaign(&[&ca, &cb, &cc]).await;
    let (_, camp2) = f.campaign(&[&ca]).await;
    let (_, camp3) = f.campaign(&[&ca]).await;

    let p_a_cancelled = f
        .ask(
            "plan_save",
            json!({
                "campaign_id": camp3["id"],
                "contact_id": ca["id"],
                "contact_version": ca_li["version"],
                "status": "cancelled",
                "touches": [{"channel":"email","sender_id":email_sender["id"],"subject":"Old","body":"Already cancelled","due_at":"2031-03-04T10:00:00Z"}]
            }),
        )
        .await;

    let p_a_bounce = f.ask("plan_save", json!({
        "campaign_id": camp1["id"],
        "contact_id": ca["id"],
        "contact_version": ca_li["version"],
        "stop_on": ["bounce"],
        "touches": [{"channel":"email","sender_id":email_sender["id"],"subject":"Intro","body":"Hello Priya","due_at":"2031-03-04T10:00:00Z"}]
    })).await;
    let p_a_no_bounce = f.ask("plan_save", json!({
        "campaign_id": camp2["id"],
        "contact_id": ca["id"],
        "contact_version": ca_li["version"],
        "touches": [{"channel":"linkedin","sender_id":li_sender["id"],"body":"LI ping","due_at":"2031-03-05T10:00:00Z"}]
    })).await;
    let p_b = f.ask("plan_save", json!({
        "campaign_id": camp1["id"],
        "contact_id": cb["id"],
        "contact_version": cb["version"],
        "stop_on": ["bounce"],
        "touches": [{"channel":"email","sender_id":email_sender["id"],"subject":"Intro","body":"Hello Noor","due_at":"2031-03-04T10:00:00Z"}]
    })).await;
    let p_c = f.ask("plan_save", json!({
        "campaign_id": camp1["id"],
        "contact_id": cc["id"],
        "contact_version": cc_wa["version"],
        "touches": [{"channel":"whatsapp","sender_id":wa_sender["id"],"body":"WA follow up","due_at":"2031-03-04T10:00:00Z"}]
    })).await;

    for plan in [&p_a_bounce, &p_a_no_bounce, &p_b, &p_c] {
        assert_eq!(f.approve(plan).await["approval"], "approved");
    }

    // Contact C also has an active newsletter subscription, a pending edition action, and a pending one-off action.
    f.own("agent_set", json!({"id":f.agent.id,"enabled":true,"can_write":true,"can_publish":true,"send_mode":"review"})).await;
    f.own(
        "subscription_set",
        json!({"contact_id":cc["id"],"topic":"updates","subscribed":true,"evidence":"Opt-in"}),
    )
    .await;
    let edition = f
        .ask(
            "newsletter_publish",
            json!({"topic":"updates","subject":"News","body":"Body","max_recipients":5}),
        )
        .await;
    let pending_one_off = f.ask("message_send", json!({"contact_id":cc["id"],"version":cc_wa["version"],"subject":"One off","body":"Checking in"})).await;
    assert_eq!(pending_one_off["status"], "pending");

    let cfg = hmac_config();
    let now = Utc::now();

    // 1. Bounce for Contact A stops ONLY `p_a_bounce`, leaving `p_a_no_bounce` and `p_b` approved & active!
    let bounce = json!({
        "id": "evt_bounce_a",
        "created_at": now.to_rfc3339(),
        "account_id": "acc_s_mail",
        "account_provider": "GOOGLE",
        "type": "email.new.bounce",
        "payload": {
            "bounce_id": "bnc_1",
            "email_id": "orig_em_1",
            "recipient": "priya@juniper.example",
            "type": "no_such_recipient",
            "code": 550,
            "reason": "550 5.1.1 User unknown"
        }
    });
    assert_eq!(
        deliver_signed(&db, &cfg, &bounce, now).await.body["outcome"],
        "processed"
    );
    assert_eq!(
        f.ask("plan_get", json!({"id": p_a_bounce["id"]})).await["status"],
        "stopped"
    );
    assert_eq!(
        f.ask("plan_get", json!({"id": p_a_bounce["id"]})).await["approval"],
        "invalidated"
    );
    assert_eq!(
        f.ask("plan_get", json!({"id": p_a_no_bounce["id"]})).await["status"],
        "active"
    );
    assert_eq!(
        f.ask("plan_get", json!({"id": p_a_no_bounce["id"]})).await["approval"],
        "approved"
    );
    assert_eq!(
        f.ask("plan_get", json!({"id": p_b["id"]})).await["status"],
        "active"
    );
    assert_eq!(
        f.ask("plan_get", json!({"id": p_b["id"]})).await["approval"],
        "approved"
    );

    // 2. LinkedIn reply from Contact A stops `p_a_no_bounce` while leaving Contact B untouched!
    let li_reply = json!({
        "account_id": "acc_s_li",
        "account_type": "LINKEDIN",
        "account_info": {"type": "LINKEDIN", "user_id": "desk-li-urn"},
        "event": "message_received",
        "message_id": "li_msg_a_1",
        "chat_id": "li_chat_a",
        "timestamp": now.to_rfc3339(),
        "sender": {"attendee_provider_id": "priya-li"},
        "message": "Happy to chat next week!"
    });
    assert_eq!(
        deliver_signed(&db, &cfg, &li_reply, now).await.body["outcome"],
        "processed"
    );
    assert_eq!(
        f.ask("plan_get", json!({"id": p_a_no_bounce["id"]})).await["status"],
        "stopped"
    );
    assert_eq!(
        f.ask("plan_get", json!({"id": p_a_no_bounce["id"]})).await["approval"],
        "invalidated"
    );
    // Already-cancelled plans stay cancelled and are never rewritten to stopped.
    let p_a_cancelled_after = f.ask("plan_get", json!({"id": p_a_cancelled["id"]})).await;
    assert_eq!(p_a_cancelled_after["status"], "cancelled");
    assert_eq!(p_a_cancelled_after["version"], p_a_cancelled["version"]);
    assert_eq!(
        f.ask("plan_get", json!({"id": p_b["id"]})).await["status"],
        "active"
    );
    assert_eq!(
        f.ask("plan_get", json!({"id": p_b["id"]})).await["approval"],
        "approved"
    );

    // 3. WhatsApp STOP opt-out from Contact C suppresses future messages, unsubscribes topics,
    //    cancels pending actions, stops plans, invalidates approvals, and writes atomic dispatch guard!
    let wa_stop = json!({
        "id": "evt_wa_stop_c",
        "created_at": now.to_rfc3339(),
        "account_id": "acc_s_wa",
        "account_provider": "WHATSAPP",
        "type": "message.new",
        "payload": {
            "id": "wa_msg_stop_1",
            "chat_id": "wa_chat_c",
            "sender_id": "15550199999@s.whatsapp.net",
            "text": "STOP",
            "timestamp": now.to_rfc3339(),
            "is_sender": false
        }
    });
    assert_eq!(
        deliver_signed(&db, &cfg, &wa_stop, now).await.body["outcome"],
        "processed"
    );

    let c_ctx = f.ask("contact_context", json!({"id": cc["id"]})).await;
    assert_eq!(c_ctx["contact"]["suppressed"], true);
    assert_eq!(c_ctx["contact"]["topics"], json!([]));
    assert_eq!(
        f.ask("message_status", json!({"id": pending_one_off["id"]}))
            .await["status"],
        "cancelled"
    );
    assert_eq!(
        f.refused(
            &f.owner,
            "approval_decide",
            json!({"id": pending_one_off["id"], "approve": true})
        )
        .await,
        "Record unavailable or version changed. Refresh and retry."
    );
    let ed_status = f
        .ask("newsletter_status", json!({"id": edition["id"]}))
        .await;
    assert_eq!(ed_status["cancelled"], 1);
    assert_eq!(ed_status["pending"], 0);
    assert_eq!(
        f.ask("newsletter_audience", json!({"topic": "updates"}))
            .await["eligible"],
        0
    );

    let p_c_after = f.ask("plan_get", json!({"id": p_c["id"]})).await;
    assert_eq!(p_c_after["status"], "stopped");
    assert_eq!(p_c_after["approval"], "invalidated");
    assert_eq!(
        p_c_after["decisions"][0]["invalidated_reason"],
        "contact opted out"
    );

    // Future message_send and plan_save for opted-out Contact C are refused!
    assert!(
        f.refused(&f.agent, "message_send", json!({"contact_id":cc["id"],"version":c_ctx["contact"]["version"],"subject":"Again","body":"Blocked"}))
            .await
            .starts_with("Contact suppressed")
    );
    assert!(
        f.refused(&f.agent, "plan_save", json!({"id":p_c["id"],"version":p_c_after["version"],"contact_version":c_ctx["contact"]["version"],"status":"active","touches":[{"channel":"whatsapp","sender_id":wa_sender["id"],"body":"Blocked","due_at":"2031-03-09T10:00:00Z"}]}))
            .await
            .starts_with("Contact suppressed")
    );

    // Atomic dispatch_guards rows exist with matching contact_version and active=true.
    let guard_reasons: Vec<(String, String, bool)> = sqlx::query_as(
        "SELECT channel, reason, active FROM dispatch_guards WHERE workspace_id = $1 AND contact_id = $2 ORDER BY channel, reason",
    )
    .bind(f.owner.workspace_id)
    .bind(cc["id"].as_str().unwrap().parse::<Uuid>().unwrap())
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(
        guard_reasons,
        vec![
            ("all".into(), "opt_out".into(), true),
            ("whatsapp".into(), "reply".into(), true),
        ]
    );

    // Owner unsuppressing clears the active opt-out guard.
    f.own(
        "contact_update",
        json!({"id":cc["id"],"version":c_ctx["contact"]["version"],"suppressed":false}),
    )
    .await;
    let opt_out_active: bool = sqlx::query_scalar(
        "SELECT active FROM dispatch_guards WHERE workspace_id = $1 AND contact_id = $2 AND reason = 'opt_out'",
    )
    .bind(f.owner.workspace_id)
    .bind(cc["id"].as_str().unwrap().parse::<Uuid>().unwrap())
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(!opt_out_active);
}

#[sqlx::test]
async fn authorized_agent_reads_conversation_and_revises_stopped_plan(db: PgPool) {
    create_mock_unipile_accounts(&db).await;
    let f = Fixture::new(&db).await;
    let c = f.person("Isaac", "isaac@hearth.example").await;
    let s = f.sender("email", "desk@example.invalid").await;
    bind_unipile_account(&db, f.owner.workspace_id, &s, "acc_revise_1", None).await;

    let (_, camp) = f.campaign(&[&c]).await;
    let plan = f.ask("plan_save", json!({
        "campaign_id": camp["id"],
        "contact_id": c["id"],
        "contact_version": c["version"],
        "touches": [
            {"channel":"email","sender_id":s["id"],"subject":"Intro","body":"Touch 1 sent","due_at":"2031-03-04T10:00:00Z"},
            {"channel":"email","sender_id":s["id"],"subject":"Follow up","body":"Old touch 2","due_at":"2031-03-07T10:00:00Z"}
        ]
    })).await;
    let plan = f.approve(&plan).await;
    let touch1 = plan["touches"][0].clone();
    let delivered_id = record_delivery(&db, &plan, &touch1).await;

    let now = Utc::now();
    let cfg = hmac_config();
    let reply = json!({
        "email_id": "em_isaac_reply_1",
        "account_id": "acc_revise_1",
        "event": "mail_received",
        "date": now.to_rfc3339(),
        "from_attendee": {"display_name": "Isaac Miller", "identifier": "Isaac@Hearth.Example"},
        "to_attendees": [{"identifier": "desk@example.invalid"}],
        "subject": "Re: Intro",
        "body_plain": "Interested! Can you send the architecture notes next Tuesday?",
        "in_reply_to": {"id": "thr_isaac_1", "message_id": "<orig@example.invalid>"}
    });
    assert_eq!(
        deliver_signed(&db, &cfg, &reply, now).await.body["outcome"],
        "processed"
    );

    // Agent reads conversation through MCP tools (events_since, reply_list by contact & thread, delivery_history, contact_context, plan_get).
    let replies = f.ask("reply_list", json!({"contact_id": c["id"]})).await;
    assert_eq!(replies["replies"].as_array().unwrap().len(), 1);
    let r0 = &replies["replies"][0];
    assert_eq!(r0["source"], "unipile");
    assert_eq!(r0["channel"], "email");
    assert_eq!(
        r0["body"],
        "Interested! Can you send the architecture notes next Tuesday?"
    );
    let thread_id = r0["thread_id"].as_str().unwrap();
    let by_thread = f.ask("reply_list", json!({"thread_id": thread_id})).await;
    assert_eq!(by_thread["replies"], replies["replies"]);

    let deliveries = f
        .ask("delivery_history", json!({"plan_id": plan["id"]}))
        .await;
    assert_eq!(deliveries["deliveries"][0]["id"], delivered_id.to_string());

    let ctx = f.ask("contact_context", json!({"id": c["id"]})).await;
    let stopped = f.ask("plan_get", json!({"id": plan["id"]})).await;
    assert_eq!(stopped["status"], "stopped");
    assert_eq!(stopped["approval"], "invalidated");

    // Blind status-only resume of a stopped plan is refused!
    assert_eq!(
        f.refused(
            &f.agent,
            "plan_save",
            json!({"id": plan["id"], "version": stopped["version"], "status": "active"})
        )
        .await,
        "A stopped plan must be revised before resuming."
    );

    // Read-only agent cannot revise the plan.
    let reader = make_actor(&db, f.owner.workspace_id, "ReadOnly", false).await;
    f.own(
        "agent_set",
        json!({"id": reader.id, "enabled": true, "can_write": false, "send_mode": "deny"}),
    )
    .await;
    let revision_args = json!({
        "id": plan["id"],
        "version": stopped["version"],
        "contact_version": ctx["contact"]["version"],
        "status": "active",
        "touches": [
            {"channel":"email","sender_id":s["id"],"subject":"Re: Intro","body":"Here are the architecture notes for Tuesday.","due_at":"2031-03-11T10:00:00Z"}
        ]
    });
    assert_eq!(
        f.refused(&reader, "plan_save", revision_args.clone()).await,
        "Write access denied"
    );

    // Authorized agent previews and saves the revised plan; delivered Touch 1 stays intact.
    let preview = f.ask("plan_preview", revision_args.clone()).await;
    assert_eq!(preview["saved"], false);
    assert_eq!(preview["touches"].as_array().unwrap().len(), 2);

    let revised = f.ask("plan_save", revision_args).await;
    assert_eq!(revised["status"], "active");
    assert_eq!(revised["approval"], "invalidated");
    assert_eq!(revised["touches"].as_array().unwrap().len(), 2);
    assert_eq!(revised["touches"][0]["id"], touch1["id"]);
    assert_eq!(
        revised["touches"][0]["delivery_id"],
        delivered_id.to_string()
    );
    assert_eq!(
        revised["touches"][1]["body"],
        "Here are the architecture notes for Tuesday."
    );

    // Owner approves the revised plan version; version history captures every step including Unipile inbound stop.
    let reapproved = f.approve(&revised).await;
    assert_eq!(reapproved["approval"], "approved");
    let history = f
        .ask(
            "outreach_history",
            json!({"kind": "plan", "id": plan["id"]}),
        )
        .await;
    let versions: Vec<(i64, String, String)> = history["versions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| {
            (
                v["version"].as_i64().unwrap(),
                v["actor"].as_str().unwrap().to_owned(),
                v["snapshot"]["status"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        versions,
        vec![
            (3, "Planner".into(), "active".into()),
            (2, "Unipile inbound".into(), "stopped".into()),
            (1, "Planner".into(), "active".into()),
        ]
    );
}

#[sqlx::test]
async fn action_and_thread_fallback_associations(db: PgPool) {
    create_mock_unipile_accounts(&db).await;
    let f = Fixture::new(&db).await;
    let c = f.person("Elena", "elena-old@riverstone.example").await;
    let s = f.sender("email", "desk@example.invalid").await;
    bind_unipile_account(&db, f.owner.workspace_id, &s, "acc_fb_1", None).await;

    // Record an outbound action to the contact's old email, then owner updates contact email.
    let (_, camp) = f.campaign(&[&c]).await;
    let plan = f.ask("plan_save", json!({
        "campaign_id": camp["id"],
        "contact_id": c["id"],
        "contact_version": c["version"],
        "touches": [{"channel":"email","sender_id":s["id"],"subject":"Hi","body":"First","due_at":"2031-03-04T10:00:00Z"}]
    })).await;
    record_delivery(&db, &plan, &plan["touches"][0]).await;
    f.own(
        "contact_update",
        json!({"id": c["id"], "version": c["version"], "email": "elena-new@riverstone.example"}),
    )
    .await;

    let now = Utc::now();
    let cfg = hmac_config();

    // 1. Reply comes from old address we sent to -> correlated via `actions`!
    let r1 = json!({
        "email_id": "em_fb_1",
        "account_id": "acc_fb_1",
        "event": "mail_received",
        "date": now.to_rfc3339(),
        "from_attendee": {"identifier": "elena-old@riverstone.example"},
        "subject": "Re: Hi",
        "body_plain": "Replying from my old alias",
        "in_reply_to": {"id": "thr_fb_1"}
    });
    assert_eq!(
        deliver_signed(&db, &cfg, &r1, now).await.body["outcome"],
        "processed"
    );

    // 2. Follow-up on the same thread arrives with an unknown secondary alias -> correlated via `inbound_threads`!
    let r2 = json!({
        "email_id": "em_fb_2",
        "account_id": "acc_fb_1",
        "event": "mail_received",
        "date": (now + Duration::seconds(10)).to_rfc3339(),
        "from_attendee": {"identifier": "elena-alias@riverstone.example"},
        "subject": "Re: Hi",
        "body_plain": "Follow up on same thread",
        "in_reply_to": {"id": "thr_fb_1"}
    });
    assert_eq!(
        deliver_signed(&db, &cfg, &r2, now).await.body["outcome"],
        "processed"
    );

    let replies = f.ask("reply_list", json!({"contact_id": c["id"]})).await;
    assert_eq!(replies["replies"].as_array().unwrap().len(), 2);
    assert_eq!(
        replies["replies"][0]["thread_id"],
        replies["replies"][1]["thread_id"]
    );
}

#[sqlx::test]
async fn live_axum_router_handles_http_webhook_end_to_end(db: PgPool) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    create_mock_unipile_accounts(&db).await;
    let f = Fixture::new(&db).await;
    let c = f.person("Avery", "avery@lakeview.example").await;
    let s = f.sender("email", "desk@example.invalid").await;
    bind_unipile_account(&db, f.owner.workspace_id, &s, "acc_http_live", None).await;
    let (_, camp) = f.campaign(&[&c]).await;
    let plan = f
        .ask(
            "plan_save",
            json!({
                "campaign_id": camp["id"],
                "contact_id": c["id"],
                "contact_version": c["version"],
                "touches": [{"channel":"email","sender_id":s["id"],"subject":"Hi","body":"Hello","due_at":"2031-03-04T10:00:00Z"}]
            }),
        )
        .await;
    f.approve(&plan).await;

    let app = router(db.clone(), hmac_config());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let now = Utc::now();
    let body = serde_json::to_vec(&json!({
        "id": "evt_tcp_1",
        "account_id": "acc_http_live",
        "account_provider": "GOOGLE",
        "type": "email.new",
        "payload": {
            "id": "mail_tcp_1",
            "thread_id": "thr_tcp_1",
            "from_attendee": {"identifier": "avery@lakeview.example"},
            "to_attendees": [{"identifier": "desk@example.invalid"}],
            "role": "inbox",
            "subject": "Re: Hi",
            "body_plain": "Thanks for reaching out, let's talk Friday.",
            "date": now.to_rfc3339()
        }
    }))
    .unwrap();
    let sig = sign_headers(TEST_HMAC_SECRET, &body, now)
        .get("unipile-signature")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();

    async fn send_http(
        addr: std::net::SocketAddr,
        signature_header: Option<&str>,
        payload: &[u8],
    ) -> String {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut req = format!(
            "POST /webhooks/unipile HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
            payload.len()
        );
        if let Some(sig) = signature_header {
            req.push_str(&format!("unipile-signature: {sig}\r\n"));
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes()).await.unwrap();
        stream.write_all(payload).await.unwrap();
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).await.unwrap();
        String::from_utf8(resp).unwrap()
    }

    // Unauthenticated request rejected over HTTP.
    let unauth = send_http(addr, None, &body).await;
    assert!(unauth.starts_with("HTTP/1.1 401 "), "{unauth}");

    // Signed request accepted and stops plan.
    let ok = send_http(addr, Some(&sig), &body).await;
    assert!(ok.starts_with("HTTP/1.1 200 "), "{ok}");
    assert!(ok.contains("\"outcome\":\"processed\""), "{ok}");
    assert!(!ok.contains(&f.owner.workspace_id.to_string()), "{ok}");
    assert!(!ok.contains(c["id"].as_str().unwrap()), "{ok}");

    // Duplicate retry returns duplicate.
    let dup = send_http(addr, Some(&sig), &body).await;
    assert!(dup.starts_with("HTTP/1.1 200 "), "{dup}");
    assert!(dup.contains("\"outcome\":\"duplicate\""), "{dup}");

    assert_eq!(
        f.ask("plan_get", json!({"id": plan["id"]})).await["status"],
        "stopped"
    );

    server.abort();
}

#[sqlx::test]
async fn outbound_echoes_and_unknown_direction_do_not_stop_plan_while_genuine_reply_stops_once(
    db: PgPool,
) {
    create_mock_unipile_accounts(&db).await;
    let f = Fixture::new(&db).await;
    let c_msg = f.person("Maya", "maya@example.invalid").await;
    let c_mail = f.person("Theo", "theo@example.invalid").await;

    let li_sender = f.sender("linkedin", "desk-li-handle").await;
    let wa_sender = f.sender("whatsapp", "+1 (555) 000-4444").await;
    let mail_sender = f.sender("email", "desk@example.invalid").await;

    let c_msg_li = f
        .own(
            "contact_address_set",
            json!({"contact_id": c_msg["id"], "version": c_msg["version"], "channel": "linkedin", "address": "ACoAAProspectMaya"}),
        )
        .await;
    let c_msg_wa = f
        .own(
            "contact_address_set",
            json!({"contact_id": c_msg["id"], "version": c_msg_li["version"], "channel": "whatsapp", "address": "+15550105555"}),
        )
        .await;

    bind_unipile_account(&db, f.owner.workspace_id, &li_sender, "acc_dir_li", None).await;
    bind_unipile_account(&db, f.owner.workspace_id, &wa_sender, "acc_dir_wa", None).await;
    bind_unipile_account(
        &db,
        f.owner.workspace_id,
        &mail_sender,
        "acc_dir_mail",
        None,
    )
    .await;

    let (_, camp) = f.campaign(&[&c_msg, &c_mail]).await;
    let p_msg = f
        .ask(
            "plan_save",
            json!({
                "campaign_id": camp["id"],
                "contact_id": c_msg["id"],
                "contact_version": c_msg_wa["version"],
                "touches": [
                    {"channel": "linkedin", "sender_id": li_sender["id"], "body": "Follow up 1", "due_at": "2031-03-04T10:00:00Z"},
                    {"channel": "linkedin", "sender_id": li_sender["id"], "body": "Follow up 2", "due_at": "2031-03-06T10:00:00Z"}
                ]
            }),
        )
        .await;
    let p_mail = f
        .ask(
            "plan_save",
            json!({
                "campaign_id": camp["id"],
                "contact_id": c_mail["id"],
                "contact_version": c_mail["version"],
                "touches": [
                    {"channel": "email", "sender_id": mail_sender["id"], "subject": "Hello", "body": "Touch 1", "due_at": "2031-03-04T10:00:00Z"},
                    {"channel": "email", "sender_id": mail_sender["id"], "subject": "Follow up", "body": "Touch 2", "due_at": "2031-03-06T10:00:00Z"}
                ]
            }),
        )
        .await;
    assert_eq!(f.approve(&p_msg).await["approval"], "approved");
    assert_eq!(f.approve(&p_mail).await["approval"], "approved");

    let cfg = hmac_config();
    let now = Utc::now();

    // --- 1. Messaging channel outbound echoes (even with opt-out keyword "STOP") ---
    for echo in [
        // Unipile v1 message_received where account_info.user_id === sender.attendee_provider_id
        json!({
            "account_id": "acc_dir_li",
            "account_type": "LINKEDIN",
            "account_info": {"type": "LINKEDIN", "feature": "classic", "user_id": "ACoAAConnectedDesk"},
            "event": "message_received",
            "chat_id": "chat_maya_1",
            "message_id": "li_echo_1",
            "timestamp": now.to_rfc3339(),
            "sender": {
                "attendee_id": "att_desk",
                "attendee_name": "Desk User",
                "attendee_provider_id": "ACoAAConnectedDesk"
            },
            "message": "STOP"
        }),
        // Unipile v2 message.new where is_sender === true
        json!({
            "id": "evt_li_echo_v2",
            "account_id": "acc_dir_li",
            "account_provider": "LINKEDIN",
            "type": "message.new",
            "payload": {
                "id": "li_echo_2",
                "chat_id": "chat_maya_1",
                "sender_id": "ACoAAProspectMaya",
                "text": "Following up from mobile",
                "timestamp": now.to_rfc3339(),
                "is_sender": true
            }
        }),
        // WhatsApp echo where sender JID matches formatted sender_accounts.address "+1 (555) 000-4444"
        json!({
            "account_id": "acc_dir_wa",
            "account_type": "WHATSAPP",
            "event": "message_received",
            "chat_id": "wa_chat_maya",
            "message_id": "wa_echo_fmt",
            "timestamp": now.to_rfc3339(),
            "sender": {"attendee_provider_id": "15550004444@s.whatsapp.net"},
            "message": "Sent from phone"
        }),
    ] {
        assert_eq!(
            deliver_signed(&db, &cfg, &echo, now).await.body["outcome"],
            "ignored",
            "{echo}"
        );
    }

    // --- 2. Messaging channel unknown direction -> fail closed (unmatched / unknown_direction) ---
    for unknown_msg in [
        // v1 message_received missing both is_sender and account_info.user_id
        json!({
            "account_id": "acc_dir_li",
            "account_type": "LINKEDIN",
            "event": "message_received",
            "chat_id": "chat_maya_1",
            "message_id": "li_unknown_1",
            "timestamp": now.to_rfc3339(),
            "sender": {"attendee_provider_id": "ACoAAProspectMaya"},
            "message": "STOP"
        }),
        // v1 message_received with account_info.user_id present but sender missing
        json!({
            "account_id": "acc_dir_li",
            "account_type": "LINKEDIN",
            "account_info": {"type": "LINKEDIN", "user_id": "ACoAAConnectedDesk"},
            "event": "message_received",
            "chat_id": "chat_maya_1",
            "message_id": "li_unknown_2",
            "timestamp": now.to_rfc3339(),
            "message": "No sender metadata"
        }),
        // v2 message.new missing both is_sender and account_info.user_id
        json!({
            "id": "evt_wa_unknown_v2",
            "account_id": "acc_dir_wa",
            "account_provider": "WHATSAPP",
            "type": "message.new",
            "payload": {
                "id": "wa_unknown_1",
                "chat_id": "wa_chat_maya",
                "sender_id": "15550105555@s.whatsapp.net",
                "text": "Direction omitted",
                "timestamp": now.to_rfc3339()
            }
        }),
    ] {
        assert_eq!(
            deliver_signed(&db, &cfg, &unknown_msg, now).await.body["outcome"],
            "unmatched",
            "{unknown_msg}"
        );
    }

    // Messaging plan MUST STILL be active & approved and contact unsuppressed!
    let p_msg_still = f.ask("plan_get", json!({"id": p_msg["id"]})).await;
    assert_eq!(p_msg_still["status"], "active");
    assert_eq!(p_msg_still["approval"], "approved");
    assert_eq!(
        f.ask("contact_context", json!({"id": c_msg["id"]})).await["contact"]["suppressed"],
        false
    );

    // --- 3. Email channel outbound echoes (sent mail via event, role, folders, from_attendee, is_sender) ---
    for email_echo in [
        // Unipile v1 mail_sent
        json!({
            "email_id": "em_sent_v1",
            "account_id": "acc_dir_mail",
            "event": "mail_sent",
            "date": now.to_rfc3339(),
            "from_attendee": {"identifier": "desk@example.invalid"},
            "to_attendees": [{"identifier": "theo@example.invalid"}],
            "folders": ["Sent"],
            "role": "sent",
            "origin": "unipile",
            "subject": "Hello",
            "body_plain": "Sent from Unipile"
        }),
        // Unipile v1 mail_received with role=sent
        json!({
            "email_id": "em_role_sent",
            "account_id": "acc_dir_mail",
            "event": "mail_received",
            "date": now.to_rfc3339(),
            "from_attendee": {"identifier": "alias-desk@example.invalid"},
            "to_attendees": [{"identifier": "theo@example.invalid"}],
            "role": "sent",
            "subject": "Hello",
            "body_plain": "STOP"
        }),
        // Unipile v1 mail_received with Sent folder and no role
        json!({
            "email_id": "em_folder_sent",
            "account_id": "acc_dir_mail",
            "event": "mail_received",
            "date": now.to_rfc3339(),
            "from_attendee": {"identifier": "alias-desk@example.invalid"},
            "to_attendees": [{"identifier": "theo@example.invalid"}],
            "folders": ["[Gmail]/Sent Mail"],
            "subject": "Hello",
            "body_plain": "Sent from webmail"
        }),
        // Unipile v1 mail_received where from_attendee matches sender_accounts.address
        json!({
            "email_id": "em_from_self",
            "account_id": "acc_dir_mail",
            "event": "mail_received",
            "date": now.to_rfc3339(),
            "from_attendee": {"identifier": "Desk <DESK@example.invalid>"},
            "to_attendees": [{"identifier": "theo@example.invalid"}],
            "folders": ["Inbox"],
            "role": "inbox",
            "subject": "Hello",
            "body_plain": "Self CC copy"
        }),
        // Unipile v2 email.new with is_sender=true
        json!({
            "id": "evt_email_echo_v2",
            "account_id": "acc_dir_mail",
            "account_provider": "GOOGLE",
            "type": "email.new",
            "payload": {
                "id": "em_v2_sent",
                "from_attendee": {"identifier": "theo@example.invalid"},
                "to_attendees": [{"identifier": "desk@example.invalid"}],
                "subject": "Hello",
                "body_plain": "Marked is_sender=true",
                "is_sender": true,
                "date": now.to_rfc3339()
            }
        }),
    ] {
        assert_eq!(
            deliver_signed(&db, &cfg, &email_echo, now).await.body["outcome"],
            "ignored",
            "{email_echo}"
        );
    }

    // --- 4. Email channel unknown direction -> fail closed (unmatched / unknown_direction) ---
    for unknown_email in [
        // v1 mail_received missing from_attendee and is_sender
        json!({
            "email_id": "em_unknown_no_from",
            "account_id": "acc_dir_mail",
            "event": "mail_received",
            "date": now.to_rfc3339(),
            "subject": "Re: Hello",
            "body_plain": "STOP"
        }),
        // v1 mail_received with ambiguous non-inbox role and no recipient/inbox proof
        json!({
            "email_id": "em_unknown_role",
            "account_id": "acc_dir_mail",
            "event": "mail_received",
            "date": now.to_rfc3339(),
            "from_attendee": {"identifier": "theo@example.invalid"},
            "role": "archive",
            "subject": "Re: Hello",
            "body_plain": "Ambiguous archived sync"
        }),
        // v2 email.new missing is_sender, role, folders, and to_attendees
        json!({
            "id": "evt_em_v2_unknown",
            "account_id": "acc_dir_mail",
            "account_provider": "GOOGLE",
            "type": "email.new",
            "payload": {
                "id": "em_v2_unknown",
                "from_attendee": {"identifier": "theo@example.invalid"},
                "subject": "Re: Hello",
                "body_plain": "No direction proof on v2 email.new",
                "date": now.to_rfc3339()
            }
        }),
    ] {
        assert_eq!(
            deliver_signed(&db, &cfg, &unknown_email, now).await.body["outcome"],
            "unmatched",
            "{unknown_email}"
        );
    }

    // Email plan MUST STILL be active & approved and contact unsuppressed!
    let p_mail_still = f.ask("plan_get", json!({"id": p_mail["id"]})).await;
    assert_eq!(p_mail_still["status"], "active");
    assert_eq!(p_mail_still["approval"], "approved");
    assert_eq!(
        f.ask("contact_context", json!({"id": c_mail["id"]})).await["contact"]["suppressed"],
        false
    );

    // --- 5. Genuine recipient responses stop each plan EXACTLY ONCE ---
    let genuine_msg = json!({
        "account_id": "acc_dir_li",
        "account_type": "LINKEDIN",
        "account_info": {"type": "LINKEDIN", "feature": "classic", "user_id": "ACoAAConnectedDesk"},
        "event": "message_received",
        "chat_id": "chat_maya_1",
        "message_id": "li_real_reply_1",
        "timestamp": now.to_rfc3339(),
        "sender": {
            "attendee_id": "att_maya",
            "attendee_name": "Maya",
            "attendee_provider_id": "ACoAAProspectMaya"
        },
        "message": "Thanks, let's connect next Thursday!"
    });
    assert_eq!(
        deliver_signed(&db, &cfg, &genuine_msg, now).await.body["outcome"],
        "processed"
    );
    // Duplicate retry of the genuine reply is a no-op.
    assert_eq!(
        deliver_signed(&db, &cfg, &genuine_msg, now).await.body["outcome"],
        "duplicate"
    );
    // Second genuine reply on the already-stopped plan records the reply without stopping again.
    let mut second_msg = genuine_msg.clone();
    second_msg["message_id"] = json!("li_real_reply_2");
    second_msg["message"] = json!("2pm works best.");
    assert_eq!(
        deliver_signed(&db, &cfg, &second_msg, now + Duration::seconds(5))
            .await
            .body["outcome"],
        "processed"
    );

    // Genuine email reply (including origin="unipile" as in Unipile's documented mail_received example!)
    let genuine_email = json!({
        "email_id": "em_real_reply_1",
        "account_id": "acc_dir_mail",
        "event": "mail_received",
        "date": now.to_rfc3339(),
        "from_attendee": {"identifier": "theo@example.invalid"},
        "to_attendees": [{"identifier": "desk@example.invalid"}],
        "folders": ["Inbox"],
        "role": "inbox",
        "origin": "unipile",
        "subject": "Re: Hello",
        "body_plain": "Happy to review a proposal next week."
    });
    assert_eq!(
        deliver_signed(&db, &cfg, &genuine_email, now).await.body["outcome"],
        "processed"
    );
    assert_eq!(
        deliver_signed(&db, &cfg, &genuine_email, now).await.body["outcome"],
        "duplicate"
    );
    let mut second_email = genuine_email.clone();
    second_email["email_id"] = json!("em_real_reply_2");
    second_email["body_plain"] = json!("Adding one more question.");
    assert_eq!(
        deliver_signed(&db, &cfg, &second_email, now + Duration::seconds(5))
            .await
            .body["outcome"],
        "processed"
    );

    // Both plans are stopped at version 2 (stopped exactly once!).
    let p_msg_done = f.ask("plan_get", json!({"id": p_msg["id"]})).await;
    let p_mail_done = f.ask("plan_get", json!({"id": p_mail["id"]})).await;
    assert_eq!(
        (&p_msg_done["status"], &p_msg_done["version"]),
        (&json!("stopped"), &json!(2))
    );
    assert_eq!(
        (&p_mail_done["status"], &p_mail_done["version"]),
        (&json!("stopped"), &json!(2))
    );

    let events = f
        .ask("events_since", json!({"after": 0, "limit": 100}))
        .await;
    let ev_list = events["events"].as_array().unwrap();
    let msg_stops = ev_list
        .iter()
        .filter(|e| e["kind"] == "plan.stopped" && e["detail"]["id"] == p_msg["id"])
        .count();
    let mail_stops = ev_list
        .iter()
        .filter(|e| e["kind"] == "plan.stopped" && e["detail"]["id"] == p_mail["id"])
        .count();
    let unknown_dir_events = ev_list
        .iter()
        .filter(|e| {
            e["kind"] == "inbound.unmatched" && e["detail"]["reason"] == "unknown_direction"
        })
        .count();
    assert_eq!(msg_stops, 1);
    assert_eq!(mail_stops, 1);
    assert_eq!(unknown_dir_events, 6);
}

#[sqlx::test]
async fn reconnected_account_on_different_sender_cannot_inherit_prior_conversation(db: PgPool) {
    create_mock_unipile_accounts(&db).await;
    let w1 = Fixture::new(&db).await;
    let w2 = Fixture::new(&db).await;

    let contact = w1.person("Nadia", "nadia@example.invalid").await;
    let sender1 = w1.sender("email", "rep1@example.invalid").await;
    let sender2 = w1.sender("email", "rep2@example.invalid").await;
    let w2_sender = w2.sender("email", "other-ws@example.invalid").await;

    bind_unipile_account(&db, w1.owner.workspace_id, &sender1, "acc_reconn_1", None).await;

    // Campaign 1 uses sender1 and records a delivered outbound action for Nadia.
    let (_, camp1) = w1.campaign(&[&contact]).await;
    let plan1 = w1
        .ask(
            "plan_save",
            json!({
                "campaign_id": camp1["id"],
                "contact_id": contact["id"],
                "contact_version": contact["version"],
                "touches": [{"channel": "email", "sender_id": sender1["id"], "subject": "Intro", "body": "From rep1", "due_at": "2031-03-04T10:00:00Z"}]
            }),
        )
        .await;
    let action_s1 = record_delivery(&db, &plan1, &plan1["touches"][0]).await;

    let cfg = hmac_config();
    let now = Utc::now();

    // 1. Nadia replies on acc_reconn_1 (currently bound to sender1) -> creates thread_s1 linked to Nadia & action_s1.
    let r1 = json!({
        "email_id": "em_reconn_1",
        "account_id": "acc_reconn_1",
        "event": "mail_received",
        "date": now.to_rfc3339(),
        "from_attendee": {"identifier": "nadia@example.invalid"},
        "to_attendees": [{"identifier": "rep1@example.invalid"}],
        "role": "inbox",
        "subject": "Re: Intro",
        "body_plain": "Replying to rep1",
        "in_reply_to": {"id": "thr_shared_provider_id"}
    });
    assert_eq!(
        deliver_signed(&db, &cfg, &r1, now).await.body["outcome"],
        "processed"
    );
    let replies_s1 = w1
        .ask("reply_list", json!({"contact_id": contact["id"]}))
        .await;
    assert_eq!(replies_s1["replies"].as_array().unwrap().len(), 1);
    let thread_s1 = replies_s1["replies"][0]["thread_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(replies_s1["replies"][0]["sender_id"], sender1["id"]);

    // 2. Reconnect acc_reconn_1 to a DIFFERENT sender (sender2) in the same workspace!
    let sender2_id: Uuid = sender2["id"].as_str().unwrap().parse().unwrap();
    sqlx::query(
        "UPDATE unipile_accounts SET sender_id = $1, disconnected_at = NULL WHERE provider_account_id = 'acc_reconn_1'",
    )
    .bind(sender2_id)
    .execute(&db)
    .await
    .unwrap();

    // Create a fresh approved plan for Nadia on sender2.
    let nadia_now = w1
        .ask("contact_context", json!({"id": contact["id"]}))
        .await["contact"]
        .clone();
    let (_, camp2) = w1.campaign(&[&contact]).await;
    let plan2 = w1
        .ask(
            "plan_save",
            json!({
                "campaign_id": camp2["id"],
                "contact_id": contact["id"],
                "contact_version": nadia_now["version"],
                "touches": [{"channel": "email", "sender_id": sender2["id"], "subject": "New intro", "body": "From rep2", "due_at": "2031-03-08T10:00:00Z"}]
            }),
        )
        .await;
    assert_eq!(w1.approve(&plan2).await["approval"], "approved");

    // 3. Unknown-alias email arrives on the SAME provider_thread_id via sender2.
    //    It MUST NOT inherit sender1's thread or Nadia's contact_id via thread fallback!
    let r2_alias = json!({
        "email_id": "em_reconn_2_alias",
        "account_id": "acc_reconn_1",
        "event": "mail_received",
        "date": (now + Duration::seconds(10)).to_rfc3339(),
        "from_attendee": {"identifier": "unknown-alias@example.invalid"},
        "to_attendees": [{"identifier": "rep2@example.invalid"}],
        "role": "inbox",
        "subject": "Re: Intro",
        "body_plain": "Should NOT inherit sender1 thread",
        "in_reply_to": {"id": "thr_shared_provider_id"}
    });
    assert_eq!(
        deliver_signed(&db, &cfg, &r2_alias, now + Duration::seconds(10))
            .await
            .body["outcome"],
        "unmatched"
    );
    // Nadia's plan on sender2 stays active & approved!
    let plan2_still = w1.ask("plan_get", json!({"id": plan2["id"]})).await;
    assert_eq!(plan2_still["status"], "active");
    assert_eq!(plan2_still["approval"], "approved");

    // 4. Even when Nadia herself replies directly to sender2 on the same provider_thread_id,
    //    it gets a distinct thread_id owned by sender2 and MUST NOT inherit sender1's thread or related_action_id.
    let r3_direct = json!({
        "email_id": "em_reconn_3_direct",
        "account_id": "acc_reconn_1",
        "event": "mail_received",
        "date": (now + Duration::seconds(20)).to_rfc3339(),
        "from_attendee": {"identifier": "nadia@example.invalid"},
        "to_attendees": [{"identifier": "rep2@example.invalid"}],
        "role": "inbox",
        "subject": "Re: New intro",
        "body_plain": "Direct reply to rep2",
        "in_reply_to": {"id": "thr_shared_provider_id"}
    });
    assert_eq!(
        deliver_signed(&db, &cfg, &r3_direct, now + Duration::seconds(20))
            .await
            .body["outcome"],
        "processed"
    );
    let replies_after = w1
        .ask("reply_list", json!({"contact_id": contact["id"]}))
        .await;
    let items = replies_after["replies"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let thread_s2 = items[1]["thread_id"].as_str().unwrap().to_owned();
    assert_ne!(thread_s2, thread_s1);
    assert_eq!(items[1]["sender_id"], sender2["id"]);

    // Each thread stays strictly isolated in reply_list(thread_id=...).
    assert_eq!(
        w1.ask("reply_list", json!({"thread_id": thread_s1})).await["replies"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        w1.ask("reply_list", json!({"thread_id": thread_s2})).await["replies"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Verify sender2's inbound_events row did NOT inherit sender1's campaign action_s1.
    let related_for_r3: Option<Uuid> = sqlx::query_scalar(
        "SELECT related_action_id FROM inbound_events WHERE provider_message_id = 'em_reconn_3_direct'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_ne!(related_for_r3, Some(action_s1));

    // 5. Reconnect acc_reconn_1 to another workspace's sender -> zero inheritance across workspaces.
    let w2_sender_id: Uuid = w2_sender["id"].as_str().unwrap().parse().unwrap();
    sqlx::query(
        "UPDATE unipile_accounts SET workspace_id = $1, sender_id = $2 WHERE provider_account_id = 'acc_reconn_1'",
    )
    .bind(w2.owner.workspace_id)
    .bind(w2_sender_id)
    .execute(&db)
    .await
    .unwrap();
    let r4_w2 = json!({
        "email_id": "em_reconn_4_w2",
        "account_id": "acc_reconn_1",
        "event": "mail_received",
        "date": (now + Duration::seconds(30)).to_rfc3339(),
        "from_attendee": {"identifier": "nadia@example.invalid"},
        "to_attendees": [{"identifier": "other-ws@example.invalid"}],
        "role": "inbox",
        "subject": "Re: Intro",
        "body_plain": "Arrived after cross-workspace reconnect",
        "in_reply_to": {"id": "thr_shared_provider_id"}
    });
    assert_eq!(
        deliver_signed(&db, &cfg, &r4_w2, now + Duration::seconds(30))
            .await
            .body["outcome"],
        "unmatched"
    );
    assert_eq!(w2.ask("reply_list", json!({})).await["replies"], json!([]));
}

/// Disposable test mock matching integration's `migrations/0007_unipile.sql` `unipile_deliveries` table.
async fn create_mock_unipile_deliveries(db: &PgPool) {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS unipile_deliveries ( \
            workspace_id uuid NOT NULL, \
            id uuid NOT NULL DEFAULT gen_random_uuid(), \
            correlation_id text NOT NULL, \
            sender_id uuid NOT NULL, \
            unipile_account_id uuid, \
            provider_account_id text NOT NULL, \
            action_id uuid, \
            channel text NOT NULL CHECK(channel IN ('email','linkedin')), \
            operation text NOT NULL, \
            recipient text NOT NULL, \
            recipient_provider_id text, \
            subject text NOT NULL DEFAULT '', \
            body_sha256 bytea NOT NULL, \
            status text NOT NULL, \
            provider_message_id text, \
            provider_chat_id text, \
            updated_at timestamptz NOT NULL DEFAULT now(), \
            PRIMARY KEY(workspace_id, id) \
         )",
    )
    .execute(db)
    .await
    .unwrap();
}

#[sqlx::test]
async fn p1_unmatched_opt_out_reprocesses_once_on_replay_after_account_and_contact_mapping(
    db: PgPool,
) {
    create_mock_unipile_accounts(&db).await;
    let f = Fixture::new(&db).await;
    let cfg = hmac_config();
    let now = Utc::now();

    // --- Subcase A: Missing account mapping on first signed STOP -> add account mapping -> replay ---
    let c_acc = f.person("Sora", "sora@example.invalid").await;
    let s_acc = f.sender("email", "desk-a@example.invalid").await;
    let (_, camp_acc) = f.campaign(&[&c_acc]).await;
    let plan_acc = f
        .ask(
            "plan_save",
            json!({
                "campaign_id": camp_acc["id"],
                "contact_id": c_acc["id"],
                "contact_version": c_acc["version"],
                "touches": [{"channel": "email", "sender_id": s_acc["id"], "subject": "Hi", "body": "Touch 1", "due_at": "2031-03-04T10:00:00Z"}]
            }),
        )
        .await;
    assert_eq!(f.approve(&plan_acc).await["approval"], "approved");

    let stop_missing_acc = json!({
        "id": "evt_p1_missing_acc",
        "created_at": now.to_rfc3339(),
        "account_id": "acc_p1_unmapped_yet",
        "account_provider": "GOOGLE",
        "type": "email.new",
        "payload": {
            "id": "mail_p1_stop_acc",
            "thread_id": "thr_p1_acc",
            "from_attendee": {"identifier": "sora@example.invalid"},
            "to_attendees": [{"identifier": "desk-a@example.invalid"}],
            "role": "inbox",
            "subject": "Re: Hi",
            "body_plain": "STOP",
            "date": now.to_rfc3339()
        }
    });
    // 1. Signed STOP arrives before account is mapped -> unmatched (not permanently consumed).
    assert_eq!(
        deliver_signed(&db, &cfg, &stop_missing_acc, now).await.body,
        json!({"ok": true, "outcome": "unmatched"})
    );
    assert_eq!(
        f.ask("plan_get", json!({"id": plan_acc["id"]})).await["status"],
        "active"
    );
    // Retry while still unmapped does not spam, returns duplicate, and still does not consume.
    assert_eq!(
        deliver_signed(&db, &cfg, &stop_missing_acc, now).await.body,
        json!({"ok": true, "outcome": "duplicate"})
    );

    // 2. Add unipile_accounts mapping, then replay exact same signed STOP.
    bind_unipile_account(
        &db,
        f.owner.workspace_id,
        &s_acc,
        "acc_p1_unmapped_yet",
        None,
    )
    .await;
    assert_eq!(
        deliver_signed(&db, &cfg, &stop_missing_acc, now + Duration::seconds(5))
            .await
            .body,
        json!({"ok": true, "outcome": "processed"})
    );
    let c_acc_after = f.ask("contact_context", json!({"id": c_acc["id"]})).await;
    assert_eq!(c_acc_after["contact"]["suppressed"], true);
    let plan_acc_after = f.ask("plan_get", json!({"id": plan_acc["id"]})).await;
    assert_eq!(plan_acc_after["status"], "stopped");
    assert_eq!(plan_acc_after["approval"], "invalidated");

    // 3. Subsequent replay is now permanently ignored as duplicate!
    assert_eq!(
        deliver_signed(&db, &cfg, &stop_missing_acc, now + Duration::seconds(10))
            .await
            .body,
        json!({"ok": true, "outcome": "duplicate"})
    );
    assert_eq!(
        f.ask("reply_list", json!({"contact_id": c_acc["id"]}))
            .await["replies"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // --- Subcase B: Account mapped, contact missing on first signed STOP -> add contact + plan -> replay ---
    let s_wa = f.sender("whatsapp", "+15550008888").await;
    bind_unipile_account(&db, f.owner.workspace_id, &s_wa, "acc_p1_wa", None).await;

    let stop_missing_contact = json!({
        "id": "evt_p1_missing_contact",
        "created_at": now.to_rfc3339(),
        "account_id": "acc_p1_wa",
        "account_provider": "WHATSAPP",
        "type": "message.new",
        "payload": {
            "id": "wa_p1_stop_1",
            "chat_id": "wa_chat_p1",
            "sender_id": "15550107777@s.whatsapp.net",
            "text": "STOP",
            "timestamp": now.to_rfc3339(),
            "is_sender": false
        }
    });
    // 1. Signed STOP arrives before contact/address mapping exists -> unmatched_contact.
    assert_eq!(
        deliver_signed(&db, &cfg, &stop_missing_contact, now)
            .await
            .body,
        json!({"ok": true, "outcome": "unmatched"})
    );
    // Retry while still unmapped does not emit a duplicate inbound.unmatched event.
    assert_eq!(
        deliver_signed(&db, &cfg, &stop_missing_contact, now)
            .await
            .body,
        json!({"ok": true, "outcome": "duplicate"})
    );

    // 2. Add contact + WhatsApp address + approved plan, then replay the exact same signed STOP.
    let c_wa = f.person("Kira", "kira@example.invalid").await;
    let c_wa_addr = f
        .own(
            "contact_address_set",
            json!({"contact_id": c_wa["id"], "version": c_wa["version"], "channel": "whatsapp", "address": "+15550107777"}),
        )
        .await;
    let (_, camp_wa) = f.campaign(&[&c_wa]).await;
    let plan_wa = f
        .ask(
            "plan_save",
            json!({
                "campaign_id": camp_wa["id"],
                "contact_id": c_wa["id"],
                "contact_version": c_wa_addr["version"],
                "touches": [{"channel": "whatsapp", "sender_id": s_wa["id"], "body": "Follow up", "due_at": "2031-03-04T10:00:00Z"}]
            }),
        )
        .await;
    assert_eq!(f.approve(&plan_wa).await["approval"], "approved");

    assert_eq!(
        deliver_signed(&db, &cfg, &stop_missing_contact, now + Duration::seconds(5))
            .await
            .body,
        json!({"ok": true, "outcome": "processed"})
    );
    assert_eq!(
        f.ask("contact_context", json!({"id": c_wa["id"]})).await["contact"]["suppressed"],
        true
    );
    let plan_wa_after = f.ask("plan_get", json!({"id": plan_wa["id"]})).await;
    assert_eq!(plan_wa_after["status"], "stopped");
    assert_eq!(plan_wa_after["approval"], "invalidated");

    // 3. Replaying same event ID OR a new event ID with the same message_id is now a duplicate no-op!
    assert_eq!(
        deliver_signed(
            &db,
            &cfg,
            &stop_missing_contact,
            now + Duration::seconds(10)
        )
        .await
        .body,
        json!({"ok": true, "outcome": "duplicate"})
    );
    let mut replay_new_id = stop_missing_contact.clone();
    replay_new_id["id"] = json!("evt_p1_missing_contact_replay_2");
    assert_eq!(
        deliver_signed(&db, &cfg, &replay_new_id, now + Duration::seconds(15))
            .await
            .body,
        json!({"ok": true, "outcome": "duplicate"})
    );
    assert_eq!(
        f.ask("reply_list", json!({"contact_id": c_wa["id"]})).await["replies"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // --- Subcase C: Unmatched under evt_1 -> mapped -> replayed under new evt_2 -> old evt_1 ignored ---
    let stop_c1 = json!({
        "id": "evt_p1_c1",
        "created_at": now.to_rfc3339(),
        "account_id": "acc_p1_wa",
        "account_provider": "WHATSAPP",
        "type": "message.new",
        "payload": {
            "id": "wa_p1_stop_c",
            "chat_id": "wa_chat_p1_c",
            "sender_id": "15550106666@s.whatsapp.net",
            "text": "STOP",
            "timestamp": now.to_rfc3339(),
            "is_sender": false
        }
    });
    assert_eq!(
        deliver_signed(&db, &cfg, &stop_c1, now).await.body,
        json!({"ok": true, "outcome": "unmatched"})
    );
    let c_c = f.person("Lina", "lina@example.invalid").await;
    f.own(
        "contact_address_set",
        json!({"contact_id": c_c["id"], "version": c_c["version"], "channel": "whatsapp", "address": "+15550106666"}),
    )
    .await;
    let mut stop_c2 = stop_c1.clone();
    stop_c2["id"] = json!("evt_p1_c2");
    assert_eq!(
        deliver_signed(&db, &cfg, &stop_c2, now + Duration::seconds(5))
            .await
            .body,
        json!({"ok": true, "outcome": "processed"})
    );
    // Replaying the original unmatched evt_1 after evt_2 already processed the message is a duplicate!
    assert_eq!(
        deliver_signed(&db, &cfg, &stop_c1, now + Duration::seconds(10))
            .await
            .body,
        json!({"ok": true, "outcome": "duplicate"})
    );
    assert_eq!(
        f.ask("reply_list", json!({"contact_id": c_c["id"]})).await["replies"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[sqlx::test]
async fn p2_curly_apostrophes_and_html_entities_trigger_opt_out_end_to_end(db: PgPool) {
    // Unit assertions for curly apostrophes, smart dashes, HTML entities, and negation safety.
    for body in [
        "Don\u{2019}t email me again",
        "Please don\u{2018}t contact me.",
        "I\u{2019}d like to opt\u{2011}out please.",
        "Please don\u{2019}t text this number.",
        "<p>Don&#8217;t email me again</p>",
        "<p>Don&rsquo;t contact me anymore</p>",
        "<p>Don&#39;t message me</p>",
    ] {
        assert!(
            detect_opt_out("", body, false).is_some(),
            "Expected opt-out for: {body}"
        );
    }
    assert!(
        detect_opt_out(
            "Re: Updates",
            "Please don\u{2019}t unsubscribe me, I read these every week!",
            false
        )
        .is_none()
    );

    // End-to-end signed email webhook with curly apostrophe suppresses contact and stops plan.
    create_mock_unipile_accounts(&db).await;
    let f = Fixture::new(&db).await;
    let c = f.person("Devon", "devon@example.invalid").await;
    let s = f.sender("email", "desk@example.invalid").await;
    bind_unipile_account(&db, f.owner.workspace_id, &s, "acc_curly_1", None).await;
    let (_, camp) = f.campaign(&[&c]).await;
    let plan = f
        .ask(
            "plan_save",
            json!({
                "campaign_id": camp["id"],
                "contact_id": c["id"],
                "contact_version": c["version"],
                "touches": [{"channel": "email", "sender_id": s["id"], "subject": "Hello", "body": "Touch 1", "due_at": "2031-03-04T10:00:00Z"}]
            }),
        )
        .await;
    assert_eq!(f.approve(&plan).await["approval"], "approved");

    let cfg = hmac_config();
    let now = Utc::now();
    let payload = json!({
        "email_id": "em_curly_1",
        "account_id": "acc_curly_1",
        "event": "mail_received",
        "date": now.to_rfc3339(),
        "from_attendee": {"identifier": "devon@example.invalid"},
        "to_attendees": [{"identifier": "desk@example.invalid"}],
        "role": "inbox",
        "subject": "Re: Hello",
        "body_plain": "Don\u{2019}t email me again"
    });
    assert_eq!(
        deliver_signed(&db, &cfg, &payload, now).await.body,
        json!({"ok": true, "outcome": "processed"})
    );
    assert_eq!(
        f.ask("contact_context", json!({"id": c["id"]})).await["contact"]["suppressed"],
        true
    );
    let plan_after = f.ask("plan_get", json!({"id": plan["id"]})).await;
    assert_eq!(plan_after["status"], "stopped");
    assert_eq!(plan_after["approval"], "invalidated");
    assert_eq!(
        plan_after["decisions"][0]["invalidated_reason"],
        "contact opted out"
    );
}

#[sqlx::test]
async fn p2_signed_300kb_email_reply_authenticates_truncates_and_stores_safely(db: PgPool) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    create_mock_unipile_accounts(&db).await;
    let f = Fixture::new(&db).await;
    let c = f.person("Harper", "harper@example.invalid").await;
    let s = f.sender("email", "desk@example.invalid").await;
    bind_unipile_account(&db, f.owner.workspace_id, &s, "acc_300kb", None).await;
    let (_, camp) = f.campaign(&[&c]).await;
    let plan = f
        .ask(
            "plan_save",
            json!({
                "campaign_id": camp["id"],
                "contact_id": c["id"],
                "contact_version": c["version"],
                "touches": [{"channel": "email", "sender_id": s["id"], "subject": "Proposal", "body": "Touch 1", "due_at": "2031-03-04T10:00:00Z"}]
            }),
        )
        .await;
    assert_eq!(f.approve(&plan).await["approval"], "approved");

    // Build a > 300 KB HTML email reply: 20 KB of leading <style> CSS + fresh curly-apostrophe
    // opt-out + ~290 KB of quoted HTML thread history.
    let style_block = format!("<style>{}</style>", "body{color:#111;} ".repeat(1200));
    let quoted_block = format!(
        "<blockquote>{}</blockquote>",
        "<p>Prior thread line with fictional marketing notes.</p>".repeat(5200)
    );
    let html_body = format!("{style_block}<p>Don\u{2019}t email me again</p>{quoted_block}");
    assert!(html_body.len() > 300_000, "body len = {}", html_body.len());

    let now = Utc::now();
    let payload_val = json!({
        "id": "evt_300kb_email",
        "created_at": now.to_rfc3339(),
        "account_id": "acc_300kb",
        "account_provider": "GOOGLE",
        "type": "email.new",
        "payload": {
            "id": "mail_300kb_1",
            "thread_id": "thr_300kb_1",
            "from_attendee": {"identifier": "harper@example.invalid"},
            "to_attendees": [{"identifier": "desk@example.invalid"}],
            "role": "inbox",
            "folders": ["Inbox"],
            "subject": "Re: Proposal",
            "body_plain": "",
            "body": html_body,
            "date": now.to_rfc3339()
        }
    });
    let raw_bytes = serde_json::to_vec(&payload_val).unwrap();
    assert!(raw_bytes.len() > 300_000);
    let expected_sha = hex_encode(&Sha256::digest(&raw_bytes));

    let app = router(db.clone(), hmac_config());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    async fn post_webhook(addr: std::net::SocketAddr, sig: &str, body: &[u8]) -> String {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "POST /webhooks/unipile HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nunipile-signature: {sig}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        stream.write_all(body).await.unwrap();
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).await.unwrap();
        String::from_utf8(resp).unwrap()
    }

    let sig = sign_headers(TEST_HMAC_SECRET, &raw_bytes, now)
        .get("unipile-signature")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();

    // Tampering a byte past 300 KB fails HMAC authentication with 401.
    let mut tampered = raw_bytes.clone();
    tampered[300_000] = if tampered[300_000] == b'a' {
        b'b'
    } else {
        b'a'
    };
    let bad = post_webhook(addr, &sig, &tampered).await;
    assert!(bad.starts_with("HTTP/1.1 401 "), "{bad}");

    // Valid signed 300 KB email reply is accepted over live HTTP, detects opt-out, truncates safely.
    let ok = post_webhook(addr, &sig, &raw_bytes).await;
    assert!(ok.starts_with("HTTP/1.1 200 "), "{ok}");
    assert!(ok.contains("\"outcome\":\"processed\""), "{ok}");

    // Contact suppressed and plan stopped (opt-out detected past the 20 KB <style> header!).
    assert_eq!(
        f.ask("contact_context", json!({"id": c["id"]})).await["contact"]["suppressed"],
        true
    );
    assert_eq!(
        f.ask("plan_get", json!({"id": plan["id"]})).await["status"],
        "stopped"
    );

    // Verify bounded safe storage in inbound_events (both body and raw_payload).
    let (stored_body, stored_raw): (String, Value) = sqlx::query_as(
        "SELECT body, raw_payload FROM inbound_events WHERE provider_message_id = 'mail_300kb_1'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(stored_body.len() <= MAX_BODY_CHARS_BYTES);
    let stored_raw_bytes = serde_json::to_vec(&stored_raw).unwrap();
    assert!(
        stored_raw_bytes.len() <= MAX_STORED_RAW_BYTES,
        "stored raw_payload too large: {}",
        stored_raw_bytes.len()
    );
    assert_eq!(stored_raw["_truncated"], true);
    assert_eq!(stored_raw["_original_bytes"], raw_bytes.len());
    assert_eq!(stored_raw["_raw_sha256"], expected_sha);

    // Event detail records body_truncated=true and opt_out=true.
    let evs = f
        .ask("events_since", json!({"after": 0, "limit": 100}))
        .await;
    let inbound_ev = evs["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "message.inbound")
        .unwrap();
    assert_eq!(inbound_ev["detail"]["body_truncated"], true);
    assert_eq!(inbound_ev["detail"]["opt_out"], true);

    server.abort();
}

#[sqlx::test]
async fn p2_linkedin_sender_provider_id_links_to_profile_url_via_unipile_deliveries(db: PgPool) {
    create_mock_unipile_accounts(&db).await;
    create_mock_unipile_deliveries(&db).await;

    let f = Fixture::new(&db).await;
    let other_ws = Fixture::new(&db).await;

    let priya = f.person("Priya", "priya@juniper.example").await;
    let noor = f.person("Noor", "noor@tern.example").await;
    let other_c = other_ws
        .person("Foreign Priya", "priya@juniper.example")
        .await;

    // Contacts are saved with LinkedIn PROFILE URLs (not opaque Unipile URNs!).
    let priya_li = f
        .own(
            "contact_address_set",
            json!({"contact_id": priya["id"], "version": priya["version"], "channel": "linkedin", "address": "https://www.linkedin.com/in/priya-shah/"}),
        )
        .await;
    let noor_li = f
        .own(
            "contact_address_set",
            json!({"contact_id": noor["id"], "version": noor["version"], "channel": "linkedin", "address": "https://www.linkedin.com/in/noor-harris/"}),
        )
        .await;
    other_ws
        .own(
            "contact_address_set",
            json!({"contact_id": other_c["id"], "version": other_c["version"], "channel": "linkedin", "address": "https://www.linkedin.com/in/priya-shah/"}),
        )
        .await;

    let li_sender1 = f.sender("linkedin", "desk-li-1").await;
    let li_sender2 = f.sender("linkedin", "desk-li-2").await;
    let other_li = other_ws.sender("linkedin", "other-li").await;

    bind_unipile_account(&db, f.owner.workspace_id, &li_sender1, "acc_li_676_1", None).await;
    bind_unipile_account(&db, f.owner.workspace_id, &li_sender2, "acc_li_676_2", None).await;
    bind_unipile_account(
        &db,
        other_ws.owner.workspace_id,
        &other_li,
        "acc_li_other_ws",
        None,
    )
    .await;

    let (_, camp) = f.campaign(&[&priya, &noor]).await;
    let plan_priya = f
        .ask(
            "plan_save",
            json!({
                "campaign_id": camp["id"],
                "contact_id": priya["id"],
                "contact_version": priya_li["version"],
                "touches": [
                    {"channel": "linkedin", "sender_id": li_sender1["id"], "body": "Hi Priya", "due_at": "2031-03-04T10:00:00Z"},
                    {"channel": "linkedin", "sender_id": li_sender1["id"], "body": "Follow up Priya", "due_at": "2031-03-07T10:00:00Z"}
                ]
            }),
        )
        .await;
    let plan_noor = f
        .ask(
            "plan_save",
            json!({
                "campaign_id": camp["id"],
                "contact_id": noor["id"],
                "contact_version": noor_li["version"],
                "touches": [
                    {"channel": "linkedin", "sender_id": li_sender1["id"], "body": "Hi Noor", "due_at": "2031-03-04T10:00:00Z"}
                ]
            }),
        )
        .await;
    assert_eq!(f.approve(&plan_priya).await["approval"], "approved");
    assert_eq!(f.approve(&plan_noor).await["approval"], "approved");

    let priya_action_id = record_delivery(&db, &plan_priya, &plan_priya["touches"][0]).await;
    let li_sender1_id: Uuid = li_sender1["id"].as_str().unwrap().parse().unwrap();

    // Seed integration `unipile_deliveries` rows scoped to (workspace, li_sender1, acc_li_676_1):
    // 1. Priya: linked with action_id + profile URL recipient + opaque recipient_provider_id + chat_id.
    sqlx::query(
        "INSERT INTO unipile_deliveries(workspace_id, correlation_id, sender_id, provider_account_id, action_id, channel, operation, recipient, recipient_provider_id, body_sha256, status, provider_message_id, provider_chat_id) \
         VALUES($1, 'corr_priya_1', $2, 'acc_li_676_1', $3, 'linkedin', 'linkedin_message', 'https://www.linkedin.com/in/priya-shah/', 'ACoAAPriyaURN999', $4, 'sent', 'pm_out_1', 'chat_li_priya_1')",
    )
    .bind(f.owner.workspace_id)
    .bind(li_sender1_id)
    .bind(priya_action_id)
    .bind(Sha256::digest(b"Hi Priya").to_vec())
    .execute(&db)
    .await
    .unwrap();

    // 2. Noor: action_id IS NULL, resolved strictly by recipient profile URL (without trailing slash) -> contact_addresses!
    sqlx::query(
        "INSERT INTO unipile_deliveries(workspace_id, correlation_id, sender_id, provider_account_id, action_id, channel, operation, recipient, recipient_provider_id, body_sha256, status, provider_message_id, provider_chat_id) \
         VALUES($1, 'corr_noor_1', $2, 'acc_li_676_1', NULL, 'linkedin', 'linkedin_message', 'https://www.linkedin.com/in/noor-harris', 'ACoAANoorURN888', $3, 'sent', 'pm_out_2', 'chat_li_noor_1')",
    )
    .bind(f.owner.workspace_id)
    .bind(li_sender1_id)
    .bind(Sha256::digest(b"Hi Noor").to_vec())
    .execute(&db)
    .await
    .unwrap();

    let cfg = hmac_config();
    let now = Utc::now();

    // 1. Direction check still enforced: outbound echo on chat_li_priya_1 does NOT stop Priya's plan!
    let echo = json!({
        "account_id": "acc_li_676_1",
        "account_type": "LINKEDIN",
        "account_info": {"type": "LINKEDIN", "user_id": "ACoAADeskURN111"},
        "event": "message_received",
        "chat_id": "chat_li_priya_1",
        "message_id": "li_echo_676",
        "timestamp": now.to_rfc3339(),
        "sender": {"attendee_provider_id": "ACoAADeskURN111"},
        "message": "STOP"
    });
    assert_eq!(
        deliver_signed(&db, &cfg, &echo, now).await.body["outcome"],
        "ignored"
    );

    // 2. Direction check still enforced: unknown direction (no account_info.user_id, no is_sender) fails closed!
    let unknown_dir = json!({
        "account_id": "acc_li_676_1",
        "account_type": "LINKEDIN",
        "event": "message_received",
        "chat_id": "chat_li_priya_1",
        "message_id": "li_unk_dir_676",
        "timestamp": now.to_rfc3339(),
        "sender": {"attendee_provider_id": "ACoAAPriyaURN999"},
        "message": "Direction missing"
    });
    assert_eq!(
        deliver_signed(&db, &cfg, &unknown_dir, now).await.body["outcome"],
        "unmatched"
    );
    assert_eq!(
        f.ask("plan_get", json!({"id": plan_priya["id"]})).await["status"],
        "active"
    );

    // 3. Different sender/account in SAME workspace AND another workspace CANNOT borrow li_sender1's delivery data!
    for (acc_id, msg_id) in [
        ("acc_li_676_2", "li_other_sender"),
        ("acc_li_other_ws", "li_other_ws"),
    ] {
        let isolated = json!({
            "account_id": acc_id,
            "account_type": "LINKEDIN",
            "account_info": {"type": "LINKEDIN", "user_id": "ACoAAOtherDesk"},
            "event": "message_received",
            "chat_id": "chat_li_priya_1",
            "message_id": msg_id,
            "timestamp": now.to_rfc3339(),
            "sender": {"attendee_provider_id": "ACoAAPriyaURN999"},
            "message": "Must not borrow another account's delivery mapping"
        });
        assert_eq!(
            deliver_signed(&db, &cfg, &isolated, now).await.body["outcome"],
            "unmatched",
            "{acc_id}"
        );
    }
    assert_eq!(
        f.ask("plan_get", json!({"id": plan_priya["id"]})).await["status"],
        "active"
    );

    // 4. Genuine LinkedIn reply from Priya (opaque URN only!) on acc_li_676_1 links to Priya's
    //    contact saved by profile URL, correlates priya_action_id, and stops Priya's plan once!
    let priya_reply = json!({
        "account_id": "acc_li_676_1",
        "account_type": "LINKEDIN",
        "account_info": {"type": "LINKEDIN", "user_id": "ACoAADeskURN111"},
        "event": "message_received",
        "chat_id": "chat_li_priya_1",
        "message_id": "li_priya_reply_1",
        "timestamp": now.to_rfc3339(),
        "sender": {
            "attendee_id": "att_priya_opaque",
            "attendee_name": "Priya Shah",
            "attendee_provider_id": "ACoAAPriyaURN999"
        },
        "message": "Thanks for the LinkedIn note, happy to chat Tuesday!"
    });
    assert_eq!(
        deliver_signed(&db, &cfg, &priya_reply, now).await.body,
        json!({"ok": true, "outcome": "processed"})
    );
    assert_eq!(
        f.ask("plan_get", json!({"id": plan_priya["id"]})).await["status"],
        "stopped"
    );
    let priya_replies = f
        .ask("reply_list", json!({"contact_id": priya["id"]}))
        .await;
    assert_eq!(priya_replies["replies"].as_array().unwrap().len(), 1);
    assert_eq!(priya_replies["replies"][0]["channel"], "linkedin");
    let correlated_action: Option<Uuid> = sqlx::query_scalar(
        "SELECT related_action_id FROM inbound_events WHERE provider_message_id = 'li_priya_reply_1'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(correlated_action, Some(priya_action_id));

    // 5. Genuine LinkedIn reply from Noor (delivery row had action_id=NULL, URL without trailing slash)
    //    links to Noor's contact saved by profile URL and stops Noor's plan!
    let noor_reply = json!({
        "id": "evt_noor_li_v2",
        "account_id": "acc_li_676_1",
        "account_provider": "LINKEDIN",
        "type": "message.new",
        "payload": {
            "id": "li_noor_reply_1",
            "chat_id": "chat_li_noor_new_thread",
            "sender_id": "ACoAANoorURN888",
            "text": "Sure, let's connect next month.",
            "timestamp": now.to_rfc3339(),
            "is_sender": false
        }
    });
    assert_eq!(
        deliver_signed(&db, &cfg, &noor_reply, now).await.body,
        json!({"ok": true, "outcome": "processed"})
    );
    assert_eq!(
        f.ask("plan_get", json!({"id": plan_noor["id"]})).await["status"],
        "stopped"
    );
    assert_eq!(
        f.ask("reply_list", json!({"contact_id": noor["id"]})).await["replies"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[sqlx::test]
async fn automatic_background_reconciliation_processes_pending_stop_without_replay_and_isolates_tenants(
    db: PgPool,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    create_mock_unipile_accounts(&db).await;
    let a = Fixture::new(&db).await;
    let b = Fixture::new(&db).await;

    let ca = a.person("Tessa A", "shared-stop@example.invalid").await;
    let cb = b.person("Tessa B", "shared-stop@example.invalid").await;
    let sa = a.sender("email", "desk-a@example.invalid").await;
    let sb_mapped = b.sender("email", "desk-b@example.invalid").await;

    // Bind only an unrelated account in Workspace B initially; acc_a_late and acc_b_late are unmapped.
    bind_unipile_account(&db, b.owner.workspace_id, &sb_mapped, "acc_b_other", None).await;

    let (_, camp_a) = a.campaign(&[&ca]).await;
    let (_, camp_b) = b.campaign(&[&cb]).await;
    let pa = a
        .ask(
            "plan_save",
            json!({
                "campaign_id": camp_a["id"],
                "contact_id": ca["id"],
                "contact_version": ca["version"],
                "touches": [{"channel": "email", "sender_id": sa["id"], "subject": "Hi", "body": "Follow up", "due_at": "2031-03-04T10:00:00Z"}]
            }),
        )
        .await;
    let pb = b
        .ask(
            "plan_save",
            json!({
                "campaign_id": camp_b["id"],
                "contact_id": cb["id"],
                "contact_version": cb["version"],
                "touches": [{"channel": "email", "sender_id": sb_mapped["id"], "subject": "Hi", "body": "Follow up", "due_at": "2031-03-04T10:00:00Z"}]
            }),
        )
        .await;
    assert_eq!(a.approve(&pa).await["approval"], "approved");
    assert_eq!(b.approve(&pb).await["approval"], "approved");

    // Start live inbound router with automatic background reconciliation enabled (50 ms interval).
    let cfg = InboundConfig {
        enabled: true,
        webhook_secret: Some(TEST_HMAC_SECRET.into()),
        auth_token: None,
        max_skew_secs: 300,
        reconcile_interval_ms: 50,
    };
    let app = router(db.clone(), cfg.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    async fn post_signed(addr: std::net::SocketAddr, body: &[u8], now: DateTime<Utc>) -> String {
        let sig = sign_headers(TEST_HMAC_SECRET, body, now)
            .get("unipile-signature")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "POST /webhooks/unipile HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nunipile-signature: {sig}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        stream.write_all(body).await.unwrap();
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).await.unwrap();
        String::from_utf8(resp).unwrap()
    }

    let now = Utc::now();
    let stop_a = serde_json::to_vec(&json!({
        "id": "evt_bg_stop_a",
        "created_at": now.to_rfc3339(),
        "account_id": "acc_a_late",
        "account_provider": "GOOGLE",
        "type": "email.new",
        "payload": {
            "id": "mail_bg_stop_a",
            "thread_id": "thr_bg_stop_a",
            "from_attendee": {"identifier": "shared-stop@example.invalid"},
            "to_attendees": [{"identifier": "desk-a@example.invalid"}],
            "role": "inbox",
            "subject": "Re: Hi",
            "body_plain": "STOP",
            "date": now.to_rfc3339()
        }
    }))
    .unwrap();
    let stop_b_unmapped = serde_json::to_vec(&json!({
        "id": "evt_bg_stop_b_unmapped",
        "created_at": now.to_rfc3339(),
        "account_id": "acc_b_still_unmapped",
        "account_provider": "GOOGLE",
        "type": "email.new",
        "payload": {
            "id": "mail_bg_stop_b",
            "thread_id": "thr_bg_stop_b",
            "from_attendee": {"identifier": "shared-stop@example.invalid"},
            "to_attendees": [{"identifier": "desk-b@example.invalid"}],
            "role": "inbox",
            "subject": "Re: Hi",
            "body_plain": "STOP",
            "date": now.to_rfc3339()
        }
    }))
    .unwrap();

    // 1. Both signed STOPs arrive while accounts are unmapped -> stored as unmatched_account.
    assert!(
        post_signed(addr, &stop_a, now)
            .await
            .contains("\"outcome\":\"unmatched\"")
    );
    assert!(
        post_signed(addr, &stop_b_unmapped, now)
            .await
            .contains("\"outcome\":\"unmatched\"")
    );

    // 2. Map ONLY acc_a_late to Workspace A — NO webhook replay and NO manual reconcile call!
    bind_unipile_account(&db, a.owner.workspace_id, &sa, "acc_a_late", None).await;

    // 3. Background reconciler automatically suppresses Contact A and stops Plan A.
    let mut reconciled = false;
    for _ in 0..40 {
        let ctx = a.ask("contact_context", json!({"id": ca["id"]})).await;
        if ctx["contact"]["suppressed"] == true {
            reconciled = true;
            break;
        }
        tokio::time::sleep(StdDuration::from_millis(50)).await;
    }
    assert!(
        reconciled,
        "Background reconciler did not automatically process pending STOP after account mapping"
    );

    let pa_after = a.ask("plan_get", json!({"id": pa["id"]})).await;
    assert_eq!(pa_after["status"], "stopped");
    assert_eq!(pa_after["approval"], "invalidated");
    let guard_active: bool = sqlx::query_scalar(
        "SELECT active FROM dispatch_guards WHERE workspace_id = $1 AND contact_id = $2 AND reason = 'opt_out'",
    )
    .bind(a.owner.workspace_id)
    .bind(ca["id"].as_str().unwrap().parse::<Uuid>().unwrap())
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(guard_active);

    // 4. Subsequent manual replay of stop_a is ignored as duplicate (exactly-once processing!).
    assert!(
        post_signed(addr, &stop_a, Utc::now())
            .await
            .contains("\"outcome\":\"duplicate\"")
    );
    assert_eq!(
        a.ask("reply_list", json!({"contact_id": ca["id"]})).await["replies"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // 5. Workspace B has ZERO cross-tenant leakage; acc_b_still_unmapped stays unmatched_account.
    let pb_after = b.ask("plan_get", json!({"id": pb["id"]})).await;
    assert_eq!(pb_after["status"], "active");
    assert_eq!(pb_after["approval"], "approved");
    let cb_after = b.ask("contact_context", json!({"id": cb["id"]})).await;
    assert_eq!(cb_after["contact"]["suppressed"], false);
    let b_overview = crm::overview(&db, &b.owner).await.unwrap();
    let b_overview_str = b_overview.to_string();
    assert!(!b_overview_str.contains("acc_a_late"));
    assert!(!b_overview_str.contains("acc_b_still_unmapped"));
    let still_unmapped: String = sqlx::query_scalar(
        "SELECT association_status FROM inbound_events WHERE provider_account_id = 'acc_b_still_unmapped'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(still_unmapped, "unmatched_account");

    server.abort();
    // Wait briefly for AbortOnDrop to release the background reconciler before sqlx drops the DB.
    tokio::time::sleep(StdDuration::from_millis(25)).await;
}

#[sqlx::test]
async fn reconcile_pending_account_surfaces_workspace_owner_alert_when_contact_missing_and_flushes_on_next_event(
    db: PgPool,
) {
    create_mock_unipile_accounts(&db).await;
    let a = Fixture::new(&db).await;
    let b = Fixture::new(&db).await;

    let sa = a.sender("email", "desk-alert@example.invalid").await;
    let cfg = hmac_config();
    let now = Utc::now();

    // Before account mapping, receive an opt-out from an unmapped contact + an outbound echo.
    let stop_unmapped_contact = json!({
        "id": "evt_alert_stop_1",
        "created_at": now.to_rfc3339(),
        "account_id": "acc_alert_1",
        "account_provider": "GOOGLE",
        "type": "email.new",
        "payload": {
            "id": "mail_alert_stop_1",
            "thread_id": "thr_alert_1",
            "from_attendee": {"identifier": "unknown-stop@example.invalid"},
            "to_attendees": [{"identifier": "desk-alert@example.invalid"}],
            "role": "inbox",
            "subject": "Re: Intro",
            "body_plain": "STOP",
            "date": now.to_rfc3339()
        }
    });
    let echo_before_bind = json!({
        "id": "evt_alert_echo_1",
        "created_at": (now + Duration::seconds(1)).to_rfc3339(),
        "account_id": "acc_alert_1",
        "account_provider": "GOOGLE",
        "type": "email.new",
        "payload": {
            "id": "mail_alert_echo_1",
            "from_attendee": {"identifier": "desk-alert@example.invalid"},
            "to_attendees": [{"identifier": "someone@example.invalid"}],
            "role": "sent",
            "subject": "Intro",
            "body_plain": "Sent before bind",
            "date": (now + Duration::seconds(1)).to_rfc3339()
        }
    });
    assert_eq!(
        deliver_signed(&db, &cfg, &stop_unmapped_contact, now)
            .await
            .body["outcome"],
        "unmatched"
    );
    assert_eq!(
        deliver_signed(&db, &cfg, &echo_before_bind, now).await.body["outcome"],
        "unmatched"
    );

    // Map acc_alert_1 to Workspace A.
    bind_unipile_account(&db, a.owner.workspace_id, &sa, "acc_alert_1", None).await;

    // Cross-tenant hook call from Workspace B MUST reconcile nothing!
    let wrong_ws = reconcile_pending_account(&db, b.owner.workspace_id, "acc_alert_1")
        .await
        .unwrap();
    assert_eq!(wrong_ws, ReconcileSummary::default());

    // Workspace A hook reconciles both pending events: echo -> ignored, unmapped STOP -> owner alert!
    let summary = reconcile_pending_account(&db, a.owner.workspace_id, "acc_alert_1")
        .await
        .unwrap();
    assert_eq!(
        summary,
        ReconcileSummary {
            processed: 0,
            unmatched: 1,
            ignored: 1,
            duplicate: 0,
        }
    );

    // Owner overview AND agent events_since in Workspace A immediately surface the opt-out alert!
    let a_overview = crm::overview(&db, &a.owner).await.unwrap();
    let alerts: Vec<_> = a_overview["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "inbound.unmatched")
        .collect();
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0]["detail"]["reason"], "unmatched_contact");
    assert_eq!(alerts[0]["detail"]["opt_out"], true);
    assert_eq!(alerts[0]["detail"]["opt_out_reason"], "keyword:stop");
    assert_eq!(
        alerts[0]["detail"]["sender"],
        "unknown-stop@example.invalid"
    );

    // Workspace B sees ZERO alerts (no cross-tenant leakage).
    let b_overview = crm::overview(&db, &b.owner).await.unwrap();
    assert!(
        b_overview["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["kind"] != "inbound.unmatched")
    );

    // Re-running reconcile_pending_accounts is a clean no-op (no duplicate alert spam).
    assert_eq!(
        reconcile_pending_accounts(&db).await.unwrap(),
        ReconcileSummary::default()
    );

    // --- Opportunistic pre-flush when another webhook arrives on a newly mapped account ---
    let c_flush = a.person("Quinn", "quinn@example.invalid").await;
    let s_flush = a.sender("email", "desk-flush@example.invalid").await;
    let (_, camp_f) = a.campaign(&[&c_flush]).await;
    let plan_f = a
        .ask(
            "plan_save",
            json!({
                "campaign_id": camp_f["id"],
                "contact_id": c_flush["id"],
                "contact_version": c_flush["version"],
                "touches": [{"channel": "email", "sender_id": s_flush["id"], "subject": "Hi", "body": "Touch 1", "due_at": "2031-03-04T10:00:00Z"}]
            }),
        )
        .await;
    assert_eq!(a.approve(&plan_f).await["approval"], "approved");

    let pending_stop = json!({
        "id": "evt_flush_stop",
        "created_at": now.to_rfc3339(),
        "account_id": "acc_flush_1",
        "account_provider": "GOOGLE",
        "type": "email.new",
        "payload": {
            "id": "mail_flush_stop",
            "thread_id": "thr_flush_1",
            "from_attendee": {"identifier": "quinn@example.invalid"},
            "to_attendees": [{"identifier": "desk-flush@example.invalid"}],
            "role": "inbox",
            "subject": "Re: Hi",
            "body_plain": "STOP",
            "date": now.to_rfc3339()
        }
    });
    assert_eq!(
        deliver_signed(&db, &cfg, &pending_stop, now).await.body["outcome"],
        "unmatched"
    );

    // Map acc_flush_1, then receive an unrelated tracking event (mail_opened) — NO replay of STOP!
    bind_unipile_account(&db, a.owner.workspace_id, &s_flush, "acc_flush_1", None).await;
    let unrelated = json!({
        "id": "evt_flush_other",
        "account_id": "acc_flush_1",
        "account_provider": "GOOGLE",
        "type": "email.opened",
        "payload": {"id": "mail_other_1"}
    });
    assert_eq!(
        deliver_signed(&db, &cfg, &unrelated, now + Duration::seconds(5))
            .await
            .body["outcome"],
        "ignored"
    );

    // The earlier pending STOP for Quinn was automatically flushed!
    assert_eq!(
        a.ask("contact_context", json!({"id": c_flush["id"]})).await["contact"]["suppressed"],
        true
    );
    assert_eq!(
        a.ask("plan_get", json!({"id": plan_f["id"]})).await["status"],
        "stopped"
    );
}

#[sqlx::test]
async fn duplicate_event_ids_for_same_message_before_mapping_are_terminalized_without_starvation(
    db: PgPool,
) {
    create_mock_unipile_accounts(&db).await;
    let f = Fixture::new(&db).await;
    let c1 = f.person("Mina", "mina@example.invalid").await;
    let c2 = f.person("Owen", "owen@example.invalid").await;
    let s = f.sender("email", "desk-dedup@example.invalid").await;

    let (_, camp) = f.campaign(&[&c1, &c2]).await;
    let p1 = f
        .ask(
            "plan_save",
            json!({
                "campaign_id": camp["id"],
                "contact_id": c1["id"],
                "contact_version": c1["version"],
                "touches": [{"channel": "email", "sender_id": s["id"], "subject": "Hi", "body": "Touch 1", "due_at": "2031-03-04T10:00:00Z"}]
            }),
        )
        .await;
    let p2 = f
        .ask(
            "plan_save",
            json!({
                "campaign_id": camp["id"],
                "contact_id": c2["id"],
                "contact_version": c2["version"],
                "touches": [{"channel": "email", "sender_id": s["id"], "subject": "Hi", "body": "Touch 2", "due_at": "2031-03-04T10:00:00Z"}]
            }),
        )
        .await;
    assert_eq!(f.approve(&p1).await["approval"], "approved");
    assert_eq!(f.approve(&p2).await["approval"], "approved");

    let cfg = hmac_config();
    let now = Utc::now();

    // Two signed events with DISTINCT event IDs but the SAME provider_message_id arrive before mapping,
    // followed by a later STOP for a second contact.
    let dup_evt_1 = json!({
        "id": "evt_pre_map_dup_1",
        "created_at": now.to_rfc3339(),
        "account_id": "acc_pre_map_dup",
        "account_provider": "GOOGLE",
        "type": "email.new",
        "payload": {
            "id": "mail_same_msg_id",
            "thread_id": "thr_pre_map_1",
            "from_attendee": {"identifier": "mina@example.invalid"},
            "to_attendees": [{"identifier": "desk-dedup@example.invalid"}],
            "role": "inbox",
            "subject": "Re: Hi",
            "body_plain": "Let's talk next week",
            "date": now.to_rfc3339()
        }
    });
    let mut dup_evt_2 = dup_evt_1.clone();
    dup_evt_2["id"] = json!("evt_pre_map_dup_2");

    let later_stop = json!({
        "id": "evt_pre_map_later_stop",
        "created_at": (now + Duration::seconds(5)).to_rfc3339(),
        "account_id": "acc_pre_map_dup",
        "account_provider": "GOOGLE",
        "type": "email.new",
        "payload": {
            "id": "mail_later_stop",
            "thread_id": "thr_pre_map_2",
            "from_attendee": {"identifier": "owen@example.invalid"},
            "to_attendees": [{"identifier": "desk-dedup@example.invalid"}],
            "role": "inbox",
            "subject": "Re: Hi",
            "body_plain": "STOP",
            "date": (now + Duration::seconds(5)).to_rfc3339()
        }
    });

    for payload in [&dup_evt_1, &dup_evt_2, &later_stop] {
        assert_eq!(
            deliver_signed(&db, &cfg, payload, now).await.body,
            json!({"ok": true, "outcome": "unmatched"})
        );
    }

    // Bind the account and run reconciliation pass 1.
    bind_unipile_account(&db, f.owner.workspace_id, &s, "acc_pre_map_dup", None).await;
    let first_pass = reconcile_pending_accounts(&db).await.unwrap();
    assert_eq!(
        first_pass,
        ReconcileSummary {
            processed: 2,
            unmatched: 0,
            ignored: 0,
            duplicate: 1,
        }
    );

    // Zero rows remain in `unmatched_account`; duplicate row was terminalized to `ignored_event`.
    let remaining_unmatched: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM inbound_events WHERE association_status = 'unmatched_account'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(remaining_unmatched, 0);

    let dup_status: String = sqlx::query_scalar(
        "SELECT association_status FROM inbound_events WHERE dedup_key = 'evt:evt_pre_map_dup_2'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(dup_status, "ignored_event");

    // Second reconciliation pass does ZERO work!
    let second_pass = reconcile_pending_accounts(&db).await.unwrap();
    assert_eq!(second_pass, ReconcileSummary::default());

    // First contact got exactly one reply and plan stopped; second contact's STOP was not starved!
    assert_eq!(
        f.ask("reply_list", json!({"contact_id": c1["id"]})).await["replies"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        f.ask("plan_get", json!({"id": p1["id"]})).await["status"],
        "stopped"
    );
    assert_eq!(
        f.ask("contact_context", json!({"id": c2["id"]})).await["contact"]["suppressed"],
        true
    );
    assert_eq!(
        f.ask("plan_get", json!({"id": p2["id"]})).await["status"],
        "stopped"
    );
}

#[sqlx::test]
async fn v2_replay_scrubs_unrelated_mail_and_accepts_late_opt_out(db: PgPool) {
    let f = Fixture::new(&db).await;
    let sender = f.sender("email", "desk@example.invalid").await;
    let person = f.person("Sora", "sora@example.invalid").await;
    let now = Utc::now();
    let event = |id: &str, from: &str, body: &str| {
        let raw = json!({"id":id,"created_at":now.to_rfc3339(),"account_id":"late-account","account_provider":"GOOGLE",
            "type":"email.new","payload":{"id":id,"thread_id":id,"from_attendee":{"identifier":from},
            "to_attendees":[{"identifier":"desk@example.invalid"}],"role":"inbox","subject":"Re: Hi",
            "body_plain":body,"date":now.to_rfc3339()}});
        parse_unipile_event(&serde_json::to_vec(&raw).unwrap(), now).unwrap()
    };
    let unrelated = || event("other", "unknown@example.invalid", "unrelated mail");
    assert_eq!(
        process_event(&db, unrelated()).await.unwrap(),
        IngestOutcome::Unmatched
    );
    bind_unipile_account(
        &db,
        f.owner.workspace_id,
        &sender,
        "late-account",
        Some(now),
    )
    .await;
    let s: Uuid = sender["id"].as_str().unwrap().parse().unwrap();
    sqlx::query("INSERT INTO unipile_deliveries(workspace_id,correlation_id,sender_id,provider_account_id,channel,operation,recipient,body_sha256,status,provider_message_id)
         VALUES($1,'test',$2,'late-account','email','email_send','sora@example.invalid',$3,'sent','test-id')")
        .bind(f.owner.workspace_id).bind(s).bind(vec![0u8;32]).execute(&db).await.unwrap();
    let policy = crate::live::LivePolicy::parse(Some("1"), None, None).unwrap();
    crate::live::with_test_policy(policy,async {
        assert!(!crate::live::enabled());
        assert_eq!(process_event(&db,unrelated()).await.unwrap(), IngestOutcome::Ignored);
        let clean:bool=sqlx::query_scalar("SELECT raw_payload='{}' AND subject='' AND body='' AND sender_identifier='' AND association_status='ignored_event' AND crm_event_id IS NULL FROM inbound_events").fetch_one(&db).await.unwrap();
        assert!(clean);
        assert_eq!(process_event(&db,event("reply","sora@example.invalid","STOP")).await.unwrap(), IngestOutcome::Processed);
        let suppressed:bool=sqlx::query_scalar("SELECT suppressed FROM contacts WHERE id=$1::text::uuid").bind(person["id"].as_str().unwrap()).fetch_one(&db).await.unwrap();
        assert!(suppressed);
    }).await;
}
