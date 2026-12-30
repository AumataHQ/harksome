//! Fixture tests for newsletter one-click unsubscribe (`GET`/`POST /unsubscribe/{token}`)
//! and Svix-signed Resend feedback (`POST /webhooks/resend`).
//!
//! All addresses, secrets, IDs, and message payloads are strictly fictional.

use super::*;
use crate::crm;
use reqwest::header::{HeaderName, HeaderValue as ReqHeaderValue};

const TEST_WEBHOOK_SECRET: &str = "whsec_n0wqjht9A2X0qcHoLWswdKXhydL4tAdj";
const TEST_WEBHOOK_SECRET_ALT: &str = "whsec_PI8abpLUC3XhWow/YLkk134qQci1A59tSnwukfCzhlQ=";
const TEST_WEBHOOK_SECRET_16: &str = "whsec_iz5xxKkvBtXoGkybIH9j0g==";
const TEST_RESEND_FROM_BARE: &str = "newsletter@example.invalid";
const TEST_RESEND_FROM_DISPLAY: &str = "Comet Dispatch <newsletter@example.invalid>";

fn compute_svix_v1_sig(secret: &str, svix_id: &str, timestamp: i64, raw_body: &[u8]) -> String {
    let key = parse_webhook_secret(secret).expect("valid test webhook secret");
    let mut mac = HmacSha256::new_from_slice(&key).unwrap();
    mac.update(svix_id.as_bytes());
    mac.update(b".");
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(raw_body);
    let digest: [u8; 32] = mac.finalize().into_bytes().into();
    format!("v1,{}", STANDARD.encode(digest))
}

struct TestServer {
    base_url: String,
    client: reqwest::Client,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl TestServer {
    async fn start(app: Router) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        Self {
            base_url: format!("http://{addr}"),
            client,
            handle,
        }
    }

    async fn get(&self, path: &str) -> reqwest::Response {
        self.client
            .get(format!("{}{path}", self.base_url))
            .send()
            .await
            .unwrap()
    }

    async fn post_unsub(&self, path: &str, body: &str) -> reqwest::Response {
        self.client
            .post(format!("{}{path}", self.base_url))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body.to_owned())
            .send()
            .await
            .unwrap()
    }

    async fn post_resend_signed(
        &self,
        secret: &str,
        svix_id: &str,
        timestamp: i64,
        payload: &Value,
    ) -> reqwest::Response {
        self.post_resend_path_signed(RESEND_WEBHOOK_PATH, secret, svix_id, timestamp, payload)
            .await
    }

    async fn post_resend_path_signed(
        &self,
        path: &str,
        secret: &str,
        svix_id: &str,
        timestamp: i64,
        payload: &Value,
    ) -> reqwest::Response {
        let raw_body = serde_json::to_vec(payload).unwrap();
        let sig = compute_svix_v1_sig(secret, svix_id, timestamp, &raw_body);
        self.post_resend_path_raw(
            path,
            Some(svix_id),
            Some(&timestamp.to_string()),
            Some(&sig),
            raw_body,
        )
        .await
    }

    async fn post_resend(&self, svix_id: &str, payload: &Value) -> reqwest::Response {
        self.post_resend_signed(
            TEST_WEBHOOK_SECRET,
            svix_id,
            Utc::now().timestamp(),
            payload,
        )
        .await
    }

    async fn post_resend_raw(
        &self,
        svix_id: Option<&str>,
        svix_timestamp: Option<&str>,
        svix_signature: Option<&str>,
        raw_body: Vec<u8>,
    ) -> reqwest::Response {
        self.post_resend_path_raw(
            RESEND_WEBHOOK_PATH,
            svix_id,
            svix_timestamp,
            svix_signature,
            raw_body,
        )
        .await
    }

    async fn post_resend_path_raw(
        &self,
        path: &str,
        svix_id: Option<&str>,
        svix_timestamp: Option<&str>,
        svix_signature: Option<&str>,
        raw_body: Vec<u8>,
    ) -> reqwest::Response {
        let mut req = self
            .client
            .post(format!("{}{path}", self.base_url))
            .header("content-type", "application/json")
            .body(raw_body);
        if let Some(id) = svix_id {
            req = req.header("svix-id", id);
        }
        if let Some(ts) = svix_timestamp {
            req = req.header("svix-timestamp", ts);
        }
        if let Some(sig) = svix_signature {
            req = req.header("svix-signature", sig);
        }
        req.send().await.unwrap()
    }
}

struct Fixture {
    db: PgPool,
    workspace_id: Uuid,
    owner: Actor,
    agent: Actor,
}

impl Fixture {
    async fn new(db: &PgPool, name: &str) -> Self {
        let workspace_id: Uuid =
            sqlx::query_scalar("INSERT INTO workspaces(name) VALUES($1) RETURNING id")
                .bind(name)
                .fetch_one(db)
                .await
                .unwrap();
        let owner = make_actor(db, workspace_id, "Owner", true, false, "deny").await;
        let agent = make_actor(db, workspace_id, "Publisher", false, true, "review").await;
        Self {
            db: db.clone(),
            workspace_id,
            owner,
            agent,
        }
    }

    fn full_config(&self) -> ResendEventsConfig {
        ResendEventsConfig::parse(
            Some(TEST_WEBHOOK_SECRET),
            Some(TEST_RESEND_FROM_BARE),
            Some(&self.workspace_id.to_string()),
        )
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

    async fn person(&self, name: &str, email: &str) -> Value {
        self.ask("contact_create", json!({"name": name, "email": email}))
            .await
    }

    async fn subscribe(&self, contact_id: Uuid, topic: &str) {
        self.own(
            "subscription_set",
            json!({
                "contact_id": contact_id,
                "topic": topic,
                "subscribed": true,
                "evidence": "Fictional web signup",
            }),
        )
        .await;
    }

    async fn create_edition(&self, topic: &str, subject: &str) -> Uuid {
        sqlx::query_scalar(
            "WITH sim AS (INSERT INTO editions(workspace_id, actor_id, topic, subject, body)
             VALUES($1, $2, $3, $4, 'Fictional newsletter issue body.') RETURNING *)
             INSERT INTO broadcast_editions(workspace_id, id, actor_id, topic, subject, body_text, scheduled_at, max_recipients, recipient_count, content_sha256, status,authorized_by,authorized_at,authorized_content_sha256)
             SELECT workspace_id,id,actor_id,topic,subject,body,now(),100,1,repeat('a',64),'completed',$5,now(),repeat('a',64) FROM sim RETURNING id",
        )
        .bind(self.workspace_id)
        .bind(self.agent.id)
        .bind(topic)
        .bind(subject)
        .bind(self.owner.id)
        .fetch_one(&self.db)
        .await
        .unwrap()
    }

    async fn insert_delivery(
        &self,
        contact_id: Uuid,
        edition_id: Uuid,
        recipient: &str,
        topic: &str,
        status: &str,
        provider_message_id: Option<&str>,
    ) -> (Uuid, Uuid) {
        let delivery_id = Uuid::new_v4();
        let unsub_token = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO broadcast_deliveries( \
                workspace_id, id, contact_id, edition_id, recipient, topic, status, \
                provider_message_id, unsub_token, opened_at, clicked_at, contact_version, subscription_updated_at \
             ) VALUES($1, $2, $3, $4, $5, $6, $7, $8, $9, NULL, NULL, 1, now())",
        )
        .bind(self.workspace_id)
        .bind(delivery_id)
        .bind(contact_id)
        .bind(edition_id)
        .bind(recipient)
        .bind(topic)
        .bind(status)
        .bind(provider_message_id)
        .bind(unsub_token)
        .execute(&self.db)
        .await
        .unwrap();
        (delivery_id, unsub_token)
    }

    async fn create_approved_plan_with_unknown_action(&self, contact: &Value) -> (Uuid, Uuid) {
        let contact_id: Uuid = contact["id"].as_str().unwrap().parse().unwrap();
        let sender = self
            .own(
                "sender_save",
                json!({
                    "name": "Sim Email",
                    "channel": "email",
                    "address": format!("outreach-{}@example.invalid", &Uuid::new_v4().simple().to_string()[..8]),
                }),
            )
            .await;
        let audience = self
            .ask(
                "audience_save",
                json!({"name": "Fictional Audience", "contact_ids": [contact_id]}),
            )
            .await;
        let campaign = self
            .ask(
                "campaign_save",
                json!({"name": "Fictional Campaign", "audience_id": audience["id"], "status": "active"}),
            )
            .await;
        let plan = self
            .ask(
                "plan_save",
                json!({
                    "campaign_id": campaign["id"],
                    "contact_id": contact_id,
                    "contact_version": contact["version"],
                    "touches": [
                        {
                            "channel": "email",
                            "sender_id": sender["id"],
                            "subject": "Touch 1",
                            "body": "Hello 1",
                            "due_at": "2026-12-29T10:00:00Z",
                        },
                        {
                            "channel": "email",
                            "sender_id": sender["id"],
                            "subject": "Touch 2",
                            "body": "Hello 2",
                            "due_at": "2026-12-30T10:00:00Z",
                        }
                    ],
                }),
            )
            .await;
        self.own(
            "plan_decide",
            json!({"id": plan["id"], "version": plan["version"], "approve": true}),
        )
        .await;

        let plan_id: Uuid = plan["id"].as_str().unwrap().parse().unwrap();
        let touch1_id: Uuid = plan["touches"][0]["id"].as_str().unwrap().parse().unwrap();
        let sender_id: Uuid = sender["id"].as_str().unwrap().parse().unwrap();
        let recipient = contact["email"].as_str().unwrap();

        let unknown_action_id: Uuid = sqlx::query_scalar(
            "INSERT INTO actions( \
                workspace_id, actor_id, contact_id, contact_version, recipient, subject, body, \
                status, channel, sender_id, plan_id, plan_version, touch_id \
             ) VALUES($1, $2, $3, $4, $5, 'Touch 1', 'Hello 1', 'unknown', 'email', $6, $7, $8, $9) \
             RETURNING id",
        )
        .bind(self.workspace_id)
        .bind(self.agent.id)
        .bind(contact_id)
        .bind(contact["version"].as_i64().unwrap())
        .bind(recipient)
        .bind(sender_id)
        .bind(plan_id)
        .bind(plan["version"].as_i64().unwrap())
        .bind(touch1_id)
        .fetch_one(&self.db)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO delivery_jobs(workspace_id, action_id, provider, last_attempt_at, resend, reason) \
             VALUES($1, $2, 'simulation', now(), false, 'timed out awaiting response')",
        )
        .bind(self.workspace_id)
        .bind(unknown_action_id)
        .execute(&self.db)
        .await
        .unwrap();

        (plan_id, unknown_action_id)
    }

    async fn create_pending_edition_action(&self, contact: &Value, edition_id: Uuid) -> Uuid {
        let contact_id: Uuid = contact["id"].as_str().unwrap().parse().unwrap();
        sqlx::query_scalar(
            "INSERT INTO actions( \
                workspace_id, actor_id, contact_id, contact_version, recipient, subject, body, \
                status, edition_id \
             ) VALUES($1, $2, $3, $4, $5, 'Queued Edition', 'Body', 'pending', $6) RETURNING id",
        )
        .bind(self.workspace_id)
        .bind(self.agent.id)
        .bind(contact_id)
        .bind(contact["version"].as_i64().unwrap())
        .bind(contact["email"].as_str().unwrap())
        .bind(edition_id)
        .fetch_one(&self.db)
        .await
        .unwrap()
    }

    async fn create_pending_one_off_action(&self, contact: &Value) -> Uuid {
        let contact_id: Uuid = contact["id"].as_str().unwrap().parse().unwrap();
        let res = self
            .ask(
                "message_send",
                json!({
                    "contact_id": contact_id,
                    "version": contact["version"],
                    "subject": "Queued One-Off",
                    "body": "Fictional body",
                }),
            )
            .await;
        res["id"].as_str().unwrap().parse().unwrap()
    }

    async fn events_for_contact(&self, contact_id: Uuid) -> Vec<(String, Value)> {
        sqlx::query_as(
            "SELECT kind, detail FROM events \
             WHERE workspace_id = $1 AND contact_id = $2 \
             ORDER BY id ASC",
        )
        .bind(self.workspace_id)
        .bind(contact_id)
        .fetch_all(&self.db)
        .await
        .unwrap()
    }

    async fn event_count(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM events WHERE workspace_id = $1")
            .bind(self.workspace_id)
            .fetch_one(&self.db)
            .await
            .unwrap()
    }
}

async fn make_actor(
    db: &PgPool,
    workspace_id: Uuid,
    name: &str,
    human: bool,
    can_publish: bool,
    send_mode: &str,
) -> Actor {
    sqlx::query_as(
        "INSERT INTO actors(workspace_id, name, key_hash, human, can_write, can_publish, send_mode) \
         VALUES($1, $2, $3, $4, true, $5, $6) \
         RETURNING id, workspace_id, name, human, can_write, can_publish, send_mode",
    )
    .bind(workspace_id)
    .bind(name)
    .bind(Uuid::new_v4().as_bytes().to_vec())
    .bind(human)
    .bind(can_publish)
    .bind(send_mode)
    .fetch_one(db)
    .await
    .unwrap()
}

#[expect(
    clippy::too_many_arguments,
    reason = "Fixture mirrors the individual fields in a provider event"
)]
fn resend_event(
    event_type: &str,
    created_at: &str,
    email_id: &str,
    from: &str,
    to: &[&str],
    delivery_id: Option<Uuid>,
    workspace_id: Option<Uuid>,
    extra_data: Option<Value>,
) -> Value {
    let mut tags = serde_json::Map::new();
    if let Some(d) = delivery_id {
        tags.insert("comet_delivery_id".to_owned(), json!(d.to_string()));
    }
    if let Some(w) = workspace_id {
        tags.insert("comet_workspace_id".to_owned(), json!(w.to_string()));
    }

    let mut data = serde_json::Map::new();
    data.insert("created_at".to_owned(), json!("2026-12-28T11:59:55.000Z"));
    data.insert("email_id".to_owned(), json!(email_id));
    data.insert("from".to_owned(), json!(from));
    data.insert("to".to_owned(), json!(to));
    data.insert("subject".to_owned(), json!("Fictional Newsletter"));
    if !tags.is_empty() {
        data.insert("tags".to_owned(), Value::Object(tags));
    }
    if let Some(Value::Object(extra)) = extra_data {
        for (k, v) in extra {
            data.insert(k, v);
        }
    }

    json!({
        "type": event_type,
        "created_at": created_at,
        "data": Value::Object(data),
    })
}

#[test]
fn webhook_secret_config_and_bare_from_fail_closed() {
    // Reject missing whsec_ prefix, invalid base64, whitespace, short, repetitive, and sequential keys.
    for weak in [
        "",
        "f9c2a8e41b7d0365f4a9c1e82d6b3074a5e1c9d2f8b40763",
        "whsec_",
        "whsec_not!valid!base64!!",
        "whsec_c2hvcnQ=",
        "whsec_YWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFh",
        "whsec_YWJhYmFiYWJhYmFiYWJhYmFiYWJhYmFi",
        "whsec_MDEyMzQ1NjcwMTIzNDU2NzAxMjM0NTY3",
        "whsec_MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=",
        "whsec_YWJjZGVmZ2hpamtsbW5vcHFyc3R1dnd4",
        "whsec_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        " whsec_n0wqjht9A2X0qcHoLWswdKXhydL4tAdj",
        "whsec_n0wqjht9A2X0qcHoLWswdKXhydL4tAdj\n",
    ] {
        assert!(
            parse_webhook_secret(weak).is_none(),
            "expected weak/malformed webhook secret rejection: {weak:?}"
        );
    }

    // Accept genuine high-entropy fictional whsec_ secrets (16, 24, and 32 decoded bytes).
    for strong in [
        TEST_WEBHOOK_SECRET,
        TEST_WEBHOOK_SECRET_ALT,
        TEST_WEBHOOK_SECRET_16,
    ] {
        assert!(
            parse_webhook_secret(strong).is_some(),
            "expected valid whsec_ secret acceptance"
        );
    }

    // COMET_RESEND_FROM must be a bare email address (display names, wildcards, IP literals rejected).
    for bad_from in [
        "",
        TEST_RESEND_FROM_DISPLAY,
        "<newsletter@example.invalid>",
        "*@example.invalid",
        " newsletter@example.invalid",
        "newsletter@example.invalid ",
        "a@example.invalid, b@example.invalid",
        "newsletter@127.0.0.1",
        "not-an-email",
    ] {
        assert!(
            parse_bare_email(bad_from).is_none(),
            "expected bare email rejection for COMET_RESEND_FROM: {bad_from:?}"
        );
    }
    assert_eq!(
        parse_bare_email("Newsletter@Example.Invalid").as_deref(),
        Some(TEST_RESEND_FROM_BARE)
    );

    let ws = Uuid::new_v4();
    let ws_s = ws.to_string();

    // Valid config enables webhook & unsubscribe; Debug output redacts webhook secret.
    let ok = ResendEventsConfig::parse(
        Some(TEST_WEBHOOK_SECRET),
        Some(TEST_RESEND_FROM_BARE),
        Some(&ws_s),
    );
    assert!(ok.webhook_scope().is_some());
    assert_eq!(ok.unsubscribe_workspace(), Some(ws));
    let dbg = format!("{ok:?}");
    assert!(!dbg.contains(TEST_WEBHOOK_SECRET));
    assert!(!dbg.contains("n0wqjht9A2X0qcHoLWswdKXhydL4tAdj"));
    assert!(dbg.contains("[REDACTED]"));

    // Valid COMET_NEWSLETTER_WORKSPACE alone allows unsubscribe while keeping webhook disabled.
    let unsub_only = ResendEventsConfig::parse(None, None, Some(&ws_s));
    assert_eq!(unsub_only.unsubscribe_workspace(), Some(ws));
    assert!(unsub_only.webhook_scope().is_none());

    // Display-name COMET_RESEND_FROM fails closed for webhook scope.
    assert!(
        ResendEventsConfig::parse(
            Some(TEST_WEBHOOK_SECRET),
            Some(TEST_RESEND_FROM_DISPLAY),
            Some(&ws_s),
        )
        .webhook_scope()
        .is_none()
    );

    // Invalid secret, sender, or workspace fails closed.
    assert!(
        ResendEventsConfig::parse(
            Some("whsec_YWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFh"),
            Some(TEST_RESEND_FROM_BARE),
            Some(&ws_s),
        )
        .webhook_scope()
        .is_none()
    );
    let bad_ws = ResendEventsConfig::parse(
        Some(TEST_WEBHOOK_SECRET),
        Some(TEST_RESEND_FROM_BARE),
        Some("not-a-uuid"),
    );
    assert!(bad_ws.webhook_scope().is_none());
    assert!(bad_ws.unsubscribe_workspace().is_none());
}

#[test]
fn svix_signature_verification_unit_boundaries() {
    let key = parse_webhook_secret(TEST_WEBHOOK_SECRET).unwrap();
    let now = DateTime::parse_from_rfc3339("2026-12-28T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let body = br#"{"type":"email.delivered","data":{"email_id":"msg-1"}}"#;

    let make_headers = |id: &str, ts: &str, sig: &str| {
        let mut h = HeaderMap::new();
        h.insert("svix-id", HeaderValue::from_str(id).unwrap());
        h.insert("svix-timestamp", HeaderValue::from_str(ts).unwrap());
        h.insert("svix-signature", HeaderValue::from_str(sig).unwrap());
        h
    };

    // Exact +/- 300s tolerance boundaries succeed.
    for offset in [-300i64, 0, 300] {
        let ts = now.timestamp() + offset;
        let sig = compute_svix_v1_sig(TEST_WEBHOOK_SECRET, "msg_bound", ts, body);
        let h = make_headers("msg_bound", &ts.to_string(), &sig);
        assert_eq!(
            verify_svix_signature(&key, &h, body, now).as_deref(),
            Some("msg_bound"),
            "offset {offset} should be accepted"
        );
    }

    // Outside +/- 300s tolerance boundaries fail.
    for offset in [-301i64, 301] {
        let ts = now.timestamp() + offset;
        let sig = compute_svix_v1_sig(TEST_WEBHOOK_SECRET, "msg_oob", ts, body);
        let h = make_headers("msg_oob", &ts.to_string(), &sig);
        assert!(
            verify_svix_signature(&key, &h, body, now).is_none(),
            "offset {offset} should be rejected"
        );
    }

    // Multiple rotated v1 signatures and mixed versions succeed when one v1 matches.
    let ts = now.timestamp();
    let wrong_v1 = compute_svix_v1_sig(TEST_WEBHOOK_SECRET_ALT, "msg_rot", ts, body);
    let right_v1 = compute_svix_v1_sig(TEST_WEBHOOK_SECRET, "msg_rot", ts, body);
    let rotated = format!("v2,invalidbase64 {wrong_v1} {right_v1}");
    let h = make_headers("msg_rot", &ts.to_string(), &rotated);
    assert_eq!(
        verify_svix_signature(&key, &h, body, now).as_deref(),
        Some("msg_rot")
    );

    // Non-v1 version carrying the exact HMAC digest must be rejected.
    let v2_only = right_v1.replacen("v1,", "v2,", 1);
    let h_v2 = make_headers("msg_rot", &ts.to_string(), &v2_only);
    assert!(verify_svix_signature(&key, &h_v2, body, now).is_none());

    // Tampered body (even one extra trailing space) must fail.
    let mut tampered = body.to_vec();
    tampered.push(b' ');
    let h_ok = make_headers("msg_rot", &ts.to_string(), &right_v1);
    assert!(verify_svix_signature(&key, &h_ok, &tampered, now).is_none());

    // Malformed timestamp strings fail.
    for bad_ts in ["", "+1798459200", "-100", "1798459200.5", "not-a-number"] {
        let h_bad = make_headers("msg_ts", bad_ts, &right_v1);
        assert!(verify_svix_signature(&key, &h_bad, body, now).is_none());
    }
}

#[sqlx::test]
async fn default_env_router_and_svix_webhook_auth_fail_closed(db: PgPool) {
    let f = Fixture::new(&db, "Auth Workspace").await;

    // Default router without env vars fails closed with 503 on all endpoints.
    let unconfigured = TestServer::start(router(db.clone())).await;
    let tok = Uuid::new_v4();
    assert_eq!(
        unconfigured
            .get(&format!("/unsubscribe/{tok}"))
            .await
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        unconfigured
            .post_unsub(&format!("/unsubscribe/{tok}"), "List-Unsubscribe=One-Click")
            .await
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        unconfigured
            .post_resend("msg_unconfigured", &json!({}))
            .await
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );

    // Configured server enforces Svix authentication and exposes no AWS /webhooks/ses ingress.
    let srv = TestServer::start(router_with_config(db.clone(), f.full_config())).await;
    let old_ses_route = srv
        .client
        .post(format!("{}/webhooks/ses", srv.base_url))
        .header(
            "X-Comet-SES-Token",
            "f9c2a8e41b7d0365f4a9c1e82d6b3074a5e1c9d2f8b40763",
        )
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(old_ses_route.status(), StatusCode::NOT_FOUND);

    let payload = resend_event(
        "email.delivered",
        "2026-12-28T12:00:01Z",
        "resend-auth-1",
        TEST_RESEND_FROM_DISPLAY,
        &["a@example.invalid"],
        None,
        None,
        None,
    );
    let raw_payload = serde_json::to_vec(&payload).unwrap();
    let now_ts = Utc::now().timestamp();

    // Missing Svix headers (even with legacy X-Comet-SES-Token) -> 401.
    let legacy_token = srv
        .client
        .post(format!("{}{RESEND_WEBHOOK_PATH}", srv.base_url))
        .header(
            "X-Comet-SES-Token",
            "f9c2a8e41b7d0365f4a9c1e82d6b3074a5e1c9d2f8b40763",
        )
        .header("content-type", "application/json")
        .body(raw_payload.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(legacy_token.status(), StatusCode::UNAUTHORIZED);

    // Wrong signing secret -> 401.
    assert_eq!(
        srv.post_resend_signed(TEST_WEBHOOK_SECRET_ALT, "msg_wrong_key", now_ts, &payload)
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );

    // Stale (>300s old) and future (>300s ahead) timestamps -> 401.
    assert_eq!(
        srv.post_resend_signed(TEST_WEBHOOK_SECRET, "msg_stale", now_ts - 301, &payload)
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    // Allow for HTTP latency. The fixed-clock test covers the exact 300s and 301s boundaries.
    assert_eq!(
        srv.post_resend_signed(TEST_WEBHOOK_SECRET, "msg_future", now_ts + 600, &payload)
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );

    // Tampered body after signing -> 401.
    let valid_sig = compute_svix_v1_sig(TEST_WEBHOOK_SECRET, "msg_tamper", now_ts, &raw_payload);
    let mut tampered = raw_payload.clone();
    tampered.push(b' ');
    assert_eq!(
        srv.post_resend_raw(
            Some("msg_tamper"),
            Some(&now_ts.to_string()),
            Some(&valid_sig),
            tampered,
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );

    // Duplicate svix-signature header (even when both match) -> 401.
    let mut dup_headers = reqwest::header::HeaderMap::new();
    dup_headers.append(
        HeaderName::from_static("svix-id"),
        ReqHeaderValue::from_static("msg_dup"),
    );
    dup_headers.append(
        HeaderName::from_static("svix-timestamp"),
        ReqHeaderValue::from_str(&now_ts.to_string()).unwrap(),
    );
    let dup_sig = compute_svix_v1_sig(TEST_WEBHOOK_SECRET, "msg_dup", now_ts, &raw_payload);
    dup_headers.append(
        HeaderName::from_static("svix-signature"),
        ReqHeaderValue::from_str(&dup_sig).unwrap(),
    );
    dup_headers.append(
        HeaderName::from_static("svix-signature"),
        ReqHeaderValue::from_str(&dup_sig).unwrap(),
    );
    let dup_resp = srv
        .client
        .post(format!("{}{RESEND_WEBHOOK_PATH}", srv.base_url))
        .headers(dup_headers)
        .header("content-type", "application/json")
        .body(raw_payload.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(dup_resp.status(), StatusCode::UNAUTHORIZED);

    // Malformed JSON with INVALID signature -> 401 (verifies HMAC runs BEFORE JSON parsing).
    assert_eq!(
        srv.post_resend_raw(
            Some("msg_bad_sig_json"),
            Some(&now_ts.to_string()),
            Some("v1,AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="),
            b"{not json".to_vec(),
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );

    // Malformed JSON with VALID signature -> 400.
    let bad_json_bytes = b"{not json".to_vec();
    let bad_json_sig = compute_svix_v1_sig(
        TEST_WEBHOOK_SECRET,
        "msg_good_sig_bad_json",
        now_ts,
        &bad_json_bytes,
    );
    assert_eq!(
        srv.post_resend_raw(
            Some("msg_good_sig_bad_json"),
            Some(&now_ts.to_string()),
            Some(&bad_json_sig),
            bad_json_bytes,
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );

    // Legacy AWS EventBridge payload signed with Svix -> 400 (no AWS ingress format accepted).
    let legacy_eb = json!({
        "version": "0",
        "id": "eb-legacy-1",
        "source": "aws.ses",
        "detail": {
            "eventType": "Delivery",
            "mail": {"messageId": "ses-1", "source": TEST_RESEND_FROM_BARE, "destination": ["a@example.invalid"]},
            "delivery": {"recipients": ["a@example.invalid"]},
        }
    });
    assert_eq!(
        srv.post_resend("msg_legacy_eb", &legacy_eb).await.status(),
        StatusCode::BAD_REQUEST
    );

    // Multiple rotated v1 signatures in one svix-signature header succeed.
    let wrong_sig = compute_svix_v1_sig(
        TEST_WEBHOOK_SECRET_ALT,
        "msg_multi_sig",
        now_ts,
        &raw_payload,
    );
    let right_sig = compute_svix_v1_sig(TEST_WEBHOOK_SECRET, "msg_multi_sig", now_ts, &raw_payload);
    let rotated_resp = srv
        .post_resend_raw(
            Some("msg_multi_sig"),
            Some(&now_ts.to_string()),
            Some(&format!("{wrong_sig} {right_sig}")),
            raw_payload,
        )
        .await;
    assert_eq!(rotated_resp.status(), StatusCode::OK);
    assert_eq!(
        rotated_resp.json::<Value>().await.unwrap(),
        json!({"ok": true, "outcome": "ignored"})
    );

    // Non-email Resend event (e.g., domain.created) -> ignored cleanly, zero CRM events.
    let events_before_ignored = f.event_count().await;
    let non_email = srv
        .post_resend(
            "msg_domain_created",
            &json!({"type": "domain.created", "created_at": "2026-12-28T12:00:00Z", "data": {"id": "dom-1"}}),
        )
        .await;
    assert_eq!(non_email.status(), StatusCode::OK);
    assert_eq!(
        non_email.json::<Value>().await.unwrap(),
        json!({"ok": true, "outcome": "ignored"})
    );

    // Wrong data.from (not COMET_RESEND_FROM) -> ignored cleanly, zero CRM events.
    let wrong_sender = resend_event(
        "email.delivered",
        "2026-12-28T12:00:01Z",
        "resend-other-sender",
        "Other Sender <other@example.invalid>",
        &["a@example.invalid"],
        None,
        None,
        None,
    );
    let resp = srv.post_resend("msg_wrong_sender", &wrong_sender).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.json::<Value>().await.unwrap(),
        json!({"ok": true, "outcome": "ignored"})
    );

    let mut foreign = wrong_sender.clone();
    foreign["data"]["to"] = json!(["o'brien@example.invalid"]);
    foreign["data"]["tags"] = json!(["different-app"]);
    let foreign_resp = srv.post_resend("msg_unrelated_app", &foreign).await;
    assert_eq!(foreign_resp.status(), StatusCode::OK);
    assert_eq!(
        foreign_resp.json::<Value>().await.unwrap()["outcome"],
        "ignored"
    );

    // Unsupported Resend email event ("email.sent", "email.scheduled") -> ignored, zero opt-in.
    let sent_ev = resend_event(
        "email.sent",
        "2026-12-28T12:00:01Z",
        "resend-sent-1",
        TEST_RESEND_FROM_BARE,
        &["a@example.invalid"],
        None,
        None,
        None,
    );
    let resp = srv.post_resend("msg_email_sent_ignored", &sent_ev).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.json::<Value>().await.unwrap(),
        json!({"ok": true, "outcome": "ignored"})
    );
    assert_eq!(f.event_count().await, events_before_ignored);
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM ses_events")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(stored, 0, "unrelated team webhook email must not be stored");
}

#[sqlx::test]
async fn one_click_unsubscribe_confirmation_privacy_idempotency_and_scopes(db: PgPool) {
    let f = Fixture::new(&db, "Newsletter Workspace").await;
    let other_ws = Fixture::new(&db, "Other Workspace").await;

    let alice = f.person("Alice Fictional", "alice@example.invalid").await;
    let alice_id: Uuid = alice["id"].as_str().unwrap().parse().unwrap();
    f.subscribe(alice_id, "weekly").await;
    f.subscribe(alice_id, "product_updates").await;

    let weekly_ed = f.create_edition("weekly", "Weekly #1").await;
    let product_ed = f.create_edition("product_updates", "Product #1").await;
    let (delivery_id, unsub_token) = f
        .insert_delivery(
            alice_id,
            weekly_ed,
            "alice@example.invalid",
            "weekly",
            "delivered",
            Some("resend-msg-unsub-1"),
        )
        .await;

    let pending_weekly = f.create_pending_edition_action(&alice, weekly_ed).await;
    let pending_product = f.create_pending_edition_action(&alice, product_ed).await;
    let (plan_id, unknown_action_id) = f.create_approved_plan_with_unknown_action(&alice).await;

    // Also create a delivery in another workspace to verify strict workspace isolation.
    let other_contact = other_ws
        .person("Other Person", "other@example.invalid")
        .await;
    let other_contact_id: Uuid = other_contact["id"].as_str().unwrap().parse().unwrap();
    other_ws.subscribe(other_contact_id, "weekly").await;
    let other_ed = other_ws.create_edition("weekly", "Other #1").await;
    let (_, other_unsub_token) = other_ws
        .insert_delivery(
            other_contact_id,
            other_ed,
            "other@example.invalid",
            "weekly",
            "delivered",
            Some("resend-other-ws-1"),
        )
        .await;

    // Unsubscribe works even when only COMET_NEWSLETTER_WORKSPACE is set (webhook disabled).
    let unsub_only_cfg = ResendEventsConfig::parse(None, None, Some(&f.workspace_id.to_string()));
    let srv = TestServer::start(router_with_config(db.clone(), unsub_only_cfg)).await;

    // 1. Malformed token returns 400 and never echoes input (XSS-safe).
    let bad = srv
        .get("/unsubscribe/%3Cscript%3Ealert(1)%3C%2Fscript%3E")
        .await;
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    let bad_html = bad.text().await.unwrap();
    assert!(!bad_html.contains("<script>"));

    // 2. GET /unsubscribe/{token} returns confirmation HTML with zero PII and zero DB side effects.
    let events_before_get = f.event_count().await;
    let get_resp = srv.get(&format!("/unsubscribe/{unsub_token}")).await;
    assert_eq!(get_resp.status(), StatusCode::OK);
    assert_eq!(get_resp.headers().get("cache-control").unwrap(), "no-store");
    assert_eq!(
        get_resp.headers().get("referrer-policy").unwrap(),
        "no-referrer"
    );
    assert_eq!(
        get_resp.headers().get("x-robots-tag").unwrap(),
        "noindex, nofollow"
    );
    let get_html = get_resp.text().await.unwrap();
    assert!(get_html.contains(&format!("action=\"/unsubscribe/{unsub_token}\"")));
    assert!(get_html.contains("method=\"post\""));
    assert!(!get_html.contains("alice@example.invalid"));
    assert!(!get_html.contains("Alice Fictional"));
    assert!(!get_html.contains("weekly"));
    assert!(!get_html.contains("Newsletter Workspace"));

    // Unknown UUID returns indistinguishable 200 confirmation HTML (no existence oracle).
    let unknown_tok = Uuid::new_v4();
    let get_unknown = srv.get(&format!("/unsubscribe/{unknown_tok}")).await;
    assert_eq!(get_unknown.status(), StatusCode::OK);
    let unknown_html = get_unknown.text().await.unwrap();
    assert_eq!(
        unknown_html.replace(&unknown_tok.to_string(), "{tok}"),
        get_html.replace(&unsub_token.to_string(), "{tok}")
    );

    // Verify GET caused ZERO database mutations.
    assert_eq!(f.event_count().await, events_before_get);
    let weekly_still_sub: bool = sqlx::query_scalar(
        "SELECT subscribed FROM subscriptions WHERE workspace_id = $1 AND contact_id = $2 AND topic = 'weekly'",
    )
    .bind(f.workspace_id)
    .bind(alice_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(weekly_still_sub);
    let delivery_status: String = sqlx::query_scalar(
        "SELECT status FROM broadcast_deliveries WHERE workspace_id = $1 AND id = $2",
    )
    .bind(f.workspace_id)
    .bind(delivery_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(delivery_status, "delivered");

    // 3. POST /unsubscribe/{token} (RFC 8058 one-click) opts out topic, cancels pending topic actions,
    //    stops active plan, preserves other topic + unknown action + non-suppressed status.
    let post_resp = srv
        .post_unsub(
            &format!("/unsubscribe/{unsub_token}"),
            "List-Unsubscribe=One-Click",
        )
        .await;
    assert_eq!(post_resp.status(), StatusCode::OK);
    let post_html = post_resp.text().await.unwrap();
    assert!(!post_html.contains("alice@example.invalid"));
    assert!(!post_html.contains(&unsub_token.to_string()));

    // Unknown UUID POST returns the exact same private 200 HTML.
    let post_unknown = srv
        .post_unsub(
            &format!("/unsubscribe/{unknown_tok}"),
            "List-Unsubscribe=One-Click",
        )
        .await;
    assert_eq!(post_unknown.status(), StatusCode::OK);
    assert_eq!(post_unknown.text().await.unwrap(), post_html);

    // Check DB state after POST.
    let (weekly_sub, product_sub): (bool, bool) = (
        sqlx::query_scalar(
            "SELECT subscribed FROM subscriptions WHERE workspace_id = $1 AND contact_id = $2 AND topic = 'weekly'",
        )
        .bind(f.workspace_id)
        .bind(alice_id)
        .fetch_one(&db)
        .await
        .unwrap(),
        sqlx::query_scalar(
            "SELECT subscribed FROM subscriptions WHERE workspace_id = $1 AND contact_id = $2 AND topic = 'product_updates'",
        )
        .bind(f.workspace_id)
        .bind(alice_id)
        .fetch_one(&db)
        .await
        .unwrap(),
    );
    assert!(!weekly_sub);
    assert!(product_sub, "other newsletter topic must stay subscribed");

    let suppressed: bool =
        sqlx::query_scalar("SELECT suppressed FROM contacts WHERE workspace_id = $1 AND id = $2")
            .bind(f.workspace_id)
            .bind(alice_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(
        !suppressed,
        "topic unsubscribe must not globally suppress contact"
    );

    let delivery_status: String = sqlx::query_scalar(
        "SELECT status FROM broadcast_deliveries WHERE workspace_id = $1 AND id = $2",
    )
    .bind(f.workspace_id)
    .bind(delivery_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(delivery_status, "unsubscribed");

    let pending_weekly_status: String =
        sqlx::query_scalar("SELECT status FROM actions WHERE workspace_id = $1 AND id = $2")
            .bind(f.workspace_id)
            .bind(pending_weekly)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(pending_weekly_status, "cancelled");

    let pending_product_status: String =
        sqlx::query_scalar("SELECT status FROM actions WHERE workspace_id = $1 AND id = $2")
            .bind(f.workspace_id)
            .bind(pending_product)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(pending_product_status, "pending");

    let unknown_action_status: String =
        sqlx::query_scalar("SELECT status FROM actions WHERE workspace_id = $1 AND id = $2")
            .bind(f.workspace_id)
            .bind(unknown_action_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(
        unknown_action_status, "unknown",
        "unknown action must be respected"
    );

    let plan_status: String =
        sqlx::query_scalar("SELECT status FROM outreach_plans WHERE workspace_id = $1 AND id = $2")
            .bind(f.workspace_id)
            .bind(plan_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(plan_status, "stopped");

    let alice_events = f.events_for_contact(alice_id).await;
    assert!(alice_events.iter().any(|(k, d)| {
        k == "newsletter.unsubscribed"
            && d["topic"] == "weekly"
            && !d.to_string().contains(&unsub_token.to_string())
    }));
    assert!(
        alice_events
            .iter()
            .any(|(k, d)| { k == "plan.stopped" && d["reason"] == "opt_out" })
    );

    // 4. Replay POST /unsubscribe/{token} is strictly idempotent (zero new events).
    let count_after_first = f.event_count().await;
    let replay = srv
        .post_unsub(
            &format!("/unsubscribe/{unsub_token}"),
            "List-Unsubscribe=One-Click",
        )
        .await;
    assert_eq!(replay.status(), StatusCode::OK);
    assert_eq!(f.event_count().await, count_after_first);

    // 5. Cross-workspace unsubscribe token is out of scope (private 200, zero mutations).
    let other_resp = srv
        .post_unsub(
            &format!("/unsubscribe/{other_unsub_token}"),
            "List-Unsubscribe=One-Click",
        )
        .await;
    assert_eq!(other_resp.status(), StatusCode::OK);
    let other_still_sub: bool = sqlx::query_scalar(
        "SELECT subscribed FROM subscriptions WHERE workspace_id = $1 AND contact_id = $2 AND topic = 'weekly'",
    )
    .bind(other_ws.workspace_id)
    .bind(other_contact_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(other_still_sub);

    // 6. Stale token after contact email change does NOT opt out the new address.
    let carol = f.person("Carol Changed", "carol.old@example.invalid").await;
    let carol_id: Uuid = carol["id"].as_str().unwrap().parse().unwrap();
    f.subscribe(carol_id, "weekly").await;
    let (_, carol_old_tok) = f
        .insert_delivery(
            carol_id,
            weekly_ed,
            "carol.old@example.invalid",
            "weekly",
            "delivered",
            Some("resend-carol-old"),
        )
        .await;
    f.own(
        "contact_update",
        json!({"id": carol_id, "version": carol["version"], "email": "carol.new@example.invalid"}),
    )
    .await;
    f.subscribe(carol_id, "weekly").await;
    let stale_resp = srv
        .post_unsub(
            &format!("/unsubscribe/{carol_old_tok}"),
            "List-Unsubscribe=One-Click",
        )
        .await;
    assert_eq!(stale_resp.status(), StatusCode::OK);
    let carol_still_sub: bool = sqlx::query_scalar(
        "SELECT subscribed FROM subscriptions WHERE workspace_id = $1 AND contact_id = $2 AND topic = 'weekly'",
    )
    .bind(f.workspace_id)
    .bind(carol_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(
        carol_still_sub,
        "stale email unsubscribe must not mutate new email subscription"
    );

    // 7. Respect pending/unknown on broadcast_deliveries during unsubscribe:
    //    opt out topic in subscriptions, keep broadcast_deliveries.status as pending/unknown.
    let dave = f.person("Dave Pending", "dave@example.invalid").await;
    let dave_id: Uuid = dave["id"].as_str().unwrap().parse().unwrap();
    f.subscribe(dave_id, "weekly").await;
    let (dave_unk_id, dave_unk_tok) = f
        .insert_delivery(
            dave_id,
            weekly_ed,
            "dave@example.invalid",
            "weekly",
            "unknown",
            None,
        )
        .await;
    let dave_resp = srv
        .post_unsub(
            &format!("/unsubscribe/{dave_unk_tok}"),
            "List-Unsubscribe=One-Click",
        )
        .await;
    assert_eq!(dave_resp.status(), StatusCode::OK);
    let dave_sub: bool = sqlx::query_scalar(
        "SELECT subscribed FROM subscriptions WHERE workspace_id = $1 AND contact_id = $2 AND topic = 'weekly'",
    )
    .bind(f.workspace_id)
    .bind(dave_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(!dave_sub);
    let dave_del_status: String = sqlx::query_scalar(
        "SELECT status FROM broadcast_deliveries WHERE workspace_id = $1 AND id = $2",
    )
    .bind(f.workspace_id)
    .bind(dave_unk_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(dave_del_status, "unknown");
}

#[sqlx::test]
async fn resend_delivery_open_click_delay_failed_and_no_accidental_opt_in(db: PgPool) {
    let f = Fixture::new(&db, "Feedback Workspace").await;
    let srv = TestServer::start(router_with_config(db.clone(), f.full_config())).await;

    // Contact has NO subscriptions row (unknown consent) to verify zero accidental opt-in.
    let bob = f.person("Bob Reader", "bob@example.invalid").await;
    let bob_id: Uuid = bob["id"].as_str().unwrap().parse().unwrap();
    let ed = f.create_edition("weekly", "Issue #2").await;
    let (delivery_id, unsub_token) = f
        .insert_delivery(
            bob_id,
            ed,
            "bob@example.invalid",
            "weekly",
            "accepted",
            Some("56761188-7520-42d8-8898-ff6fc54ce618"),
        )
        .await;

    // 1. email.delivery_delayed keeps accepted status, emits newsletter.delivery_delayed, no suppression.
    let delay_ev = resend_event(
        "email.delivery_delayed",
        "2026-12-28T12:00:30Z",
        "56761188-7520-42d8-8898-ff6fc54ce618",
        TEST_RESEND_FROM_DISPLAY,
        &["bob@example.invalid"],
        Some(delivery_id),
        Some(f.workspace_id),
        None,
    );
    let resp = srv.post_resend("msg_delay_1", &delay_ev).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.json::<Value>().await.unwrap(),
        json!({"ok": true, "outcome": "processed"})
    );
    let status_after_delay: String = sqlx::query_scalar(
        "SELECT status FROM broadcast_deliveries WHERE workspace_id = $1 AND id = $2",
    )
    .bind(f.workspace_id)
    .bind(delivery_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(status_after_delay, "accepted");

    // 2. email.delivered correlated via provider_message_id fallback (no comet_delivery_id tag),
    //    with display-name sender/recipient and PostgreSQL-style data.created_at.
    let del_ev = resend_event(
        "email.delivered",
        "2026-12-28T12:01:00Z",
        "56761188-7520-42d8-8898-ff6fc54ce618",
        TEST_RESEND_FROM_DISPLAY,
        &["Bob <BOB@EXAMPLE.INVALID>"],
        None,
        None,
        Some(json!({"created_at": "2026-12-28 11:59:55.894719+00"})),
    );
    let resp = srv.post_resend("msg_del_1", &del_ev).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.json::<Value>().await.unwrap(),
        json!({"ok": true, "outcome": "processed"})
    );

    let status: String = sqlx::query_scalar(
        "SELECT status FROM broadcast_deliveries WHERE workspace_id = $1 AND id = $2",
    )
    .bind(f.workspace_id)
    .bind(delivery_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(status, "delivered");

    // Verify historical ses_events.eventbridge_id stores svix-id.
    let stored_svix_id: Option<String> = sqlx::query_scalar(
        "SELECT eventbridge_id FROM ses_events WHERE event_type = 'email.delivered' AND delivery_id = $1",
    )
    .bind(delivery_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(stored_svix_id.as_deref(), Some("msg_del_1"));

    // 3. email.opened correlated via comet_delivery_id tag; out-of-order earlier open keeps earliest opened_at.
    let open_late = resend_event(
        "email.opened",
        "2026-12-28T12:15:00Z",
        "56761188-7520-42d8-8898-ff6fc54ce618",
        TEST_RESEND_FROM_BARE,
        &["bob@example.invalid"],
        Some(delivery_id),
        Some(f.workspace_id),
        None,
    );
    assert_eq!(
        srv.post_resend("msg_open_2", &open_late)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({"ok": true, "outcome": "processed"})
    );
    let open_earlier = resend_event(
        "email.opened",
        "2026-12-28T12:05:00Z",
        "56761188-7520-42d8-8898-ff6fc54ce618",
        TEST_RESEND_FROM_BARE,
        &["bob@example.invalid"],
        Some(delivery_id),
        Some(f.workspace_id),
        None,
    );
    assert_eq!(
        srv.post_resend("msg_open_1", &open_earlier)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({"ok": true, "outcome": "processed"})
    );
    let opened_at: DateTime<Utc> = sqlx::query_scalar(
        "SELECT opened_at FROM broadcast_deliveries WHERE workspace_id = $1 AND id = $2",
    )
    .bind(f.workspace_id)
    .bind(delivery_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(opened_at.to_rfc3339(), "2026-12-28T12:05:00+00:00");

    // 4. email.clicked redacts /unsubscribe/<token> and strips query/fragment.
    let click_ev = resend_event(
        "email.clicked",
        "2026-12-28T12:06:05Z",
        "56761188-7520-42d8-8898-ff6fc54ce618",
        TEST_RESEND_FROM_BARE,
        &["bob@example.invalid"],
        Some(delivery_id),
        None,
        Some(json!({
            "click": {
                "timestamp": "2026-12-28T12:06:00Z",
                "ipAddress": "198.51.100.42",
                "link": format!("https://comet.example.invalid/unsubscribe/{unsub_token}?sig=secret#frag"),
            }
        })),
    );
    assert_eq!(
        srv.post_resend("msg_click_1", &click_ev)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({"ok": true, "outcome": "processed"})
    );
    let clicked_at: Option<DateTime<Utc>> = sqlx::query_scalar(
        "SELECT clicked_at FROM broadcast_deliveries WHERE workspace_id = $1 AND id = $2",
    )
    .bind(f.workspace_id)
    .bind(delivery_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(
        clicked_at.unwrap().to_rfc3339(),
        "2026-12-28T12:06:00+00:00"
    );

    let events = f.events_for_contact(bob_id).await;
    assert!(
        events
            .iter()
            .any(|(k, _)| k == "newsletter.delivery_delayed")
    );
    let click_detail = &events
        .iter()
        .find(|(k, _)| k == "newsletter.clicked")
        .unwrap()
        .1;
    assert_eq!(
        click_detail["link"],
        "https://comet.example.invalid/unsubscribe/[redacted]"
    );
    assert!(!click_detail.to_string().contains(&unsub_token.to_string()));
    assert!(!click_detail.to_string().contains("sig=secret"));

    // Verify NO accidental opt-in in subscriptions table.
    let sub_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM subscriptions WHERE workspace_id = $1 AND contact_id = $2",
    )
    .bind(f.workspace_id)
    .bind(bob_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(sub_count, 0);

    // 5. Exact retry (same svix-id) AND replay under a fresh svix-id both return duplicate.
    let count_before_replay = f.event_count().await;
    assert_eq!(
        srv.post_resend("msg_del_1", &del_ev)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({"ok": true, "outcome": "duplicate"})
    );
    assert_eq!(
        srv.post_resend("msg_del_1_replayed", &del_ev)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({"ok": true, "outcome": "duplicate"})
    );
    assert_eq!(f.event_count().await, count_before_replay);

    // 6. email.failed marks accepted delivery failed without suppressing contact or opting out.
    let ed_fail = f.create_edition("weekly", "Issue #2b").await;
    let clara = f.person("Clara Quota", "clara@example.invalid").await;
    let clara_id: Uuid = clara["id"].as_str().unwrap().parse().unwrap();
    f.subscribe(clara_id, "weekly").await;
    let (clara_del_id, _) = f
        .insert_delivery(
            clara_id,
            ed_fail,
            "clara@example.invalid",
            "weekly",
            "accepted",
            Some("resend-msg-clara-fail"),
        )
        .await;
    let (clara_plan_id, _) = f.create_approved_plan_with_unknown_action(&clara).await;

    let fail_ev = resend_event(
        "email.failed",
        "2026-12-28T12:12:00Z",
        "resend-msg-clara-fail",
        TEST_RESEND_FROM_DISPLAY,
        &["clara@example.invalid"],
        Some(clara_del_id),
        Some(f.workspace_id),
        Some(json!({"failed": {"reason": "reached_daily_quota"}})),
    );
    assert_eq!(
        srv.post_resend("msg_fail_1", &fail_ev)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({"ok": true, "outcome": "processed"})
    );
    let (clara_del_st, clara_reason): (String, Option<String>) = sqlx::query_as(
        "SELECT status, reason FROM broadcast_deliveries WHERE workspace_id = $1 AND id = $2",
    )
    .bind(f.workspace_id)
    .bind(clara_del_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(clara_del_st, "failed");
    assert!(
        clara_reason
            .as_deref()
            .is_some_and(|r| r.contains("reached_daily_quota"))
    );
    let clara_suppressed: bool =
        sqlx::query_scalar("SELECT suppressed FROM contacts WHERE workspace_id = $1 AND id = $2")
            .bind(f.workspace_id)
            .bind(clara_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(!clara_suppressed, "email.failed must not suppress contact");
    let clara_sub: bool = sqlx::query_scalar(
        "SELECT subscribed FROM subscriptions WHERE workspace_id = $1 AND contact_id = $2 AND topic = 'weekly'",
    )
    .bind(f.workspace_id)
    .bind(clara_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(clara_sub, "email.failed must not opt out subscriber");
    let clara_plan_st: String =
        sqlx::query_scalar("SELECT status FROM outreach_plans WHERE workspace_id = $1 AND id = $2")
            .bind(f.workspace_id)
            .bind(clara_plan_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(clara_plan_st, "active");
    let clara_supp_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM ses_suppressions WHERE workspace_id = $1 AND email = 'clara@example.invalid'",
    )
    .bind(f.workspace_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(clara_supp_rows, 0);
}

#[sqlx::test]
async fn resend_bounces_complaints_and_suppressed_hygiene(db: PgPool) {
    let f = Fixture::new(&db, "Deliverability Workspace").await;
    let srv = TestServer::start(router_with_config(db.clone(), f.full_config())).await;

    // --- Part A: Transient (soft) bounce vs Permanent (hard) bounce ---
    let alice = f.person("Alice Bounce", "alice.b@example.invalid").await;
    let alice_id: Uuid = alice["id"].as_str().unwrap().parse().unwrap();
    f.subscribe(alice_id, "weekly").await;
    f.subscribe(alice_id, "product_updates").await;

    let weekly_ed = f.create_edition("weekly", "Weekly #3").await;
    let product_ed = f.create_edition("product_updates", "Product #3").await;
    let future_ed = f.create_edition("weekly", "Weekly #4").await;

    let (delivery_id, _) = f
        .insert_delivery(
            alice_id,
            weekly_ed,
            "alice.b@example.invalid",
            "weekly",
            "delivered",
            Some("resend-bounce-1"),
        )
        .await;
    let (other_pending_del, _) = f
        .insert_delivery(
            alice_id,
            future_ed,
            "alice.b@example.invalid",
            "weekly",
            "pending",
            None,
        )
        .await;
    let (other_unknown_del, _) = f
        .insert_delivery(
            alice_id,
            product_ed,
            "alice.b@example.invalid",
            "product_updates",
            "unknown",
            None,
        )
        .await;

    let pending_weekly = f.create_pending_edition_action(&alice, weekly_ed).await;
    let pending_product = f.create_pending_edition_action(&alice, product_ed).await;
    let pending_one_off = f.create_pending_one_off_action(&alice).await;
    let (plan_id, unknown_action_id) = f.create_approved_plan_with_unknown_action(&alice).await;

    // 1. Transient bounce must NOT globally suppress, opt out, or stop plans.
    let soft_bounce = resend_event(
        "email.bounced",
        "2026-12-28T12:20:00Z",
        "resend-bounce-1",
        TEST_RESEND_FROM_DISPLAY,
        &["alice.b@example.invalid"],
        Some(delivery_id),
        None,
        Some(json!({
            "bounce": {
                "type": "Transient",
                "subType": "MailboxFull",
                "message": "Mailbox temporarily full.",
            }
        })),
    );
    assert_eq!(
        srv.post_resend("msg_soft_bounce_1", &soft_bounce)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({"ok": true, "outcome": "processed"})
    );
    let alice_suppressed: bool =
        sqlx::query_scalar("SELECT suppressed FROM contacts WHERE workspace_id = $1 AND id = $2")
            .bind(f.workspace_id)
            .bind(alice_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(!alice_suppressed);
    let plan_still_active: String =
        sqlx::query_scalar("SELECT status FROM outreach_plans WHERE workspace_id = $1 AND id = $2")
            .bind(f.workspace_id)
            .bind(plan_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(plan_still_active, "active");
    let del_still_delivered: String = sqlx::query_scalar(
        "SELECT status FROM broadcast_deliveries WHERE workspace_id = $1 AND id = $2",
    )
    .bind(f.workspace_id)
    .bind(delivery_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(del_still_delivered, "delivered");

    // 2. Permanent bounce suppresses globally, opts out topics, cancels pending actions,
    //    stops plans, and respects unknown actions & unrelated pending/unknown deliveries.
    let hard_bounce = resend_event(
        "email.bounced",
        "2026-12-28T12:21:00Z",
        "resend-bounce-1",
        TEST_RESEND_FROM_DISPLAY,
        &["alice.b@example.invalid"],
        Some(delivery_id),
        None,
        Some(json!({
            "bounce": {
                "type": "Permanent",
                "subType": "NoEmail",
                "message": "550 5.1.1 User unknown\r\nPlease verify address.",
            }
        })),
    );
    assert_eq!(
        srv.post_resend("msg_hard_bounce_1", &hard_bounce)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({"ok": true, "outcome": "processed"})
    );

    let (suppressed, version): (bool, i64) = sqlx::query_as(
        "SELECT suppressed, version FROM contacts WHERE workspace_id = $1 AND id = $2",
    )
    .bind(f.workspace_id)
    .bind(alice_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(suppressed);
    assert!(version > alice["version"].as_i64().unwrap());

    let supp_reason: String = sqlx::query_scalar(
        "SELECT reason FROM ses_suppressions WHERE workspace_id = $1 AND email = 'alice.b@example.invalid'",
    )
    .bind(f.workspace_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(supp_reason, "hard_bounce");

    let active_subs: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM subscriptions WHERE workspace_id = $1 AND contact_id = $2 AND subscribed",
    )
    .bind(f.workspace_id)
    .bind(alice_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(active_subs, 0);

    for cancelled_id in [pending_weekly, pending_product, pending_one_off] {
        let st: String =
            sqlx::query_scalar("SELECT status FROM actions WHERE workspace_id = $1 AND id = $2")
                .bind(f.workspace_id)
                .bind(cancelled_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(st, "cancelled");
    }

    // Unknown action and unrelated pending/unknown deliveries must remain untouched.
    let unk_st: String =
        sqlx::query_scalar("SELECT status FROM actions WHERE workspace_id = $1 AND id = $2")
            .bind(f.workspace_id)
            .bind(unknown_action_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(unk_st, "unknown");

    let other_pending_st: String = sqlx::query_scalar(
        "SELECT status FROM broadcast_deliveries WHERE workspace_id = $1 AND id = $2",
    )
    .bind(f.workspace_id)
    .bind(other_pending_del)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(other_pending_st, "pending");

    let other_unk_st: String = sqlx::query_scalar(
        "SELECT status FROM broadcast_deliveries WHERE workspace_id = $1 AND id = $2",
    )
    .bind(f.workspace_id)
    .bind(other_unknown_del)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(other_unk_st, "unknown");

    let del_status: String = sqlx::query_scalar(
        "SELECT status FROM broadcast_deliveries WHERE workspace_id = $1 AND id = $2",
    )
    .bind(f.workspace_id)
    .bind(delivery_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(del_status, "bounced");

    let plan_st: String =
        sqlx::query_scalar("SELECT status FROM outreach_plans WHERE workspace_id = $1 AND id = $2")
            .bind(f.workspace_id)
            .bind(plan_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(plan_st, "stopped");

    // --- Part B: Real Resend email.complained (no nested complaint subobject) & not-spam safety ---
    let bob = f.person("Bob Complain", "bob.c@example.invalid").await;
    let bob_id: Uuid = bob["id"].as_str().unwrap().parse().unwrap();
    f.subscribe(bob_id, "weekly").await;
    let (bob_del_id, _) = f
        .insert_delivery(
            bob_id,
            weekly_ed,
            "bob.c@example.invalid",
            "weekly",
            "delivered",
            Some("resend-complaint-1"),
        )
        .await;
    let bob_pending = f.create_pending_one_off_action(&bob).await;
    let (bob_plan_id, bob_unknown_action) = f.create_approved_plan_with_unknown_action(&bob).await;

    let complaint = resend_event(
        "email.complained",
        "2026-12-28T12:30:00Z",
        "resend-complaint-1",
        TEST_RESEND_FROM_DISPLAY,
        &["bob.c@example.invalid"],
        Some(bob_del_id),
        None,
        None,
    );
    assert_eq!(
        srv.post_resend("msg_complaint_1", &complaint)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({"ok": true, "outcome": "processed"})
    );

    let bob_suppressed: bool =
        sqlx::query_scalar("SELECT suppressed FROM contacts WHERE workspace_id = $1 AND id = $2")
            .bind(f.workspace_id)
            .bind(bob_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(bob_suppressed);
    let bob_supp_reason: String = sqlx::query_scalar(
        "SELECT reason FROM ses_suppressions WHERE workspace_id = $1 AND email = 'bob.c@example.invalid'",
    )
    .bind(f.workspace_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(bob_supp_reason, "complaint");
    let bob_del_st: String = sqlx::query_scalar(
        "SELECT status FROM broadcast_deliveries WHERE workspace_id = $1 AND id = $2",
    )
    .bind(f.workspace_id)
    .bind(bob_del_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(bob_del_st, "complained");
    let bob_pending_st: String =
        sqlx::query_scalar("SELECT status FROM actions WHERE workspace_id = $1 AND id = $2")
            .bind(f.workspace_id)
            .bind(bob_pending)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(bob_pending_st, "cancelled");
    let bob_unk_st: String =
        sqlx::query_scalar("SELECT status FROM actions WHERE workspace_id = $1 AND id = $2")
            .bind(f.workspace_id)
            .bind(bob_unknown_action)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(bob_unk_st, "unknown");
    let bob_plan_st: String =
        sqlx::query_scalar("SELECT status FROM outreach_plans WHERE workspace_id = $1 AND id = $2")
            .bind(f.workspace_id)
            .bind(bob_plan_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(bob_plan_st, "stopped");

    // A later "not-spam" complaint feedback MUST NOT unsuppress or resubscribe Bob.
    let not_spam = resend_event(
        "email.complained",
        "2026-12-28T12:35:00Z",
        "resend-complaint-1",
        TEST_RESEND_FROM_BARE,
        &["bob.c@example.invalid"],
        Some(bob_del_id),
        None,
        Some(json!({"complaint": {"feedbackType": "not-spam"}})),
    );
    assert_eq!(
        srv.post_resend("msg_not_spam_1", &not_spam)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({"ok": true, "outcome": "processed"})
    );
    let bob_still_suppressed: bool =
        sqlx::query_scalar("SELECT suppressed FROM contacts WHERE workspace_id = $1 AND id = $2")
            .bind(f.workspace_id)
            .bind(bob_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(bob_still_suppressed);
    let bob_still_unsub: bool = sqlx::query_scalar(
        "SELECT subscribed FROM subscriptions WHERE workspace_id = $1 AND contact_id = $2 AND topic = 'weekly'",
    )
    .bind(f.workspace_id)
    .bind(bob_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(!bob_still_unsub);

    // --- Part C: Real Resend email.suppressed (no message_id, blocks delivery and suppresses contact) ---
    let sam = f.person("Sam Suppressed", "sam.s@example.invalid").await;
    let sam_id: Uuid = sam["id"].as_str().unwrap().parse().unwrap();
    f.subscribe(sam_id, "weekly").await;
    f.subscribe(sam_id, "product_updates").await;
    let (sam_del_id, _) = f
        .insert_delivery(
            sam_id,
            weekly_ed,
            "sam.s@example.invalid",
            "weekly",
            "accepted",
            Some("bf6a7576-c02d-4585-8b0e-8c936091884c"),
        )
        .await;
    let sam_pending = f.create_pending_one_off_action(&sam).await;
    let (sam_plan_id, sam_unknown_action) = f.create_approved_plan_with_unknown_action(&sam).await;

    let suppressed_ev = resend_event(
        "email.suppressed",
        "2026-12-28T12:36:00Z",
        "bf6a7576-c02d-4585-8b0e-8c936091884c",
        TEST_RESEND_FROM_DISPLAY,
        &["sam.s@example.invalid"],
        Some(sam_del_id),
        Some(f.workspace_id),
        None,
    );
    assert_eq!(
        srv.post_resend("msg_suppressed_1", &suppressed_ev)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({"ok": true, "outcome": "processed"})
    );

    let sam_del_st: String = sqlx::query_scalar(
        "SELECT status FROM broadcast_deliveries WHERE workspace_id = $1 AND id = $2",
    )
    .bind(f.workspace_id)
    .bind(sam_del_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(sam_del_st, "blocked");

    let sam_suppressed: bool =
        sqlx::query_scalar("SELECT suppressed FROM contacts WHERE workspace_id = $1 AND id = $2")
            .bind(f.workspace_id)
            .bind(sam_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(sam_suppressed);

    let (sam_ledger_reason, sam_bounce_subtype): (String, Option<String>) = sqlx::query_as(
        "SELECT reason, bounce_subtype FROM ses_suppressions WHERE workspace_id = $1 AND email = 'sam.s@example.invalid'",
    )
    .bind(f.workspace_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(sam_ledger_reason, "hard_bounce");
    assert_eq!(sam_bounce_subtype.as_deref(), Some("Suppressed"));

    let sam_active_subs: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM subscriptions WHERE workspace_id = $1 AND contact_id = $2 AND subscribed",
    )
    .bind(f.workspace_id)
    .bind(sam_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(sam_active_subs, 0);

    let sam_pending_st: String =
        sqlx::query_scalar("SELECT status FROM actions WHERE workspace_id = $1 AND id = $2")
            .bind(f.workspace_id)
            .bind(sam_pending)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(sam_pending_st, "cancelled");

    let sam_unk_st: String =
        sqlx::query_scalar("SELECT status FROM actions WHERE workspace_id = $1 AND id = $2")
            .bind(f.workspace_id)
            .bind(sam_unknown_action)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(sam_unk_st, "unknown");

    let sam_plan_st: String =
        sqlx::query_scalar("SELECT status FROM outreach_plans WHERE workspace_id = $1 AND id = $2")
            .bind(f.workspace_id)
            .bind(sam_plan_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(sam_plan_st, "stopped");

    // Replay of email.suppressed under a fresh svix-id deduplicates cleanly.
    assert_eq!(
        srv.post_resend("msg_suppressed_1_replay", &suppressed_ev)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({"ok": true, "outcome": "duplicate"})
    );
}

#[sqlx::test]
async fn resend_late_feedback_race_recovery_recipient_change_and_isolation(db: PgPool) {
    let f = Fixture::new(&db, "Main Workspace").await;
    let other_ws = Fixture::new(&db, "Isolated Workspace").await;
    let srv = TestServer::start(router_with_config(db.clone(), f.full_config())).await;

    let ed = f.create_edition("weekly", "Weekly #5").await;

    // 1. Late Delivery/Open/Failed after unsubscribed never regress status or resubscribe.
    let eve = f.person("Eve Late", "eve@example.invalid").await;
    let eve_id: Uuid = eve["id"].as_str().unwrap().parse().unwrap();
    let (eve_del_id, eve_tok) = f
        .insert_delivery(
            eve_id,
            ed,
            "eve@example.invalid",
            "weekly",
            "accepted",
            Some("resend-eve-1"),
        )
        .await;
    f.subscribe(eve_id, "weekly").await;
    assert_eq!(
        srv.post_unsub(
            &format!("/unsubscribe/{eve_tok}"),
            "List-Unsubscribe=One-Click"
        )
        .await
        .status(),
        StatusCode::OK
    );

    let late_delivery = resend_event(
        "email.delivered",
        "2026-12-28T12:40:00Z",
        "resend-eve-1",
        TEST_RESEND_FROM_BARE,
        &["eve@example.invalid"],
        Some(eve_del_id),
        None,
        None,
    );
    assert_eq!(
        srv.post_resend("msg_eve_late_del", &late_delivery)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({"ok": true, "outcome": "processed"})
    );
    let late_open = resend_event(
        "email.opened",
        "2026-12-28T12:41:00Z",
        "resend-eve-1",
        TEST_RESEND_FROM_BARE,
        &["eve@example.invalid"],
        Some(eve_del_id),
        None,
        None,
    );
    assert_eq!(
        srv.post_resend("msg_eve_late_open", &late_open)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({"ok": true, "outcome": "processed"})
    );
    let late_failed = resend_event(
        "email.failed",
        "2026-12-28T12:41:30Z",
        "resend-eve-1",
        TEST_RESEND_FROM_BARE,
        &["eve@example.invalid"],
        Some(eve_del_id),
        None,
        Some(json!({"failed": {"reason": "late_error"}})),
    );
    assert_eq!(
        srv.post_resend("msg_eve_late_failed", &late_failed)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({"ok": true, "outcome": "processed"})
    );
    let (eve_st, eve_opened): (String, Option<DateTime<Utc>>) = sqlx::query_as(
        "SELECT status, opened_at FROM broadcast_deliveries WHERE workspace_id = $1 AND id = $2",
    )
    .bind(f.workspace_id)
    .bind(eve_del_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(eve_st, "unsubscribed");
    assert!(eve_opened.is_some());
    let eve_sub: bool = sqlx::query_scalar(
        "SELECT subscribed FROM subscriptions WHERE workspace_id = $1 AND contact_id = $2 AND topic = 'weekly'",
    )
    .bind(f.workspace_id)
    .bind(eve_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(!eve_sub, "late feedback must never resubscribe");

    // 2. Timeout recovery on `unknown` broadcast delivery: Open backfills provider_message_id
    //    while preserving `unknown`; Delivery resolves `unknown` -> `delivered`.
    let frank = f.person("Frank Unknown", "frank@example.invalid").await;
    let frank_id: Uuid = frank["id"].as_str().unwrap().parse().unwrap();
    let (frank_del_id, _) = f
        .insert_delivery(
            frank_id,
            ed,
            "frank@example.invalid",
            "weekly",
            "unknown",
            None,
        )
        .await;
    let frank_open = resend_event(
        "email.opened",
        "2026-12-28T12:42:00Z",
        "resend-frank-recovered",
        TEST_RESEND_FROM_BARE,
        &["frank@example.invalid"],
        Some(frank_del_id),
        None,
        None,
    );
    assert_eq!(
        srv.post_resend("msg_frank_open", &frank_open)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({"ok": true, "outcome": "processed"})
    );
    let (frank_st, frank_mid): (String, Option<String>) = sqlx::query_as(
        "SELECT status, provider_message_id FROM broadcast_deliveries WHERE workspace_id = $1 AND id = $2",
    )
    .bind(f.workspace_id)
    .bind(frank_del_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(frank_st, "unknown");
    assert_eq!(frank_mid.as_deref(), Some("resend-frank-recovered"));

    let frank_del = resend_event(
        "email.delivered",
        "2026-12-28T12:41:50Z",
        "resend-frank-recovered",
        TEST_RESEND_FROM_BARE,
        &["frank@example.invalid"],
        Some(frank_del_id),
        None,
        None,
    );
    assert_eq!(
        srv.post_resend("msg_frank_del", &frank_del)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({"ok": true, "outcome": "processed"})
    );
    let frank_st_after: String = sqlx::query_scalar(
        "SELECT status FROM broadcast_deliveries WHERE workspace_id = $1 AND id = $2",
    )
    .bind(f.workspace_id)
    .bind(frank_del_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(frank_st_after, "delivered");

    // 3. Recipient changed before late Permanent bounce: suppresses old email in ses_suppressions,
    //    marks old delivery bounced, does NOT suppress the contact's new email.
    let grace = f.person("Grace Moved", "grace.old@example.invalid").await;
    let grace_id: Uuid = grace["id"].as_str().unwrap().parse().unwrap();
    let (grace_del_id, _) = f
        .insert_delivery(
            grace_id,
            ed,
            "grace.old@example.invalid",
            "weekly",
            "delivered",
            Some("resend-grace-old"),
        )
        .await;
    f.own(
        "contact_update",
        json!({"id": grace_id, "version": grace["version"], "email": "grace.new@example.invalid"}),
    )
    .await;
    let grace_bounce = resend_event(
        "email.bounced",
        "2026-12-28T12:45:00Z",
        "resend-grace-old",
        TEST_RESEND_FROM_DISPLAY,
        &["grace.old@example.invalid"],
        Some(grace_del_id),
        None,
        Some(json!({
            "bounce": {
                "type": "Permanent",
                "subType": "NoEmail",
                "message": "Address no longer exists.",
            }
        })),
    );
    assert_eq!(
        srv.post_resend("msg_grace_bounce", &grace_bounce)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({"ok": true, "outcome": "processed"})
    );
    let grace_suppressed: bool =
        sqlx::query_scalar("SELECT suppressed FROM contacts WHERE workspace_id = $1 AND id = $2")
            .bind(f.workspace_id)
            .bind(grace_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(
        !grace_suppressed,
        "new email must not be suppressed by old email bounce"
    );
    let old_addr_suppressed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM ses_suppressions WHERE workspace_id = $1 AND email = 'grace.old@example.invalid')",
    )
    .bind(f.workspace_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(old_addr_suppressed);

    // 4. Conflict detection: comet_delivery_id points to delivery with different provider_message_id.
    let conflict_ev = resend_event(
        "email.bounced",
        "2026-12-28T12:46:00Z",
        "resend-different-mid",
        TEST_RESEND_FROM_BARE,
        &["frank@example.invalid"],
        Some(frank_del_id),
        None,
        Some(json!({
            "bounce": {
                "type": "Permanent",
                "subType": "NoEmail",
            }
        })),
    );
    assert_eq!(
        srv.post_resend("msg_conflict_1", &conflict_ev)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({"ok": true, "outcome": "unmatched"})
    );
    let frank_still_unsuppressed: bool =
        sqlx::query_scalar("SELECT suppressed FROM contacts WHERE workspace_id = $1 AND id = $2")
            .bind(f.workspace_id)
            .bind(frank_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(!frank_still_unsuppressed);

    // 5. Cross-workspace isolation: delivery in other_ws (and mismatched workspace tag) is strictly ignored.
    let other_p = other_ws
        .person("Other Recip", "other.r@example.invalid")
        .await;
    let other_p_id: Uuid = other_p["id"].as_str().unwrap().parse().unwrap();
    let other_ed = other_ws.create_edition("weekly", "Other Issue").await;
    let (other_del_id, _) = other_ws
        .insert_delivery(
            other_p_id,
            other_ed,
            "other.r@example.invalid",
            "weekly",
            "accepted",
            Some("resend-other-ws-bounce"),
        )
        .await;
    let cross_ws_ev = resend_event(
        "email.bounced",
        "2026-12-28T12:47:00Z",
        "resend-other-ws-bounce",
        TEST_RESEND_FROM_BARE,
        &["other.r@example.invalid"],
        Some(other_del_id),
        None,
        Some(json!({
            "bounce": {
                "type": "Permanent",
                "subType": "NoEmail",
            }
        })),
    );
    assert_eq!(
        srv.post_resend("msg_cross_ws", &cross_ws_ev)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({"ok": true, "outcome": "ignored"})
    );
    let other_still_accepted: String = sqlx::query_scalar(
        "SELECT status FROM broadcast_deliveries WHERE workspace_id = $1 AND id = $2",
    )
    .bind(other_ws.workspace_id)
    .bind(other_del_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(other_still_accepted, "accepted");

    let wrong_ws_tag = resend_event(
        "email.delivered",
        "2026-12-28T12:47:30Z",
        "resend-wrong-ws-tag",
        TEST_RESEND_FROM_BARE,
        &["frank@example.invalid"],
        Some(frank_del_id),
        Some(other_ws.workspace_id),
        None,
    );
    assert_eq!(
        srv.post_resend("msg_wrong_ws_tag", &wrong_ws_tag)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({"ok": true, "outcome": "ignored"})
    );

    // 6. Unmatched-to-matched promotion on Svix retry once broadcast_deliveries row appears.
    let heidi = f.person("Heidi Race", "heidi@example.invalid").await;
    let heidi_id: Uuid = heidi["id"].as_str().unwrap().parse().unwrap();
    let race_delivery_id = Uuid::new_v4();
    let race_ev = resend_event(
        "email.delivered",
        "2026-12-28T12:48:00Z",
        "resend-race-mid",
        TEST_RESEND_FROM_BARE,
        &["heidi@example.invalid"],
        Some(race_delivery_id),
        None,
        None,
    );
    assert_eq!(
        srv.post_resend("msg_race_retry", &race_ev)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({"ok": true, "outcome": "unmatched"})
    );
    // Retry while still missing suppresses duplicate unmatched spam.
    assert_eq!(
        srv.post_resend("msg_race_retry", &race_ev)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({"ok": true, "outcome": "duplicate"})
    );
    // Now insert the delivery row (simulating delayed worker commit) and retry the same Svix event.
    sqlx::query(
        "INSERT INTO broadcast_deliveries( \
            workspace_id, id, contact_id, edition_id, recipient, topic, status, \
            provider_message_id, unsub_token, opened_at, clicked_at, contact_version, subscription_updated_at \
         ) VALUES($1, $2, $3, $4, 'heidi@example.invalid', 'weekly', 'pending', NULL, gen_random_uuid(), NULL, NULL, 1, now())",
    )
    .bind(f.workspace_id)
    .bind(race_delivery_id)
    .bind(heidi_id)
    .bind(ed)
    .execute(&db)
    .await
    .unwrap();

    assert_eq!(
        srv.post_resend("msg_race_retry", &race_ev)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({"ok": true, "outcome": "processed"})
    );
    let (heidi_st, heidi_mid): (String, Option<String>) = sqlx::query_as(
        "SELECT status, provider_message_id FROM broadcast_deliveries WHERE workspace_id = $1 AND id = $2",
    )
    .bind(f.workspace_id)
    .bind(race_delivery_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(heidi_st, "delivered");
    assert_eq!(heidi_mid.as_deref(), Some("resend-race-mid"));

    // 7. In-flight dispatching race: Permanent bounce arriving before worker commits provider_message_id
    //    backfills provider_message_id, clears lease, transitions to bounced, and suppresses contact.
    let ivan = f.person("Ivan Early Bounce", "ivan@example.invalid").await;
    let ivan_id: Uuid = ivan["id"].as_str().unwrap().parse().unwrap();
    f.subscribe(ivan_id, "weekly").await;
    let (ivan_del_id, _) = f
        .insert_delivery(
            ivan_id,
            ed,
            "ivan@example.invalid",
            "weekly",
            "dispatching",
            None,
        )
        .await;
    let early_bounce = resend_event(
        "email.bounced",
        "2026-12-28T12:49:00Z",
        "resend-ivan-early",
        TEST_RESEND_FROM_DISPLAY,
        &["ivan@example.invalid"],
        Some(ivan_del_id),
        Some(f.workspace_id),
        Some(json!({
            "bounce": {
                "type": "Permanent",
                "subType": "General",
                "message": "Permanent delivery failure.",
            }
        })),
    );
    assert_eq!(
        srv.post_resend("msg_ivan_early", &early_bounce)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({"ok": true, "outcome": "processed"})
    );
    let (ivan_st, ivan_mid): (String, Option<String>) = sqlx::query_as(
        "SELECT status, provider_message_id FROM broadcast_deliveries WHERE workspace_id = $1 AND id = $2",
    )
    .bind(f.workspace_id)
    .bind(ivan_del_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(ivan_st, "bounced");
    assert_eq!(ivan_mid.as_deref(), Some("resend-ivan-early"));
    let ivan_suppressed: bool =
        sqlx::query_scalar("SELECT suppressed FROM contacts WHERE workspace_id = $1 AND id = $2")
            .bind(f.workspace_id)
            .bind(ivan_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(ivan_suppressed);
    // Replay deduplicates cleanly on same and fresh svix-id.
    assert_eq!(
        srv.post_resend("msg_ivan_early", &early_bounce)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({"ok": true, "outcome": "duplicate"})
    );
    assert_eq!(
        srv.post_resend("msg_ivan_early_fresh", &early_bounce)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({"ok": true, "outcome": "duplicate"})
    );

    // 8. Unrelated event for unknown email_id and stranger address causes zero contact pollution.
    let contacts_before: i64 =
        sqlx::query_scalar("SELECT count(*) FROM contacts WHERE workspace_id = $1")
            .bind(f.workspace_id)
            .fetch_one(&db)
            .await
            .unwrap();
    let timeline_before = f.event_count().await;
    let stranger_ev = resend_event(
        "email.bounced",
        "2026-12-28T12:50:00Z",
        "resend-unknown-stranger",
        TEST_RESEND_FROM_BARE,
        &["stranger@example.invalid"],
        None,
        None,
        Some(json!({
            "bounce": {
                "type": "Permanent",
                "subType": "NoEmail",
            }
        })),
    );
    assert_eq!(
        srv.post_resend("msg_stranger_1", &stranger_ev)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({"ok": true, "outcome": "ignored"})
    );
    assert_eq!(timeline_before, f.event_count().await);
    let stored: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ses_events WHERE eventbridge_id='msg_stranger_1'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(stored, 0);
    let contacts_after: i64 =
        sqlx::query_scalar("SELECT count(*) FROM contacts WHERE workspace_id = $1")
            .bind(f.workspace_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(contacts_after, contacts_before);
    let stranger_supp: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM ses_suppressions WHERE workspace_id = $1 AND email = 'stranger@example.invalid'",
    )
    .bind(f.workspace_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(stranger_supp, 0);
}

#[sqlx::test]
async fn multi_tenant_webhook_attribution_colliding_events_suppression_and_unsubscribe(db: PgPool) {
    use std::collections::HashMap;

    let tenant_a = Fixture::new(&db, "Tenant A").await;
    let tenant_b = Fixture::new(&db, "Tenant B").await;
    let tenant_unverified = Fixture::new(&db, "Tenant Unverified").await;
    let tenant_unknown = Fixture::new(&db, "Tenant Unknown").await;

    // Verified domains for Tenant A and Tenant B; local draft only for Tenant Unverified.
    sqlx::query(
        "INSERT INTO workspace_sender_domains(workspace_id, domain, from_address, status, provider_domain_id, records, reserved, updated_by, verified_at, last_checked_at)
         VALUES ($1, 'mail.a.example.invalid', 'news@mail.a.example.invalid', 'verified', $2, '[]'::jsonb, true, $3, now(), now()),
                ($4, 'mail.b.example.invalid', 'updates@mail.b.example.invalid', 'verified', $5, '[]'::jsonb, true, $6, now(), now()),
                ($7, 'mail.draft.example.invalid', 'draft@mail.draft.example.invalid', 'draft', NULL, '[]'::jsonb, false, $8, NULL, NULL)",
    )
    .bind(tenant_a.workspace_id)
    .bind(Uuid::new_v4().hyphenated().to_string())
    .bind(tenant_a.owner.id)
    .bind(tenant_b.workspace_id)
    .bind(Uuid::new_v4().hyphenated().to_string())
    .bind(tenant_b.owner.id)
    .bind(tenant_unverified.workspace_id)
    .bind(tenant_unverified.owner.id)
    .execute(&db)
    .await
    .unwrap();

    let tenants_json = json!({
        tenant_a.workspace_id.to_string(): {
            "enabled": true,
            "api_key_ref": "env:COMET_RESEND_KEY_A",
            "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_A",
            "domain": "mail.a.example.invalid",
            "require_verified_domain": true
        },
        tenant_b.workspace_id.to_string(): {
            "enabled": true,
            "api_key_ref": "env:COMET_RESEND_KEY_B",
            "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_B",
            "from": "updates@mail.b.example.invalid",
            "require_verified_domain": true
        },
        tenant_unverified.workspace_id.to_string(): {
            "enabled": true,
            "api_key_ref": "env:COMET_RESEND_KEY_U",
            "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_U",
            "domain": "mail.draft.example.invalid",
            "require_verified_domain": true
        }
    })
    .to_string();

    let env = HashMap::from([
        (
            "COMET_RESEND_FROM".to_owned(),
            "login@platform.example.invalid".to_owned(),
        ),
        ("COMET_RESEND_TENANTS".to_owned(), tenants_json),
        (
            "COMET_RESEND_KEY_A".to_owned(),
            "re_fictional_key_a_0001".to_owned(),
        ),
        (
            "COMET_RESEND_KEY_B".to_owned(),
            "re_fictional_key_b_0002".to_owned(),
        ),
        (
            "COMET_RESEND_KEY_U".to_owned(),
            "re_fictional_key_u_0003".to_owned(),
        ),
        (
            "COMET_RESEND_WEBHOOK_A".to_owned(),
            TEST_WEBHOOK_SECRET.to_owned(),
        ),
        (
            "COMET_RESEND_WEBHOOK_B".to_owned(),
            TEST_WEBHOOK_SECRET_ALT.to_owned(),
        ),
        (
            "COMET_RESEND_WEBHOOK_U".to_owned(),
            TEST_WEBHOOK_SECRET_16.to_owned(),
        ),
    ]);
    let cfg = ResendEventsConfig::from_lookup(|k| env.get(k).cloned());
    assert!(cfg.webhook_ready_for(tenant_a.workspace_id));
    assert!(cfg.webhook_ready_for(tenant_b.workspace_id));
    assert!(!cfg.webhook_ready_for(tenant_unknown.workspace_id));

    let dbg = format!("{cfg:?}");
    assert!(!dbg.contains(TEST_WEBHOOK_SECRET));
    assert!(!dbg.contains(TEST_WEBHOOK_SECRET_ALT));
    assert!(!dbg.contains(TEST_WEBHOOK_SECRET_16));
    assert!(dbg.contains("[REDACTED]"));

    let srv = TestServer::start(router_with_config(db.clone(), cfg)).await;
    let now_ts = Utc::now().timestamp();

    // Shared subscriber email across Tenant A, Tenant B, and Tenant Unknown.
    let shared_email = "shared@reader.example.invalid";
    let a_contact = tenant_a.person("Shared A", shared_email).await;
    let a_cid: Uuid = a_contact["id"].as_str().unwrap().parse().unwrap();
    tenant_a.subscribe(a_cid, "weekly").await;
    let a_ed = tenant_a.create_edition("weekly", "A Issue 1").await;

    let b_contact = tenant_b.person("Shared B", shared_email).await;
    let b_cid: Uuid = b_contact["id"].as_str().unwrap().parse().unwrap();
    tenant_b.subscribe(b_cid, "weekly").await;
    let b_ed = tenant_b.create_edition("weekly", "B Issue 1").await;

    let u_contact = tenant_unknown.person("Shared U", shared_email).await;
    let u_cid: Uuid = u_contact["id"].as_str().unwrap().parse().unwrap();
    tenant_unknown.subscribe(u_cid, "weekly").await;
    let u_ed = tenant_unknown.create_edition("weekly", "U Issue 1").await;

    let colliding_mid = "49a3999c-0ce1-4ea6-ab68-afcd6dc2e794";
    let (del_a, _tok_a) = tenant_a
        .insert_delivery(
            a_cid,
            a_ed,
            shared_email,
            "weekly",
            "accepted",
            Some(colliding_mid),
        )
        .await;
    let (del_b, tok_b) = tenant_b
        .insert_delivery(
            b_cid,
            b_ed,
            shared_email,
            "weekly",
            "accepted",
            Some(colliding_mid),
        )
        .await;
    let (_del_u, tok_u) = tenant_unknown
        .insert_delivery(
            u_cid,
            u_ed,
            shared_email,
            "weekly",
            "delivered",
            Some(colliding_mid),
        )
        .await;

    // 1. Rejection of unknown, malformed, unverified, and wrong-secret workspace webhooks.
    let dummy_ev = resend_event(
        "email.delivered",
        "2026-12-28T13:00:00Z",
        colliding_mid,
        "draft@mail.draft.example.invalid",
        &[shared_email],
        None,
        None,
        None,
    );
    assert_eq!(
        srv.post_resend_path_signed(
            "/webhooks/resend/not-a-uuid",
            TEST_WEBHOOK_SECRET,
            "msg_bad_ws",
            now_ts,
            &dummy_ev,
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        srv.post_resend_path_signed(
            &format!("/webhooks/resend/{}", tenant_unknown.workspace_id),
            TEST_WEBHOOK_SECRET,
            "msg_unk_ws",
            now_ts,
            &dummy_ev,
        )
        .await
        .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        srv.post_resend_path_signed(
            &format!("/webhooks/resend/{}", tenant_unverified.workspace_id),
            TEST_WEBHOOK_SECRET_16,
            "msg_unverified_ws",
            now_ts,
            &dummy_ev,
        )
        .await
        .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    // Signing with Tenant A's secret against Tenant B's workspace endpoint -> 401.
    assert_eq!(
        srv.post_resend_path_signed(
            &format!("/webhooks/resend/{}", tenant_b.workspace_id),
            TEST_WEBHOOK_SECRET,
            "msg_wrong_tenant_secret",
            now_ts,
            &dummy_ev,
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );

    // Signing with Tenant A's secret on shared /webhooks/resend while spoofing Tenant B's from/delivery -> ignored.
    let spoof_b_with_a_key = resend_event(
        "email.bounced",
        "2026-12-28T13:00:01Z",
        colliding_mid,
        "updates@mail.b.example.invalid",
        &[shared_email],
        Some(del_b),
        Some(tenant_b.workspace_id),
        Some(json!({"bounce": {"type": "Permanent", "subType": "NoEmail"}})),
    );
    let spoof_resp = srv
        .post_resend_signed(
            TEST_WEBHOOK_SECRET,
            "msg_spoof_b",
            now_ts,
            &spoof_b_with_a_key,
        )
        .await;
    assert_eq!(spoof_resp.status(), StatusCode::OK);
    assert_eq!(
        spoof_resp.json::<Value>().await.unwrap()["outcome"],
        "ignored"
    );

    // Transactional platform auth mail webhook on shared endpoint is ignored with zero retention.
    let platform_auth_ev = resend_event(
        "email.delivered",
        "2026-12-28T13:00:02Z",
        "11111111-1111-4111-8111-111111111111",
        "Harksome <login@platform.example.invalid>",
        &[shared_email],
        None,
        None,
        None,
    );
    let auth_ev_resp = srv
        .post_resend_signed(
            TEST_WEBHOOK_SECRET,
            "msg_platform_auth",
            now_ts,
            &platform_auth_ev,
        )
        .await;
    assert_eq!(auth_ev_resp.status(), StatusCode::OK);
    assert_eq!(
        auth_ev_resp.json::<Value>().await.unwrap()["outcome"],
        "ignored"
    );

    // Cross-tenant delivery ID spoof inside Tenant A's authorized sender -> ignored, Tenant B untouched.
    let cross_delivery_ev = resend_event(
        "email.bounced",
        "2026-12-28T13:00:03Z",
        colliding_mid,
        "news@mail.a.example.invalid",
        &[shared_email],
        Some(del_b),
        None,
        Some(json!({"bounce": {"type": "Permanent", "subType": "NoEmail"}})),
    );
    let cross_del_resp = srv
        .post_resend_path_signed(
            &format!("/webhooks/resend/{}", tenant_a.workspace_id),
            TEST_WEBHOOK_SECRET,
            "msg_cross_del",
            now_ts,
            &cross_delivery_ev,
        )
        .await;
    assert_eq!(cross_del_resp.status(), StatusCode::OK);
    assert_eq!(
        cross_del_resp.json::<Value>().await.unwrap()["outcome"],
        "ignored"
    );

    // 2. Colliding svix-id + colliding email_id + colliding recipient email across Tenant A and Tenant B.
    let colliding_svix_id = "msg_colliding_svix_001";
    let bounce_a = resend_event(
        "email.bounced",
        "2026-12-28T13:01:00Z",
        colliding_mid,
        "Alpha <news@mail.a.example.invalid>",
        &[shared_email],
        Some(del_a),
        Some(tenant_a.workspace_id),
        Some(json!({"bounce": {"type": "Permanent", "subType": "NoEmail"}})),
    );
    let resp_a = srv
        .post_resend_signed(TEST_WEBHOOK_SECRET, colliding_svix_id, now_ts, &bounce_a)
        .await;
    assert_eq!(resp_a.status(), StatusCode::OK);
    assert_eq!(
        resp_a.json::<Value>().await.unwrap()["outcome"],
        "processed"
    );

    // Verify Tenant A is suppressed while Tenant B is completely untouched.
    let a_suppressed: bool =
        sqlx::query_scalar("SELECT suppressed FROM contacts WHERE workspace_id = $1 AND id = $2")
            .bind(tenant_a.workspace_id)
            .bind(a_cid)
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(a_suppressed);
    let b_suppressed: bool =
        sqlx::query_scalar("SELECT suppressed FROM contacts WHERE workspace_id = $1 AND id = $2")
            .bind(tenant_b.workspace_id)
            .bind(b_cid)
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(!b_suppressed);
    let b_supp_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM ses_suppressions WHERE workspace_id = $1 AND email = $2",
    )
    .bind(tenant_b.workspace_id)
    .bind(shared_email)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(b_supp_count, 0);

    // Tenant B receives an event with the EXACT SAME svix-id, email_id, and recipient email!
    let delivered_b = resend_event(
        "email.delivered",
        "2026-12-28T13:01:05Z",
        colliding_mid,
        "Beta <updates@mail.b.example.invalid>",
        &[shared_email],
        Some(del_b),
        Some(tenant_b.workspace_id),
        None,
    );
    let resp_b = srv
        .post_resend_path_signed(
            &format!("/webhooks/resend/{}", tenant_b.workspace_id),
            TEST_WEBHOOK_SECRET_ALT,
            colliding_svix_id,
            now_ts,
            &delivered_b,
        )
        .await;
    assert_eq!(resp_b.status(), StatusCode::OK);
    assert_eq!(
        resp_b.json::<Value>().await.unwrap()["outcome"],
        "processed",
        "colliding svix-id and email_id from another tenant must not suppress Tenant B"
    );

    let b_del_status: String = sqlx::query_scalar(
        "SELECT status FROM broadcast_deliveries WHERE workspace_id = $1 AND id = $2",
    )
    .bind(tenant_b.workspace_id)
    .bind(del_b)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(b_del_status, "delivered");

    // Replays for each tenant still deduplicate cleanly within that tenant.
    assert_eq!(
        srv.post_resend_signed(TEST_WEBHOOK_SECRET, colliding_svix_id, now_ts, &bounce_a)
            .await
            .json::<Value>()
            .await
            .unwrap()["outcome"],
        "duplicate"
    );
    assert_eq!(
        srv.post_resend_path_signed(
            &format!("/webhooks/resend/{}", tenant_b.workspace_id),
            TEST_WEBHOOK_SECRET_ALT,
            colliding_svix_id,
            now_ts,
            &delivered_b,
        )
        .await
        .json::<Value>()
        .await
        .unwrap()["outcome"],
        "duplicate"
    );

    // 3. Backfilling a colliding provider_message_id on NULL rows works independently per tenant.
    let a_p2 = tenant_a
        .person("Backfill A", "bf@reader.example.invalid")
        .await;
    let a_p2_id: Uuid = a_p2["id"].as_str().unwrap().parse().unwrap();
    let b_p2 = tenant_b
        .person("Backfill B", "bf@reader.example.invalid")
        .await;
    let b_p2_id: Uuid = b_p2["id"].as_str().unwrap().parse().unwrap();
    let (bf_a, _) = tenant_a
        .insert_delivery(
            a_p2_id,
            a_ed,
            "bf@reader.example.invalid",
            "weekly",
            "dispatching",
            None,
        )
        .await;
    let (bf_b, _) = tenant_b
        .insert_delivery(
            b_p2_id,
            b_ed,
            "bf@reader.example.invalid",
            "weekly",
            "dispatching",
            None,
        )
        .await;
    let backfill_mid = "8f1e6c24-31b5-4c9a-9e0d-2b7a6f4c1e88";
    let bf_ev_a = resend_event(
        "email.delivered",
        "2026-12-28T13:02:00Z",
        backfill_mid,
        "news@mail.a.example.invalid",
        &["bf@reader.example.invalid"],
        Some(bf_a),
        Some(tenant_a.workspace_id),
        None,
    );
    let bf_ev_b = resend_event(
        "email.delivered",
        "2026-12-28T13:02:00Z",
        backfill_mid,
        "updates@mail.b.example.invalid",
        &["bf@reader.example.invalid"],
        Some(bf_b),
        Some(tenant_b.workspace_id),
        None,
    );
    assert_eq!(
        srv.post_resend_signed(TEST_WEBHOOK_SECRET, "msg_bf_collide", now_ts, &bf_ev_a)
            .await
            .json::<Value>()
            .await
            .unwrap()["outcome"],
        "processed"
    );
    assert_eq!(
        srv.post_resend_signed(TEST_WEBHOOK_SECRET_ALT, "msg_bf_collide", now_ts, &bf_ev_b)
            .await
            .json::<Value>()
            .await
            .unwrap()["outcome"],
        "processed"
    );

    // 4. Multi-tenant one-click unsubscribe isolates Tenant B and refuses unknown workspace without oracle.
    let unsub_b = srv
        .post_unsub(
            &format!("/unsubscribe/{tok_b}"),
            "List-Unsubscribe=One-Click",
        )
        .await;
    assert_eq!(unsub_b.status(), StatusCode::OK);
    let b_sub_after: bool = sqlx::query_scalar(
        "SELECT subscribed FROM subscriptions WHERE workspace_id = $1 AND contact_id = $2 AND topic = 'weekly'",
    )
    .bind(tenant_b.workspace_id)
    .bind(b_cid)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(!b_sub_after);

    let unsub_u = srv
        .post_unsub(
            &format!("/unsubscribe/{tok_u}"),
            "List-Unsubscribe=One-Click",
        )
        .await;
    assert_eq!(unsub_u.status(), StatusCode::OK);
    let u_sub_after: bool = sqlx::query_scalar(
        "SELECT subscribed FROM subscriptions WHERE workspace_id = $1 AND contact_id = $2 AND topic = 'weekly'",
    )
    .bind(tenant_unknown.workspace_id)
    .bind(u_cid)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(
        u_sub_after,
        "unconfigured workspace unsubscribe must not mutate DB"
    );

    // 5. Shared Resend account secret on /webhooks/resend attributes cleanly by verified sending domain.
    let shared_secret_tenants = json!({
        tenant_a.workspace_id.to_string(): {
            "enabled": true,
            "api_key_ref": "env:COMET_RESEND_KEY_A",
            "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_SHARED",
            "domain": "mail.a.example.invalid",
            "require_verified_domain": true
        },
        tenant_b.workspace_id.to_string(): {
            "enabled": true,
            "api_key_ref": "env:COMET_RESEND_KEY_B",
            "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_SHARED",
            "domain": "mail.b.example.invalid",
            "require_verified_domain": true
        }
    })
    .to_string();
    let shared_env = HashMap::from([
        (
            "COMET_RESEND_FROM".to_owned(),
            "login@platform.example.invalid".to_owned(),
        ),
        ("COMET_RESEND_TENANTS".to_owned(), shared_secret_tenants),
        (
            "COMET_RESEND_KEY_A".to_owned(),
            "re_fictional_key_a_0001".to_owned(),
        ),
        (
            "COMET_RESEND_KEY_B".to_owned(),
            "re_fictional_key_b_0002".to_owned(),
        ),
        (
            "COMET_RESEND_WEBHOOK_SHARED".to_owned(),
            TEST_WEBHOOK_SECRET.to_owned(),
        ),
    ]);
    let shared_cfg = ResendEventsConfig::from_lookup(|k| shared_env.get(k).cloned());
    let shared_srv = TestServer::start(router_with_config(db.clone(), shared_cfg)).await;

    let open_b = resend_event(
        "email.opened",
        "2026-12-28T13:05:00Z",
        colliding_mid,
        "updates@mail.b.example.invalid",
        &[shared_email],
        Some(del_b),
        Some(tenant_b.workspace_id),
        None,
    );
    assert_eq!(
        shared_srv
            .post_resend_signed(TEST_WEBHOOK_SECRET, "msg_shared_secret_b", now_ts, &open_b)
            .await
            .json::<Value>()
            .await
            .unwrap()["outcome"],
        "processed"
    );
    let b_opened: Option<DateTime<Utc>> = sqlx::query_scalar(
        "SELECT opened_at FROM broadcast_deliveries WHERE workspace_id = $1 AND id = $2",
    )
    .bind(tenant_b.workspace_id)
    .bind(del_b)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(b_opened.is_some());
    let a_opened: Option<DateTime<Utc>> = sqlx::query_scalar(
        "SELECT opened_at FROM broadcast_deliveries WHERE workspace_id = $1 AND id = $2",
    )
    .bind(tenant_a.workspace_id)
    .bind(del_a)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(a_opened.is_none());
}
