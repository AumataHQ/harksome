//! Focused disposable-DB tests for official Unipile v2 account status notifications,
//! v2 signature requirements, and v2 Hosted Auth success/error handlers (`POST` and `GET`).
use super::*;
use crate::Actor;
use crate::unipile::{
    ConnectStartOptions, ReconnectStartOptions, UnipileAccountService, UnipileConfig,
};
use axum::{
    extract::{Path, State},
    routing::get,
};
use chrono::Duration as ChronoDuration;
use hmac::{Hmac, Mac};
use std::collections::HashMap;
use std::sync::Mutex;

const V2_API_KEY: &str = "fictional-unipile-v2-cb-api-key";
const V2_STATUS_SECRET: &str = "fictional-v2-status-secret-00001";
const V2_HOSTED_SECRET: &str = "fictional-v2-hosted-secret-00001";
const V2_STATIC_AUTH: &str = "fictional-v1-static-auth-token-1";

#[derive(Default)]
struct V2ProviderState {
    accounts: HashMap<String, Value>,
    get_account_calls: usize,
    hosted_link_requests: Vec<Value>,
    next_id: u64,
}

struct V2FakeProvider {
    base_url: String,
    state: Arc<Mutex<V2ProviderState>>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for V2FakeProvider {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl V2FakeProvider {
    async fn start() -> Self {
        let state = Arc::new(Mutex::new(V2ProviderState::default()));
        let app = Router::new()
            .route("/api/v1/hosted/accounts/link", post(v2_fake_hosted_link))
            .route("/api/v1/accounts/{id}", get(v2_fake_get_account))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            base_url: format!("http://{addr}"),
            state,
            handle,
        }
    }

    fn env_lookup(&self, aliases: &[&str]) -> EnvLookup {
        let mut map = HashMap::new();
        for &alias in aliases {
            map.insert(format!("{alias}_API_KEY"), V2_API_KEY.to_owned());
            map.insert(format!("{alias}_DSN"), self.base_url.clone());
        }
        Arc::new(move |k| map.get(k).cloned())
    }

    fn client(&self) -> UnipileClient {
        let cfg = UnipileConfig::loopback_for_testing(&self.base_url, V2_API_KEY, None).unwrap();
        UnipileClient::new(cfg).unwrap()
    }

    fn last_state_token(&self) -> String {
        let s = self.state.lock().unwrap();
        s.hosted_link_requests.last().unwrap()["name"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn add_email_account(&self, id: &str, status: &str, mailbox: &str) {
        let mut s = self.state.lock().unwrap();
        s.accounts.insert(
            id.to_owned(),
            json!({
                "object": "Account",
                "id": id,
                "type": "GOOGLE_OAUTH",
                "name": mailbox,
                "sources": [{"id": format!("{id}_src"), "status": status}],
                "connection_params": {"mail": {"username": mailbox}}
            }),
        );
    }

    fn add_linkedin_account(&self, id: &str, status: &str, slug: &str, pid: &str) {
        let mut s = self.state.lock().unwrap();
        s.accounts.insert(
            id.to_owned(),
            json!({
                "object": "Account",
                "id": id,
                "type": "LINKEDIN",
                "name": slug,
                "sources": [{"id": format!("{id}_src"), "status": status}],
                "connection_params": {"im": {"publicIdentifier": slug, "id": pid}}
            }),
        );
    }
}

async fn v2_fake_hosted_link(
    State(state): State<Arc<Mutex<V2ProviderState>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if headers.get("x-api-key").and_then(|v| v.to_str().ok()) != Some(V2_API_KEY) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mut s = state.lock().unwrap();
    s.hosted_link_requests.push(body);
    s.next_id += 1;
    let tok = s.next_id;
    (
        StatusCode::OK,
        Json(json!({"object": "HostedAuthLink", "link": format!("http://127.0.0.1/v2-wizard/{tok}")})),
    )
        .into_response()
}

async fn v2_fake_get_account(
    State(state): State<Arc<Mutex<V2ProviderState>>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if headers.get("x-api-key").and_then(|v| v.to_str().ok()) != Some(V2_API_KEY) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mut s = state.lock().unwrap();
    s.get_account_calls += 1;
    let Some(acc) = s.accounts.get(&id).cloned() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"type": "errors/not_found"})),
        )
            .into_response();
    };
    (StatusCode::OK, Json(acc)).into_response()
}

struct V2Server {
    base_url: String,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for V2Server {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl V2Server {
    async fn start(db: PgPool, cfg: AccountCallbacksConfig, env_lookup: EnvLookup) -> Self {
        let app = router_with_env_lookup(db, cfg, env_lookup);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            base_url: format!("http://{addr}"),
            handle,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

fn sign_v2(secret: &str, ts: i64, raw_body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(ts.to_string().as_bytes());
    mac.update(b".");
    mac.update(raw_body);
    format!("t={ts},v0={}", hex::encode(mac.finalize().into_bytes()))
}

fn allowlist_json(entries: &[(Uuid, &[&str])]) -> String {
    let mut map = serde_json::Map::new();
    for &(ws, aliases) in entries {
        map.insert(ws.to_string(), json!(aliases));
    }
    Value::Object(map).to_string()
}

struct V2Ws {
    db: PgPool,
    workspace_id: Uuid,
    owner: Actor,
}

impl V2Ws {
    async fn new(db: &PgPool, name: &str) -> Self {
        let workspace_id: Uuid =
            sqlx::query_scalar("INSERT INTO workspaces(name) VALUES($1) RETURNING id")
                .bind(name)
                .fetch_one(db)
                .await
                .unwrap();
        let owner: Actor = sqlx::query_as(
            "INSERT INTO actors(workspace_id,name,key_hash,human,can_write,send_mode) VALUES($1,'Owner',$2,true,true,'deny') RETURNING id,workspace_id,name,human,can_write,can_publish,send_mode",
        )
        .bind(workspace_id)
        .bind(Uuid::new_v4().as_bytes().to_vec())
        .fetch_one(db)
        .await
        .unwrap();
        Self {
            db: db.clone(),
            workspace_id,
            owner,
        }
    }

    async fn create_sender(&self, channel: &str, address: &str, cred_ref: &str) -> Uuid {
        let key = Uuid::new_v4().to_string();
        let out = crate::crm::run(
            &self.db,
            &self.owner,
            "sender_save",
            json!({
                "name": format!("V2 {channel}"),
                "channel": channel,
                "address": address,
                "provider": "unipile",
                "credential_ref": cred_ref,
                "enabled": false
            }),
            Some(&key),
        )
        .await
        .unwrap();
        out["id"].as_str().unwrap().parse().unwrap()
    }
}

#[test]
fn v2_configs_require_hmac_signatures_while_preserving_v1() {
    let ws = Uuid::new_v4();
    let allowlist = allowlist_json(&[(ws, &["env:UNIPILE_V2_OWN"])]);

    // V1 allows static Unipile-Auth-only.
    assert!(
        AccountStatusConfig::parse_for_v2(Some("1"), None, None, Some(V2_STATIC_AUTH), false)
            .is_ok()
    );
    assert!(
        HostedAuthConfig::parse_for_v2(
            Some("1"),
            Some("https://comet.example.com/webhooks/unipile/hosted-auth"),
            Some(&allowlist),
            None,
            None,
            Some(V2_STATIC_AUTH),
            None,
            DsnPolicy::ProductionHttpsOnly,
            false,
        )
        .is_ok()
    );

    // V2 rejects static Unipile-Auth-only because V2 Webhook Endpoints only sign with `unipile-signature`.
    assert!(
        AccountStatusConfig::parse_for_v2(Some("1"), None, None, Some(V2_STATIC_AUTH), true)
            .is_err()
    );
    assert!(
        HostedAuthConfig::parse_for_v2(
            Some("1"),
            Some("https://comet.example.com/webhooks/unipile/hosted-auth"),
            Some(&allowlist),
            None,
            None,
            Some(V2_STATIC_AUTH),
            None,
            DsnPolicy::ProductionHttpsOnly,
            true,
        )
        .is_err()
    );

    // V2 succeeds with HMAC secret (or alias signature mode).
    let st_v2 = AccountStatusConfig::parse_for_v2(
        Some("1"),
        Some("300"),
        Some(V2_STATUS_SECRET),
        None,
        true,
    )
    .unwrap();
    assert!(st_v2.is_active());

    let ha_v2 = HostedAuthConfig::parse_for_v2(
        Some("1"),
        Some("https://comet.example.com/webhooks/unipile/hosted-auth"),
        Some(&allowlist),
        Some("300"),
        Some(V2_HOSTED_SECRET),
        None,
        None,
        DsnPolicy::ProductionHttpsOnly,
        true,
    )
    .unwrap();
    assert!(ha_v2.is_active());
    assert!(ha_v2.v2_enabled);

    // V2 redirect-only Hosted Auth (no 3rd POST webhook secret) activates GET redirect while
    // keeping POST /webhooks/unipile/hosted-auth fail-closed (503).
    let ha_v2_redirect_only = HostedAuthConfig::parse_for_v2(
        Some("1"),
        Some("https://comet.example.com/webhooks/unipile/hosted-auth"),
        Some(&allowlist),
        Some("300"),
        None,
        None,
        None,
        DsnPolicy::ProductionHttpsOnly,
        true,
    )
    .unwrap();
    assert!(ha_v2_redirect_only.is_active());
    assert!(ha_v2_redirect_only.is_redirect_active());
    assert!(!ha_v2_redirect_only.is_post_active());

    let ha_v2_alias = HostedAuthConfig::parse_for_v2(
        Some("1"),
        Some("https://comet.example.com/webhooks/unipile/hosted-auth"),
        Some(&allowlist),
        Some("300"),
        None,
        None,
        Some("1"),
        DsnPolicy::ProductionHttpsOnly,
        true,
    )
    .unwrap();
    assert!(ha_v2_alias.is_active());
    assert!(ha_v2_alias.v2_enabled);
}

#[sqlx::test]
async fn v2_account_status_handles_locked_unlocked_partial_errored_products_and_initial_sync(
    db: PgPool,
) {
    let provider = V2FakeProvider::start().await;
    provider.add_email_account("acc_v2_st1", "OK", "desk@example.invalid");
    let client = provider.client();

    let w1 = V2Ws::new(&db, "V2 Status WS").await;
    let sender = w1
        .create_sender("email", "desk@example.invalid", "env:UNIPILE_V2_ST")
        .await;

    let allowlist = allowlist_json(&[(w1.workspace_id, &["env:UNIPILE_V2_ST"])]);
    let cfg = AccountCallbacksConfig {
        account_status: AccountStatusConfig::parse_for_v2(
            Some("1"),
            Some("300"),
            Some(V2_STATUS_SECRET),
            None,
            true,
        )
        .unwrap(),
        hosted_auth: HostedAuthConfig::parse_for_v2(
            Some("1"),
            Some("http://127.0.0.1:4317/webhooks/unipile/hosted-auth"),
            Some(&allowlist),
            Some("300"),
            Some(V2_HOSTED_SECRET),
            None,
            None,
            DsnPolicy::LoopbackHttpOnly,
            true,
        )
        .unwrap(),
        dsn_policy: DsnPolicy::LoopbackHttpOnly,
    };
    let srv = V2Server::start(db.clone(), cfg, provider.env_lookup(&["UNIPILE_V2_ST"])).await;
    let http = http_client();
    let now = Utc::now();
    let ts_now = now.timestamp();

    // Bind account via V2 GET redirect callback first.
    UnipileAccountService::start_connect(
        &db,
        &client,
        w1.workspace_id,
        w1.owner.id,
        sender,
        ConnectStartOptions::default(),
    )
    .await
    .unwrap();
    let state_tok = provider.last_state_token();
    let r = http
        .get(format!(
            "{}?account_id=acc_v2_st1&provider=google&state={state_tok}",
            srv.url(HOSTED_AUTH_PATH)
        ))
        .header("accept", "application/json")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({"ok": true, "outcome": "processed"})
    );

    let post_status = |payload: &Value| {
        let http = http.clone();
        let url = srv.url(ACCOUNT_STATUS_PATH);
        let raw = serde_json::to_vec(payload).unwrap();
        let sig = sign_v2(V2_STATUS_SECRET, ts_now, &raw);
        async move {
            let r = http
                .post(url)
                .header("unipile-signature", sig)
                .body(raw)
                .send()
                .await
                .unwrap();
            let st = r.status();
            let body: Value = r.json().await.unwrap();
            (st, body)
        }
    };

    // 1. Conflicting root account_id vs nested payload.account.id -> 400 Bad Request.
    let (st, _) = post_status(&json!({
        "id": "evt_conflict_id",
        "created_at": now.to_rfc3339(),
        "account_id": "acc_v2_st1",
        "account_provider": "google",
        "type": "account.add",
        "payload": {"account": {"id": "acc_other", "provider": "google", "status": "running"}}
    }))
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // 2. Unbound `account.add` on account-status route returns unmatched and never binds a sender.
    let (st, body) = post_status(&json!({
        "id": "evt_unbound_add",
        "created_at": now.to_rfc3339(),
        "account_id": "acc_never_bound",
        "account_provider": "google",
        "type": "account.add",
        "payload": {"account": {"id": "acc_never_bound", "provider": "google", "status": "running"}}
    }))
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["outcome"], "unmatched");

    // 3. `account.locked` -> `restricted` (`provider_status = LOCKED`, `last_error_code = account_locked`).
    let t1 = now + ChronoDuration::seconds(5);
    let (st, body) = post_status(&json!({
        "id": "evt_lock_1",
        "created_at": t1.to_rfc3339(),
        "account_id": "acc_v2_st1",
        "account_provider": "google",
        "type": "account.locked",
        "payload": {"timestamp": t1.to_rfc3339()}
    }))
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["outcome"], "processed");
    let rec: UnipileAccountRecord =
        sqlx::query_as("SELECT * FROM unipile_accounts WHERE provider_account_id='acc_v2_st1'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(rec.status, "restricted");
    assert_eq!(rec.provider_status, "LOCKED");
    assert_eq!(rec.last_error_code.as_deref(), Some("account_locked"));

    // 4. `account.unlocked` clears LOCKED restriction back to `ok` and clears last_error_code.
    let t2 = now + ChronoDuration::seconds(10);
    let (st, body) = post_status(&json!({
        "id": "evt_unlock_1",
        "created_at": t2.to_rfc3339(),
        "account_id": "acc_v2_st1",
        "account_provider": "google",
        "type": "account.unlocked",
        "payload": {"timestamp": t2.to_rfc3339()}
    }))
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["outcome"], "processed");
    let rec: UnipileAccountRecord =
        sqlx::query_as("SELECT * FROM unipile_accounts WHERE provider_account_id='acc_v2_st1'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(rec.status, "ok");
    assert_eq!(rec.provider_status, "OK");
    assert!(rec.last_error_code.is_none());

    // 5. `account.status.errored` with reason `proxy` -> `stopped` with `provider_error:proxy`.
    let t3 = now + ChronoDuration::seconds(15);
    let (st, body) = post_status(&json!({
        "id": "evt_err_proxy",
        "created_at": t3.to_rfc3339(),
        "account_id": "acc_v2_st1",
        "account_provider": "google",
        "type": "account.status.errored",
        "payload": {"timestamp": t3.to_rfc3339(), "product": "gmail", "reason": "proxy"}
    }))
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["outcome"], "processed");
    let rec: UnipileAccountRecord =
        sqlx::query_as("SELECT * FROM unipile_accounts WHERE provider_account_id='acc_v2_st1'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(rec.status, "stopped");
    assert_eq!(rec.last_error_code.as_deref(), Some("provider_error:proxy"));

    // 6. `account.status.partial` -> `credentials_required` (per official V2 status-lifecycle).
    let t4 = now + ChronoDuration::seconds(20);
    let (st, body) = post_status(&json!({
        "id": "evt_partial_1",
        "created_at": t4.to_rfc3339(),
        "account_id": "acc_v2_st1",
        "account_provider": "google",
        "type": "account.status.partial",
        "payload": {"timestamp": t4.to_rfc3339(), "product": "gmail"}
    }))
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["outcome"], "processed");
    let rec: UnipileAccountRecord =
        sqlx::query_as("SELECT * FROM unipile_accounts WHERE provider_account_id='acc_v2_st1'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(rec.status, "credentials_required");

    // 7. `account.unlocked` while `credentials_required` MUST NOT promote to `ok`!
    let t5 = now + ChronoDuration::seconds(25);
    let (st, body) = post_status(&json!({
        "id": "evt_unlock_ignored",
        "created_at": t5.to_rfc3339(),
        "account_id": "acc_v2_st1",
        "account_provider": "google",
        "type": "account.unlocked",
        "payload": {"timestamp": t5.to_rfc3339()}
    }))
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["outcome"], "ignored");

    // 8. Multi-product safety: `account.status.running` for `product: "calendar"` on an email
    //    sender MUST NOT promote `credentials_required` back to `ok`, while `product: "gmail"` DOES.
    let t6 = now + ChronoDuration::seconds(30);
    let (st, body) = post_status(&json!({
        "id": "evt_run_calendar",
        "created_at": t6.to_rfc3339(),
        "account_id": "acc_v2_st1",
        "account_provider": "google",
        "type": "account.status.running",
        "payload": {"timestamp": t6.to_rfc3339(), "product": "calendar"}
    }))
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["outcome"], "ignored");
    let st_still: String = sqlx::query_scalar(
        "SELECT status FROM unipile_accounts WHERE provider_account_id='acc_v2_st1'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(st_still, "credentials_required");

    let t7 = now + ChronoDuration::seconds(35);
    let (st, body) = post_status(&json!({
        "id": "evt_run_gmail",
        "created_at": t7.to_rfc3339(),
        "account_id": "acc_v2_st1",
        "account_provider": "google",
        "type": "account.status.running",
        "payload": {"timestamp": t7.to_rfc3339(), "product": "gmail"}
    }))
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["outcome"], "processed");
    let st_ok: String = sqlx::query_scalar(
        "SELECT status FROM unipile_accounts WHERE provider_account_id='acc_v2_st1'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(st_ok, "ok");

    // 9. `account.initial_sync.*` events are ignored and deduplicated cleanly.
    for ev_type in [
        "account.initial_sync.running",
        "account.initial_sync.completed",
        "account.initial_sync.failed",
    ] {
        let ev = json!({
            "id": format!("evt_{ev_type}"),
            "created_at": t7.to_rfc3339(),
            "account_id": "acc_v2_st1",
            "account_provider": "google",
            "type": ev_type,
            "payload": {"timestamp": t7.to_rfc3339()}
        });
        let (st, body) = post_status(&ev).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body["outcome"], "ignored");
        let (st, body) = post_status(&ev).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body["outcome"], "duplicate");
    }
}

#[sqlx::test]
async fn v2_hosted_auth_redirect_and_signed_webhook_enforce_state_identity_and_idempotency(
    db: PgPool,
) {
    let provider = V2FakeProvider::start().await;
    provider.add_email_account("acc_v2_a", "OK", "alpha@example.invalid");
    provider.add_email_account("acc_v2_wrong_mail", "OK", "other@example.invalid");
    provider.add_linkedin_account("acc_v2_li", "OK", "beta-li", "ACoBeta1");
    let client = provider.client();

    let w1 = V2Ws::new(&db, "V2 Auth WS 1").await;
    let w2 = V2Ws::new(&db, "V2 Auth WS 2").await;
    let email_sender = w1
        .create_sender("email", "alpha@example.invalid", "env:UNIPILE_V2_W1")
        .await;
    let li_sender = w1
        .create_sender("linkedin", "beta-li", "env:UNIPILE_V2_W1")
        .await;
    let w2_unauth_sender = w2
        .create_sender("email", "alpha@example.invalid", "env:UNIPILE_V2_W1")
        .await;

    let allowlist = allowlist_json(&[
        (w1.workspace_id, &["env:UNIPILE_V2_W1"]),
        (w2.workspace_id, &["env:UNIPILE_V2_W2"]),
    ]);

    // 1. In V1 mode (`v2_enabled = false`), GET /webhooks/unipile/hosted-auth returns 405 Method Not Allowed.
    let v1_cfg = AccountCallbacksConfig {
        account_status: AccountStatusConfig::disabled(),
        hosted_auth: HostedAuthConfig::parse(
            Some("1"),
            Some("http://127.0.0.1:4317/webhooks/unipile/hosted-auth"),
            Some(&allowlist),
            Some("300"),
            Some(V2_HOSTED_SECRET),
            None,
            None,
            DsnPolicy::LoopbackHttpOnly,
        )
        .unwrap(),
        dsn_policy: DsnPolicy::LoopbackHttpOnly,
    };
    let v1_srv = V2Server::start(db.clone(), v1_cfg, provider.env_lookup(&["UNIPILE_V2_W1"])).await;
    let http = http_client();
    let r_v1_get = http
        .get(format!(
            "{}?account_id=acc_v2_a&provider=google&state=uni_0123456789abcdef0123456789abcdef",
            v1_srv.url(HOSTED_AUTH_PATH)
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r_v1_get.status(), StatusCode::METHOD_NOT_ALLOWED);

    // 1b. In V2 redirect-only mode (no POST secret), POST /webhooks/unipile/hosted-auth fails closed
    //     with 503 while GET redirect verification remains available.
    let v2_redirect_only_cfg = AccountCallbacksConfig {
        account_status: AccountStatusConfig::disabled(),
        hosted_auth: HostedAuthConfig::parse_for_v2(
            Some("1"),
            Some("http://127.0.0.1:4317/webhooks/unipile/hosted-auth"),
            Some(&allowlist),
            Some("300"),
            None,
            None,
            None,
            DsnPolicy::LoopbackHttpOnly,
            true,
        )
        .unwrap(),
        dsn_policy: DsnPolicy::LoopbackHttpOnly,
    };
    let ro_srv = V2Server::start(
        db.clone(),
        v2_redirect_only_cfg,
        provider.env_lookup(&["UNIPILE_V2_W1"]),
    )
    .await;
    let r_ro_post = http
        .post(ro_srv.url(HOSTED_AUTH_PATH))
        .body(r#"{"type":"account.add","account_id":"acc_v2_a","payload":{"state":"uni_0123456789abcdef0123456789abcdef"}}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(r_ro_post.status(), StatusCode::SERVICE_UNAVAILABLE);

    // 2. Start V2-enabled callback server (both GET redirect and signed POST enabled).
    let v2_cfg = AccountCallbacksConfig {
        account_status: AccountStatusConfig::disabled(),
        hosted_auth: HostedAuthConfig::parse_for_v2(
            Some("1"),
            Some("http://127.0.0.1:4317/webhooks/unipile/hosted-auth"),
            Some(&allowlist),
            Some("300"),
            Some(V2_HOSTED_SECRET),
            None,
            None,
            DsnPolicy::LoopbackHttpOnly,
            true,
        )
        .unwrap(),
        dsn_policy: DsnPolicy::LoopbackHttpOnly,
    };
    let srv = V2Server::start(
        db.clone(),
        v2_cfg,
        provider.env_lookup(&["UNIPILE_V2_W1", "UNIPILE_V2_W2"]),
    )
    .await;
    let now = Utc::now().timestamp();

    // 3. Unverified GET inputs CANNOT assign a sender and make ZERO provider calls.
    for query in [
        "account_id=acc_v2_a&provider=google", // missing state -> 401
        "account_id=acc_v2_a&provider=google&state=too-short", // low-entropy state -> 401
        "account_id=acc_v2_a&provider=google&state=uni_ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff", // unknown state -> 401
    ] {
        let r = http
            .get(format!("{}?{query}", srv.url(HOSTED_AUTH_PATH)))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{query}");
        assert_eq!(r.headers().get(header::CACHE_CONTROL).unwrap(), "no-store");
        assert_eq!(
            r.headers().get(header::REFERRER_POLICY).unwrap(),
            "no-referrer"
        );
    }
    // Duplicate query parameters fail closed with 400 Bad Request.
    let r_dup = http
        .get(format!(
            "{}?account_id=acc_v2_a&account_id=acc_v2_b&state=uni_0123456789abcdef0123456789abcdef",
            srv.url(HOSTED_AUTH_PATH)
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r_dup.status(), StatusCode::BAD_REQUEST);
    assert_eq!(provider.state.lock().unwrap().get_account_calls, 0);

    // 4. Cross-workspace stolen alias on GET fails closed with 409 Conflict and ZERO provider calls.
    UnipileAccountService::start_connect(
        &db,
        &client,
        w2.workspace_id,
        w2.owner.id,
        w2_unauth_sender,
        ConnectStartOptions::default(),
    )
    .await
    .unwrap();
    let w2_tok = provider.last_state_token();
    let r_stolen = http
        .get(format!(
            "{}?account_id=acc_v2_a&provider=google&state={w2_tok}",
            srv.url(HOSTED_AUTH_PATH)
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r_stolen.status(), StatusCode::CONFLICT);
    assert_eq!(provider.state.lock().unwrap().get_account_calls, 0);

    // 5. Start valid create session for email_sender; test provider mismatch, mailbox mismatch,
    //    then HTML browser GET success, then replay + concurrent signed POST `account.add` dedup!
    UnipileAccountService::start_connect(
        &db,
        &client,
        w1.workspace_id,
        w1.owner.id,
        email_sender,
        ConnectStartOptions::default(),
    )
    .await
    .unwrap();
    let tok_email = provider.last_state_token();

    // Wrong `provider=linkedin` on email sender fails fast (409, zero HTTP calls).
    let r_bad_prov = http
        .get(format!(
            "{}?account_id=acc_v2_a&provider=linkedin&state={tok_email}",
            srv.url(HOSTED_AUTH_PATH)
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r_bad_prov.status(), StatusCode::CONFLICT);
    assert_eq!(provider.state.lock().unwrap().get_account_calls, 0);

    // Authoritative mailbox mismatch (`other@example.invalid` != `alpha@example.invalid`) -> 409.
    let r_bad_mail = http
        .get(format!(
            "{}?account_id=acc_v2_wrong_mail&provider=google&state={tok_email}",
            srv.url(HOSTED_AUTH_PATH)
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r_bad_mail.status(), StatusCode::CONFLICT);
    assert_eq!(provider.state.lock().unwrap().get_account_calls, 1);

    // Browser GET success with `Accept: text/html` and spoofed workspace_id/sender_id query params.
    let r_ok_html = http
        .get(format!(
            "{}?account_id=acc_v2_a&provider=google&state={tok_email}&workspace_id={}&sender_id={}",
            srv.url(HOSTED_AUTH_PATH),
            w2.workspace_id,
            Uuid::new_v4()
        ))
        .header("accept", "text/html,application/xhtml+xml")
        .send()
        .await
        .unwrap();
    assert_eq!(r_ok_html.status(), StatusCode::OK);
    assert_eq!(
        r_ok_html.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store"
    );
    assert_eq!(
        r_ok_html.headers().get(header::REFERRER_POLICY).unwrap(),
        "no-referrer"
    );
    assert!(
        r_ok_html
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );
    let html_body = r_ok_html.text().await.unwrap();
    assert!(html_body.contains("Account Connected"));
    assert!(!html_body.contains(&tok_email));
    assert!(!html_body.contains("acc_v2_a"));
    assert!(!html_body.contains(&w1.workspace_id.to_string()));
    assert_eq!(provider.state.lock().unwrap().get_account_calls, 2);

    // Subsequent signed V2 POST `account.add` for the same session returns `duplicate` with ZERO
    // extra provider calls!
    let post_add = serde_json::to_vec(&json!({
        "id": "evt_v2_add_dup",
        "created_at": Utc::now().to_rfc3339(),
        "account_id": "acc_v2_a",
        "account_provider": "google",
        "type": "account.add",
        "payload": {
            "account": {"id": "acc_v2_a", "provider": "google", "status": "running", "is_locked": false},
            "state": tok_email
        }
    }))
    .unwrap();
    let r_post_dup = http
        .post(srv.url(HOSTED_AUTH_PATH))
        .header(
            "unipile-signature",
            sign_v2(V2_HOSTED_SECRET, now, &post_add),
        )
        .body(post_add)
        .send()
        .await
        .unwrap();
    assert_eq!(r_post_dup.status(), StatusCode::OK);
    assert_eq!(
        r_post_dup.json::<Value>().await.unwrap(),
        json!({"ok": true, "outcome": "duplicate"})
    );
    assert_eq!(provider.state.lock().unwrap().get_account_calls, 2);

    // Replaying consumed GET state with a DIFFERENT account_id returns 401.
    let r_replay_diff = http
        .get(format!(
            "{}?account_id=acc_v2_wrong_mail&provider=google&state={tok_email}",
            srv.url(HOSTED_AUTH_PATH)
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r_replay_diff.status(), StatusCode::UNAUTHORIZED);

    // 6. V2 signed POST `account.add` enforces flow_type, locked check, and consistency, then binds
    //    LinkedIn sender and deduplicates a subsequent GET redirect!
    UnipileAccountService::start_connect(
        &db,
        &client,
        w1.workspace_id,
        w1.owner.id,
        li_sender,
        ConnectStartOptions::default(),
    )
    .await
    .unwrap();
    let tok_li = provider.last_state_token();

    // `account.reconnect` event cannot complete a `create` session (409, zero HTTP calls).
    let wrong_flow = serde_json::to_vec(&json!({
        "id": "evt_wrong_flow",
        "account_id": "acc_v2_li",
        "account_provider": "linkedin",
        "type": "account.reconnect",
        "payload": {
            "account": {"id": "acc_v2_li", "provider": "linkedin", "status": "running", "is_locked": false},
            "state": tok_li
        }
    }))
    .unwrap();
    let calls_before = provider.state.lock().unwrap().get_account_calls;
    let r = http
        .post(srv.url(HOSTED_AUTH_PATH))
        .header(
            "unipile-signature",
            sign_v2(V2_HOSTED_SECRET, now, &wrong_flow),
        )
        .body(wrong_flow)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CONFLICT);
    assert_eq!(
        provider.state.lock().unwrap().get_account_calls,
        calls_before
    );

    // Locked account in `account.add` payload fails closed (409, zero HTTP calls).
    let locked_add = serde_json::to_vec(&json!({
        "id": "evt_locked_add",
        "account_id": "acc_v2_li",
        "account_provider": "linkedin",
        "type": "account.add",
        "payload": {
            "account": {"id": "acc_v2_li", "provider": "linkedin", "status": "running", "is_locked": true},
            "state": tok_li
        }
    }))
    .unwrap();
    let r = http
        .post(srv.url(HOSTED_AUTH_PATH))
        .header(
            "unipile-signature",
            sign_v2(V2_HOSTED_SECRET, now, &locked_add),
        )
        .body(locked_add)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CONFLICT);
    assert_eq!(
        provider.state.lock().unwrap().get_account_calls,
        calls_before
    );

    // Valid signed V2 `account.add` with `payload.state` binds `acc_v2_li`.
    let good_add = serde_json::to_vec(&json!({
        "id": "evt_v2_add_li",
        "account_id": "acc_v2_li",
        "account_provider": "linkedin",
        "type": "account.add",
        "payload": {
            "account": {"id": "acc_v2_li", "provider": "linkedin", "status": "running", "is_locked": false},
            "state": tok_li
        }
    }))
    .unwrap();
    let r = http
        .post(srv.url(HOSTED_AUTH_PATH))
        .header(
            "unipile-signature",
            sign_v2(V2_HOSTED_SECRET, now, &good_add),
        )
        .body(good_add)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({"ok": true, "outcome": "processed"})
    );

    // Subsequent browser GET redirect for the same session returns `duplicate` with zero extra calls.
    let calls_after_add = provider.state.lock().unwrap().get_account_calls;
    let r_get_dup = http
        .get(format!(
            "{}?account_id=acc_v2_li&provider=linkedin&state={tok_li}",
            srv.url(HOSTED_AUTH_PATH)
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r_get_dup.status(), StatusCode::OK);
    assert_eq!(
        r_get_dup.json::<Value>().await.unwrap(),
        json!({"ok": true, "outcome": "duplicate"})
    );
    assert_eq!(
        provider.state.lock().unwrap().get_account_calls,
        calls_after_add
    );

    // 7. V2 GET error redirect cancels an open reconnect session without reflecting raw error strings,
    //    and a new GET reconnect with exact target account succeeds.
    UnipileAccountService::start_reconnect(
        &db,
        &client,
        w1.workspace_id,
        w1.owner.id,
        email_sender,
        ReconnectStartOptions::default(),
    )
    .await
    .unwrap();
    let err_tok = provider.last_state_token();

    // Error redirect without state returns 400 and touches nothing.
    let r_err_nostate = http
        .get(format!(
            "{}?error_type=provider/account_mismatch&error_title=Mismatch&error_detail=%3Cscript%3Ealert(1)%3C/script%3E",
            srv.url(HOSTED_AUTH_PATH)
        ))
        .header("accept", "text/html")
        .send()
        .await
        .unwrap();
    assert_eq!(r_err_nostate.status(), StatusCode::BAD_REQUEST);
    let err_html = r_err_nostate.text().await.unwrap();
    assert!(!err_html.contains("<script>"));
    assert!(!err_html.contains("account_mismatch"));

    // Error redirect with valid state cancels the open session and deduplicates retry.
    let r_err_state = http
        .get(format!(
            "{}?error_type=provider/account_mismatch&error_title=Mismatch&state={err_tok}",
            srv.url(HOSTED_AUTH_PATH)
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r_err_state.status(), StatusCode::OK);
    assert_eq!(
        r_err_state.json::<Value>().await.unwrap(),
        json!({"ok": true, "outcome": "failed"})
    );
    // Cancelled session cannot later be redeemed on GET.
    let r_after_err = http
        .get(format!(
            "{}?account_id=acc_v2_a&provider=google&state={err_tok}",
            srv.url(HOSTED_AUTH_PATH)
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r_after_err.status(), StatusCode::UNAUTHORIZED);

    // Fresh reconnect session rejects mismatched account_id (409) and succeeds on exact match (200).
    UnipileAccountService::start_reconnect(
        &db,
        &client,
        w1.workspace_id,
        w1.owner.id,
        email_sender,
        ReconnectStartOptions::default(),
    )
    .await
    .unwrap();
    let reconn_tok = provider.last_state_token();
    let calls_before_reconn = provider.state.lock().unwrap().get_account_calls;
    let r_wrong_target = http
        .get(format!(
            "{}?account_id=acc_v2_li&provider=google&state={reconn_tok}",
            srv.url(HOSTED_AUTH_PATH)
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r_wrong_target.status(), StatusCode::CONFLICT);
    assert_eq!(
        provider.state.lock().unwrap().get_account_calls,
        calls_before_reconn
    );

    let r_good_reconn = http
        .get(format!(
            "{}?account_id=acc_v2_a&provider=google&state={reconn_tok}",
            srv.url(HOSTED_AUTH_PATH)
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r_good_reconn.status(), StatusCode::OK);
    assert_eq!(
        r_good_reconn.json::<Value>().await.unwrap(),
        json!({"ok": true, "outcome": "processed"})
    );
}

#[sqlx::test]
async fn v2_hosted_auth_bind_immediately_reconciles_pending_v2_inbound_opt_out(db: PgPool) {
    let provider = V2FakeProvider::start().await;
    provider.add_email_account("acc_v2_reconcile", "OK", "desk@example.invalid");
    let client = provider.client();

    let w1 = V2Ws::new(&db, "V2 Reconcile WS").await;
    let email_sender = w1
        .create_sender("email", "desk@example.invalid", "env:UNIPILE_V2_REC")
        .await;
    let key_contact = Uuid::new_v4().to_string();
    let contact = crate::crm::run(
        &db,
        &w1.owner,
        "contact_create",
        json!({"name": "Dana", "email": "dana@juniper.example"}),
        Some(&key_contact),
    )
    .await
    .unwrap();

    // 1. Signed V2 nested `email.new` STOP arrives BEFORE the account is bound -> stored as `unmatched_account`.
    let inbound_secret = "fictional-v2-inbound-rec-secret-1";
    let inbound_cfg = crate::inbound::InboundConfig::parse_full_for_v2(
        Some("1"),
        Some("300"),
        Some("0"),
        Some(inbound_secret),
        None,
        true,
    )
    .unwrap();
    let now = Utc::now();
    let pending_payload = json!({
        "id": "evt_v2_pending_stop",
        "created_at": now.to_rfc3339(),
        "account_id": "acc_v2_reconcile",
        "account_provider": "google",
        "type": "email.new",
        "payload": {
            "folder_id": "INBOX",
            "email": {
                "object": "Email",
                "id": "em_pending_stop_1",
                "message_id": "<pending1@juniper.example>",
                "thread_id": "th_pending_1",
                "body": "<p>STOP</p>",
                "body_plain": "STOP",
                "snippet": "STOP",
                "subject": "Re: Outreach",
                "headers": [],
                "from": [{"email": "dana@juniper.example", "display_name": "Dana"}],
                "to": [{"email": "desk@example.invalid", "display_name": "Desk"}],
                "cc": [],
                "bcc": [],
                "reply_to": [],
                "date": now.to_rfc3339(),
                "attachments": [],
                "folders": ["INBOX"],
                "is_unread": true
            }
        }
    });
    let raw_in = serde_json::to_vec(&pending_payload).unwrap();
    let mut in_headers = HeaderMap::new();
    in_headers.insert(
        "unipile-signature",
        HeaderValue::from_str(&sign_v2(inbound_secret, now.timestamp(), &raw_in)).unwrap(),
    );
    let in_resp =
        crate::inbound::ingest_webhook(&db, &inbound_cfg, &in_headers, &raw_in, now).await;
    assert_eq!(in_resp.status, StatusCode::OK);
    assert_eq!(in_resp.body["outcome"], "unmatched");

    // 2. Complete V2 Hosted Auth via official GET `redirect_uri` (redirect-only mode without POST secret).
    let allowlist = allowlist_json(&[(w1.workspace_id, &["env:UNIPILE_V2_REC"])]);
    let cfg = AccountCallbacksConfig {
        account_status: AccountStatusConfig::disabled(),
        hosted_auth: HostedAuthConfig::parse_for_v2(
            Some("1"),
            Some("http://127.0.0.1:4317/webhooks/unipile/hosted-auth"),
            Some(&allowlist),
            Some("300"),
            None,
            None,
            None,
            DsnPolicy::LoopbackHttpOnly,
            true,
        )
        .unwrap(),
        dsn_policy: DsnPolicy::LoopbackHttpOnly,
    };
    let srv = V2Server::start(db.clone(), cfg, provider.env_lookup(&["UNIPILE_V2_REC"])).await;
    let http = http_client();

    UnipileAccountService::start_connect(
        &db,
        &client,
        w1.workspace_id,
        w1.owner.id,
        email_sender,
        ConnectStartOptions::default(),
    )
    .await
    .unwrap();
    let state_tok = provider.last_state_token();

    let r = http
        .get(format!(
            "{}?account_id=acc_v2_reconcile&provider=google&state={state_tok}",
            srv.url(HOSTED_AUTH_PATH)
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({"ok": true, "outcome": "processed"})
    );

    // 3. Verify Dana is immediately suppressed via opportunistic pending reconciliation.
    let suppressed: bool = sqlx::query_scalar("SELECT suppressed FROM contacts WHERE id = $1")
        .bind(contact["id"].as_str().unwrap().parse::<Uuid>().unwrap())
        .fetch_one(&db)
        .await
        .unwrap();
    assert!(suppressed);
}

#[sqlx::test]
async fn self_service_two_tenant_signed_callbacks_unsigned_redirect_and_scope_guards(db: PgPool) {
    const SS_API_KEY: &str = "fictional-ss-cb-v2-key-001";
    const SS_SCOPE: &str = "scope_ss_cb_01";

    #[derive(Default)]
    struct SelfServiceCbMockState {
        accounts: HashMap<String, Value>,
        auth_link_requests: Vec<Value>,
        get_account_calls: usize,
        next_link: u64,
    }

    let state = Arc::new(Mutex::new(SelfServiceCbMockState::default()));
    let app = Router::new()
        .route(
            "/v2/auth/link",
            post(
                |State(st): State<Arc<Mutex<SelfServiceCbMockState>>>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    if headers.get("x-api-key").and_then(|v| v.to_str().ok()) != Some(SS_API_KEY) {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    let mut s = st.lock().unwrap();
                    s.auth_link_requests.push(body);
                    s.next_link += 1;
                    let n = s.next_link;
                    (
                        StatusCode::CREATED,
                        Json(json!({"object": "AccountHostedLink", "url": format!("https://account.unipile.com/ss-cb-{n}")})),
                    )
                        .into_response()
                },
            ),
        )
        .route(
            "/v2/accounts/{id}",
            get(
                |State(st): State<Arc<Mutex<SelfServiceCbMockState>>>,
                 headers: HeaderMap,
                 Path(id): Path<String>| async move {
                    if headers.get("x-api-key").and_then(|v| v.to_str().ok()) != Some(SS_API_KEY) {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    let mut s = st.lock().unwrap();
                    s.get_account_calls += 1;
                    match s.accounts.get(&id).cloned() {
                        Some(acc) => (StatusCode::OK, Json(acc)).into_response(),
                        None => (
                            StatusCode::NOT_FOUND,
                            Json(json!({"type": "api/not_found"})),
                        )
                            .into_response(),
                    }
                },
            ),
        )
        .with_state(state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mock_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let mock_url = format!("http://{addr}");

    let ss_cfg = crate::unipile::SelfServiceUnipileConfig::loopback_for_testing(
        &mock_url,
        SS_API_KEY,
        SS_SCOPE,
        Some(V2_HOSTED_SECRET.to_owned()),
    )
    .unwrap();

    // Self-service Hosted Auth config rejects missing V2, missing HMAC secret, or alias-signature mode.
    assert!(
        HostedAuthConfig::parse_for_v2_with_self_service(
            Some("1"),
            Some("http://127.0.0.1:4317/webhooks/unipile/hosted-auth"),
            None,
            Some("300"),
            Some(V2_HOSTED_SECRET),
            None,
            None,
            DsnPolicy::LoopbackHttpOnly,
            false,
            Some(ss_cfg.clone()),
        )
        .is_err()
    );
    assert!(
        HostedAuthConfig::parse_for_v2_with_self_service(
            Some("1"),
            Some("http://127.0.0.1:4317/webhooks/unipile/hosted-auth"),
            None,
            Some("300"),
            None,
            None,
            None,
            DsnPolicy::LoopbackHttpOnly,
            true,
            Some(ss_cfg.clone()),
        )
        .is_err()
    );

    // Valid self-service config requires NO per-workspace COMET_UNIPILE_WORKSPACE_ALLOWLIST.
    let cb_cfg = AccountCallbacksConfig {
        account_status: AccountStatusConfig::parse_for_v2(
            Some("1"),
            Some("300"),
            Some(V2_STATUS_SECRET),
            None,
            true,
        )
        .unwrap(),
        hosted_auth: HostedAuthConfig::parse_for_v2_with_self_service(
            Some("1"),
            Some("http://127.0.0.1:4317/webhooks/unipile/hosted-auth"),
            None,
            Some("300"),
            Some(V2_HOSTED_SECRET),
            None,
            None,
            DsnPolicy::LoopbackHttpOnly,
            true,
            Some(ss_cfg.clone()),
        )
        .unwrap(),
        dsn_policy: DsnPolicy::LoopbackHttpOnly,
    };
    let srv = V2Server::start(db.clone(), cb_cfg, Arc::new(|_| None)).await;
    let http = http_client();

    let w1 = V2Ws::new(&db, "SS Tenant A").await;
    let w2 = V2Ws::new(&db, "SS Tenant B").await;
    let s1 = w1
        .create_sender(
            "email",
            "alice@tenant-a.example",
            crate::unipile::SELF_SERVICE_CREDENTIAL_REF,
        )
        .await;
    let s2 = w2
        .create_sender(
            "email",
            "bob@tenant-b.example",
            crate::unipile::SELF_SERVICE_CREDENTIAL_REF,
        )
        .await;

    let ss_client = UnipileClient::new(ss_cfg.into_unipile_config()).unwrap();
    let v2_pol = crate::live::LivePolicy::parse(Some("1"), None, None)
        .unwrap()
        .with_self_service_mailboxes(true);

    crate::live::with_test_policy(v2_pol, async {
        UnipileAccountService::start_connect(
            &db,
            &ss_client,
            w1.workspace_id,
            w1.owner.id,
            s1,
            ConnectStartOptions {
                success_redirect_url: Some(srv.url(HOSTED_AUTH_PATH)),
                ..ConnectStartOptions::default()
            },
        )
        .await
        .unwrap();
        let tok1 = state.lock().unwrap().auth_link_requests.last().unwrap()["state"]
            .as_str()
            .unwrap()
            .to_owned();

        UnipileAccountService::start_connect(
            &db,
            &ss_client,
            w2.workspace_id,
            w2.owner.id,
            s2,
            ConnectStartOptions {
                success_redirect_url: Some(srv.url(HOSTED_AUTH_PATH)),
                ..ConnectStartOptions::default()
            },
        )
        .await
        .unwrap();
        let tok2 = state.lock().unwrap().auth_link_requests.last().unwrap()["state"]
            .as_str()
            .unwrap()
            .to_owned();

        {
            let mut s = state.lock().unwrap();
            s.accounts.insert(
                "acc_ss_cb_1".into(),
                json!({
                    "object": "Account",
                    "id": "acc_ss_cb_1",
                    "account_scope_id": SS_SCOPE,
                    "provider": "google",
                    "user_id": "alice@tenant-a.example",
                    "status": "running",
                    "is_locked": false,
                    "oauth_scope": "openid email https://www.googleapis.com/auth/gmail.modify",
                    "metadata": {}
                }),
            );
            s.accounts.insert(
                "acc_ss_cb_2".into(),
                json!({
                    "object": "Account",
                    "id": "acc_ss_cb_2",
                    "account_scope_id": SS_SCOPE,
                    "provider": "outlook",
                    "user_id": "bob@tenant-b.example",
                    "status": "running",
                    "is_locked": false,
                    "oauth_scope": "User.Read Mail.ReadWrite Mail.Send",
                    "metadata": {}
                }),
            );
        }

        // 1. Unsigned GET browser redirect on self-service MUST NOT bind or dial Unipile.
        let get_json = http
            .get(format!(
                "{}?account_id=acc_ss_cb_1&provider=google&state={tok1}",
                srv.url(HOSTED_AUTH_PATH)
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(get_json.status(), StatusCode::ACCEPTED);
        assert_eq!(
            get_json.json::<Value>().await.unwrap(),
            json!({"ok": true, "outcome": "pending_callback"})
        );
        let get_html = http
            .get(format!(
                "{}?account_id=acc_ss_cb_1&provider=google&state={tok1}",
                srv.url(HOSTED_AUTH_PATH)
            ))
            .header(header::ACCEPT, "text/html")
            .send()
            .await
            .unwrap();
        assert_eq!(get_html.status(), StatusCode::ACCEPTED);
        assert!(get_html.text().await.unwrap().contains("Finishing Connection"));
        assert_eq!(state.lock().unwrap().get_account_calls, 0);
        let bound_before: i64 = sqlx::query_scalar("SELECT count(*) FROM unipile_accounts")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(bound_before, 0);

        let now = Utc::now().timestamp();

        // 2. Signed POST with wrong account_scope_id fails closed (409) with ZERO provider calls.
        let wrong_scope_body = serde_json::to_vec(&json!({
            "id": "evt_ss_wrong_scope",
            "type": "account.add",
            "account_id": "acc_ss_cb_1",
            "account_scope_id": "scope_foreign_99",
            "payload": {
                "account": {"id": "acc_ss_cb_1", "account_scope_id": "scope_foreign_99", "provider": "google", "status": "running"},
                "state": tok1
            }
        }))
        .unwrap();
        let r_wrong_scope = http
            .post(srv.url(HOSTED_AUTH_PATH))
            .header(
                "unipile-signature",
                sign_v2(V2_HOSTED_SECRET, now, &wrong_scope_body),
            )
            .body(wrong_scope_body)
            .send()
            .await
            .unwrap();
        assert_eq!(r_wrong_scope.status(), StatusCode::CONFLICT);
        assert_eq!(state.lock().unwrap().get_account_calls, 0);

        // 3. Signed POST binds Tenant A; subsequent GET redirect returns 200 duplicate (and 401 on wrong account_id).
        let add_1_body = serde_json::to_vec(&json!({
            "id": "evt_ss_add_1",
            "type": "account.add",
            "account_id": "acc_ss_cb_1",
            "account_scope_id": SS_SCOPE,
            "payload": {
                "account": {"id": "acc_ss_cb_1", "account_scope_id": SS_SCOPE, "provider": "google", "status": "running"},
                "state": tok1
            }
        }))
        .unwrap();
        let r_add_1 = http
            .post(srv.url(HOSTED_AUTH_PATH))
            .header(
                "unipile-signature",
                sign_v2(V2_HOSTED_SECRET, now, &add_1_body),
            )
            .body(add_1_body)
            .send()
            .await
            .unwrap();
        assert_eq!(r_add_1.status(), StatusCode::OK);
        assert_eq!(
            r_add_1.json::<Value>().await.unwrap(),
            json!({"ok": true, "outcome": "processed"})
        );
        assert_eq!(state.lock().unwrap().get_account_calls, 1);

        let get_after = http
            .get(format!(
                "{}?account_id=acc_ss_cb_1&provider=google&state={tok1}",
                srv.url(HOSTED_AUTH_PATH)
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(get_after.status(), StatusCode::OK);
        assert_eq!(
            get_after.json::<Value>().await.unwrap(),
            json!({"ok": true, "outcome": "duplicate"})
        );
        let get_tampered = http
            .get(format!(
                "{}?account_id=acc_ss_cb_2&provider=google&state={tok1}",
                srv.url(HOSTED_AUTH_PATH)
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(get_tampered.status(), StatusCode::UNAUTHORIZED);

        // 4. Cross-tenant account claim rejected (409); legitimate Tenant B signed POST succeeds.
        let hijack_body = serde_json::to_vec(&json!({
            "id": "evt_ss_hijack_2",
            "type": "account.add",
            "account_id": "acc_ss_cb_1",
            "account_scope_id": SS_SCOPE,
            "payload": {
                "account": {"id": "acc_ss_cb_1", "account_scope_id": SS_SCOPE, "provider": "google", "status": "running"},
                "state": tok2
            }
        }))
        .unwrap();
        let r_hijack = http
            .post(srv.url(HOSTED_AUTH_PATH))
            .header(
                "unipile-signature",
                sign_v2(V2_HOSTED_SECRET, now, &hijack_body),
            )
            .body(hijack_body)
            .send()
            .await
            .unwrap();
        assert_eq!(r_hijack.status(), StatusCode::CONFLICT);

        let add_2_body = serde_json::to_vec(&json!({
            "id": "evt_ss_add_2",
            "type": "account.add",
            "account_id": "acc_ss_cb_2",
            "account_scope_id": SS_SCOPE,
            "payload": {
                "account": {"id": "acc_ss_cb_2", "account_scope_id": SS_SCOPE, "provider": "outlook", "status": "running"},
                "state": tok2
            }
        }))
        .unwrap();
        let r_add_2 = http
            .post(srv.url(HOSTED_AUTH_PATH))
            .header(
                "unipile-signature",
                sign_v2(V2_HOSTED_SECRET, now, &add_2_body),
            )
            .body(add_2_body)
            .send()
            .await
            .unwrap();
        assert_eq!(r_add_2.status(), StatusCode::OK);
        assert_eq!(
            r_add_2.json::<Value>().await.unwrap(),
            json!({"ok": true, "outcome": "processed"})
        );

        // 5. Account-status webhook with wrong account_scope_id is ignored without mutating Tenant A;
        //    matching scope transitions ONLY Tenant A while leaving Tenant B healthy.
        let bad_status_body = serde_json::to_vec(&json!({
            "id": "evt_ss_st_bad_scope",
            "type": "account.status.disconnected",
            "account_id": "acc_ss_cb_1",
            "account_scope_id": "scope_foreign_99",
            "payload": {"reason": "token_revoked"}
        }))
        .unwrap();
        let r_bad_st = http
            .post(srv.url(ACCOUNT_STATUS_PATH))
            .header(
                "unipile-signature",
                sign_v2(V2_STATUS_SECRET, now, &bad_status_body),
            )
            .body(bad_status_body)
            .send()
            .await
            .unwrap();
        assert_eq!(r_bad_st.status(), StatusCode::OK);
        assert_eq!(
            r_bad_st.json::<Value>().await.unwrap(),
            json!({"ok": true, "outcome": "ignored"})
        );
        let st1_still_ok: String = sqlx::query_scalar(
            "SELECT status FROM unipile_accounts WHERE workspace_id=$1 AND sender_id=$2",
        )
        .bind(w1.workspace_id)
        .bind(s1)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(st1_still_ok, "ok");

        let good_status_body = serde_json::to_vec(&json!({
            "id": "evt_ss_st_good_scope",
            "type": "account.status.disconnected",
            "account_id": "acc_ss_cb_1",
            "account_scope_id": SS_SCOPE,
            "payload": {"reason": "token_revoked"}
        }))
        .unwrap();
        let r_good_st = http
            .post(srv.url(ACCOUNT_STATUS_PATH))
            .header(
                "unipile-signature",
                sign_v2(V2_STATUS_SECRET, now, &good_status_body),
            )
            .body(good_status_body)
            .send()
            .await
            .unwrap();
        assert_eq!(r_good_st.status(), StatusCode::OK);
        assert_eq!(
            r_good_st.json::<Value>().await.unwrap(),
            json!({"ok": true, "outcome": "processed"})
        );
        let st1_after: String = sqlx::query_scalar(
            "SELECT status FROM unipile_accounts WHERE workspace_id=$1 AND sender_id=$2",
        )
        .bind(w1.workspace_id)
        .bind(s1)
        .fetch_one(&db)
        .await
        .unwrap();
        let st2_after: String = sqlx::query_scalar(
            "SELECT status FROM unipile_accounts WHERE workspace_id=$1 AND sender_id=$2",
        )
        .bind(w2.workspace_id)
        .bind(s2)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(st1_after, "credentials_required");
        assert_eq!(st2_after, "ok");
    })
    .await;

    mock_handle.abort();
}
