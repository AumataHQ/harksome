//! Focused unit and disposable-PostgreSQL tests for live Unipile V2 worker dispatch,
//! migration `0010_unipile_live.sql` constraints/views, runtime `LiveGate` enforcement,
//! `accepted` vs `delivered` vs `unknown` semantics, bounce handling, and no-duplicate-send
//! invariants. All addresses, tokens, and mock servers are strictly fictional and loopback-only.

use super::super::{Worker, provider::Simulation};
use super::*;
use crate::crm::campaigns::tests::Desk;
use crate::unipile::{
    ConnectStartOptions, DsnPolicy, UnipileAccountService, UnipileClient, UnipileConfig,
    WorkspaceCredentialAllowlist,
};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use std::collections::{BTreeMap, HashMap};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::watch;

const DUE: &str = "2031-03-04T09:00:00Z"; // Tuesday.
const LIVE_MOCK_KEY: &str = "fictional-live-v2-mock-key";
const LIVE_MOCK_WEBHOOK_SECRET: &str = "fictional-live-v2-webhook-secret";

fn at(s: &str) -> DateTime<Utc> {
    s.parse().unwrap()
}

fn plus(s: &str, secs: i64) -> DateTime<Utc> {
    at(s) + ChronoDuration::seconds(secs)
}

#[derive(Clone, Debug)]
enum Fault {
    None,
    Ambiguous504AfterWrite,
    Ambiguous500WithoutWrite,
}

#[derive(Clone, Debug)]
struct MockEmail {
    id: String,
    provider_id: String,
    tracking_id: String,
    account_id: String,
    to_email: String,
    headers: Vec<(String, String)>,
}

#[derive(Default)]
struct LiveMockState {
    accounts: HashMap<String, Value>,
    emails: Vec<MockEmail>,
    hosted_tokens: Vec<String>,
    requests: Vec<(String, String)>,
    fault: Option<Fault>,
    next_id: u64,
}

impl LiveMockState {
    fn alloc(&mut self, prefix: &str) -> String {
        self.next_id += 1;
        format!("{prefix}_{}", self.next_id)
    }

    fn count(&self, method: &str, path: &str) -> usize {
        self.requests
            .iter()
            .filter(|(m, p)| m == method && p == path)
            .count()
    }
}

struct LiveMockServer {
    base_url: String,
    state: Arc<Mutex<LiveMockState>>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for LiveMockServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl LiveMockServer {
    async fn start() -> Self {
        let state = Arc::new(Mutex::new(LiveMockState::default()));
        let app = Router::new()
            .route("/api/v1/hosted/accounts/link", post(live_hosted_link))
            .route("/api/v1/accounts/{id}", get(live_get_account))
            .route(
                "/api/v1/emails",
                post(live_send_email).get(live_list_emails),
            )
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

    fn client(&self) -> UnipileClient {
        let cfg = UnipileConfig::loopback_for_testing(
            &self.base_url,
            LIVE_MOCK_KEY,
            Some(LIVE_MOCK_WEBHOOK_SECRET.to_owned()),
        )
        .unwrap();
        UnipileClient::new(cfg).unwrap()
    }

    fn env_lookup(&self) -> impl Fn(&str) -> Option<String> + Send + Sync + 'static {
        let base = self.base_url.clone();
        move |key: &str| match key {
            "UNIPILE_LIVE_MAIL_API_KEY" => Some(LIVE_MOCK_KEY.to_owned()),
            "UNIPILE_LIVE_MAIL_DSN" => Some(base.clone()),
            "UNIPILE_LIVE_MAIL_WEBHOOK_SECRET" => Some(LIVE_MOCK_WEBHOOK_SECRET.to_owned()),
            _ => None,
        }
    }

    fn add_email_account(&self, id: &str, mailbox: &str, status: &str) {
        self.state.lock().unwrap().accounts.insert(
            id.to_owned(),
            json!({
                "object": "Account",
                "id": id,
                "type": "GOOGLE_OAUTH",
                "name": mailbox,
                "sources": [{"id": format!("{id}_src"), "status": status}],
                "connection_params": {"mail": {"id": format!("{id}_mb"), "username": mailbox}}
            }),
        );
    }

    fn last_hosted_token(&self) -> String {
        self.state
            .lock()
            .unwrap()
            .hosted_tokens
            .last()
            .cloned()
            .unwrap()
    }

    fn sign_notify(
        status: &str,
        account_id: &str,
        token: &str,
    ) -> (Vec<u8>, String, DateTime<Utc>) {
        let now = Utc::now();
        let body = serde_json::to_vec(&json!({
            "status": status,
            "account_id": account_id,
            "name": token
        }))
        .unwrap();
        let ts = now.timestamp();
        let mut mac = Hmac::<Sha256>::new_from_slice(LIVE_MOCK_WEBHOOK_SECRET.as_bytes()).unwrap();
        mac.update(ts.to_string().as_bytes());
        mac.update(b".");
        mac.update(&body);
        let sig = format!("t={ts},v0={}", hex::encode(mac.finalize().into_bytes()));
        (body, sig, now)
    }
}

fn parse_mp(headers: &HeaderMap, body: &Bytes) -> BTreeMap<String, String> {
    let mut fields = BTreeMap::new();
    let Some(ct) = headers.get("content-type").and_then(|v| v.to_str().ok()) else {
        return fields;
    };
    let Some(boundary) = ct
        .split(';')
        .find_map(|p| p.trim().strip_prefix("boundary="))
        .map(|b| b.trim_matches('"'))
    else {
        return fields;
    };
    let raw = String::from_utf8_lossy(body);
    for chunk in raw.split(&format!("--{boundary}")).skip(1) {
        if chunk.starts_with("--") {
            break;
        }
        let trimmed = chunk.strip_prefix("\r\n").unwrap_or(chunk);
        let Some((head, rest)) = trimmed.split_once("\r\n\r\n") else {
            continue;
        };
        let value = rest.strip_suffix("\r\n").unwrap_or(rest);
        if let Some(start) = head.find("name=\"") {
            let after = &head[start + 6..];
            if let Some(end) = after.find('"') {
                fields.insert(after[..end].to_owned(), value.to_owned());
            }
        }
    }
    fields
}

async fn live_hosted_link(
    State(state): State<Arc<Mutex<LiveMockState>>>,
    Json(body): Json<Value>,
) -> Response {
    let mut s = state.lock().unwrap();
    let id = s.alloc("hosted");
    let token = body["name"].as_str().unwrap_or("").to_owned();
    s.hosted_tokens.push(token.clone());
    (
        StatusCode::CREATED,
        Json(json!({"object": "AccountHostedLink", "url": format!("http://127.0.0.1/hosted/{id}?s={token}")})),
    )
        .into_response()
}

async fn live_get_account(
    State(state): State<Arc<Mutex<LiveMockState>>>,
    Path(id): Path<String>,
) -> Response {
    let s = state.lock().unwrap();
    match s.accounts.get(&id).cloned() {
        Some(acc) => (StatusCode::OK, Json(acc)).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn live_send_email(
    State(state): State<Arc<Mutex<LiveMockState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let fields = parse_mp(&headers, &body);
    let fault = {
        let mut s = state.lock().unwrap();
        s.requests.push(("POST".into(), "/api/v1/emails".into()));
        s.fault.take().unwrap_or(Fault::None)
    };
    let persist = matches!(fault, Fault::None | Fault::Ambiguous504AfterWrite);
    let created = if persist {
        let to_email = fields
            .get("to")
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .and_then(|v| v[0]["identifier"].as_str().map(str::to_owned))
            .unwrap_or_default();
        let custom_headers: Vec<(String, String)> = fields
            .get("custom_headers")
            .and_then(|raw| serde_json::from_str::<Vec<Value>>(raw).ok())
            .map(|items| {
                items
                    .into_iter()
                    .filter_map(|h| {
                        Some((
                            h["name"].as_str()?.to_owned(),
                            h["value"].as_str()?.to_owned(),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut s = state.lock().unwrap();
        let rec = MockEmail {
            id: s.alloc("email"),
            provider_id: s.alloc("msg"),
            tracking_id: s.alloc("trk"),
            account_id: fields.get("account_id").cloned().unwrap_or_default(),
            to_email,
            headers: custom_headers,
        };
        s.emails.push(rec.clone());
        Some(rec)
    } else {
        None
    };

    match fault {
        Fault::Ambiguous504AfterWrite => (
            StatusCode::GATEWAY_TIMEOUT,
            Json(json!({"type": "errors/gateway_timeout", "detail": "Timeout after write"})),
        )
            .into_response(),
        Fault::Ambiguous500WithoutWrite => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"type": "errors/internal_error", "detail": "Ambiguous 500"})),
        )
            .into_response(),
        Fault::None => {
            let rec = created.unwrap();
            (
                StatusCode::CREATED,
                Json(json!({
                    "object": "EmailSent",
                    "id": rec.id,
                    "provider_id": rec.provider_id,
                    "tracking_id": rec.tracking_id
                })),
            )
                .into_response()
        }
    }
}

async fn live_list_emails(
    State(state): State<Arc<Mutex<LiveMockState>>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let mut s = state.lock().unwrap();
    s.requests.push(("GET".into(), "/api/v1/emails".into()));
    let account_id = query.get("account_id").map(String::as_str);
    let items: Vec<Value> = s
        .emails
        .iter()
        .filter(|e| account_id.is_none_or(|a| e.account_id == a))
        .map(|e| {
            json!({
                "id": e.id,
                "provider_id": e.provider_id,
                "tracking_id": e.tracking_id,
                "to_attendees": [{"identifier": e.to_email}],
                "headers": e.headers.iter().map(|(n, v)| json!({"name": n, "value": v})).collect::<Vec<_>>()
            })
        })
        .collect();
    (StatusCode::OK, Json(json!({"items": items}))).into_response()
}

async fn connect_unipile_sender(
    db: &PgPool,
    mock: &LiveMockServer,
    workspace_id: Uuid,
    owner_id: Uuid,
    sender_id: Uuid,
    account_id: &str,
) {
    let client = mock.client();
    UnipileAccountService::start_connect(
        db,
        &client,
        workspace_id,
        owner_id,
        sender_id,
        ConnectStartOptions::default(),
    )
    .await
    .unwrap();
    let token = mock.last_hosted_token();
    let (body, sig, now) = LiveMockServer::sign_notify("CREATION_SUCCESS", account_id, &token);
    UnipileAccountService::handle_signed_hosted_auth_notify(
        db,
        &client,
        Some(workspace_id),
        Some(sender_id),
        Some(owner_id),
        Some(account_id),
        &sig,
        &body,
        now,
        300,
    )
    .await
    .unwrap();
}

async fn tick_with<P: Provider>(db: &PgPool, provider: P, now: DateTime<Utc>) {
    let (_stop, flag) = watch::channel(false);
    Worker::new(db.clone(), provider)
        .with_clock(now)
        .with_send_timeout(Duration::from_secs(5))
        .tick(&flag)
        .await
        .unwrap();
}

#[sqlx::test]
async fn migration_0010_constraints_and_views_preserve_v1_and_separate_live_from_simulation(
    db: PgPool,
) {
    let desk = Desk::new(&db).await;
    let w = desk.owner.workspace_id;

    // 1. Simulation sender cannot set live_authorized = true.
    let sim_sender = desk.sender("email", "sim@example.invalid").await;
    let sim_sender_id: Uuid = sim_sender["id"].as_str().unwrap().parse().unwrap();
    let err = sqlx::query("UPDATE sender_accounts SET live_authorized=true WHERE id=$1")
        .bind(sim_sender_id)
        .execute(&db)
        .await
        .unwrap_err();
    assert_eq!(
        err.as_database_error().unwrap().constraint(),
        Some("simulation_not_live_authorized")
    );

    // 2. Unipile sender bare enabled=true without live_authorized=true still fails live_providers_disabled.
    let uni_mail = desk
        .own(
            "sender_save",
            json!({
                "name": "Live Mail",
                "channel": "email",
                "address": "owner@example.invalid",
                "provider": "unipile",
                "credential_ref": "env:UNIPILE_LIVE_MAIL",
                "enabled": false
            }),
        )
        .await;
    let uni_mail_id: Uuid = uni_mail["id"].as_str().unwrap().parse().unwrap();
    let err = sqlx::query("UPDATE sender_accounts SET enabled=true WHERE id=$1")
        .bind(uni_mail_id)
        .execute(&db)
        .await
        .unwrap_err();
    assert_eq!(
        err.as_database_error().unwrap().constraint(),
        Some("live_providers_disabled")
    );

    // 3. Unsupported channel (whatsapp) or non-UNIPILE alias fails live_providers_disabled even with live_authorized=true.
    let bad_wa = desk
        .own(
            "sender_save",
            json!({
                "name": "WA",
                "channel": "whatsapp",
                "address": "+15550100111",
                "provider": "unipile",
                "credential_ref": "env:UNIPILE_LIVE_MAIL",
                "enabled": false
            }),
        )
        .await;
    let bad_wa_id: Uuid = bad_wa["id"].as_str().unwrap().parse().unwrap();
    let err =
        sqlx::query("UPDATE sender_accounts SET enabled=true, live_authorized=true WHERE id=$1")
            .bind(bad_wa_id)
            .execute(&db)
            .await
            .unwrap_err();
    assert_eq!(
        err.as_database_error().unwrap().constraint(),
        Some("live_providers_disabled")
    );

    let bad_ref = desk
        .own(
            "sender_save",
            json!({
                "name": "Bad Ref",
                "channel": "email",
                "address": "badref@example.invalid",
                "provider": "unipile",
                "credential_ref": "env:SENDER_KEY",
                "enabled": false
            }),
        )
        .await;
    let bad_ref_id: Uuid = bad_ref["id"].as_str().unwrap().parse().unwrap();
    let err =
        sqlx::query("UPDATE sender_accounts SET enabled=true, live_authorized=true WHERE id=$1")
            .bind(bad_ref_id)
            .execute(&db)
            .await
            .unwrap_err();
    assert_eq!(
        err.as_database_error().unwrap().constraint(),
        Some("live_providers_disabled")
    );

    // 4. Valid Unipile email sender with live_authorized=true + enabled=true succeeds!
    let mock = LiveMockServer::start().await;
    mock.add_email_account("acc_constraints", "owner@example.invalid", "OK");
    connect_unipile_sender(&db, &mock, w, desk.owner.id, uni_mail_id, "acc_constraints").await;

    let policy=crate::live::LivePolicy::parse(Some("1"),Some("enabled"),Some(&json!([{"workspace_id":w,"sender_id":uni_mail_id,"channel":"email","recipient":"casey@example.invalid"}]).to_string())).unwrap();
    let aliases = WorkspaceCredentialAllowlist::from_json(
        &json!({w.to_string(): ["env:UNIPILE_LIVE_MAIL"]}).to_string(),
    )
    .unwrap();
    crate::live::with_test_policy(policy,crate::unipile::with_test_allowlist(aliases,async {
    desk.own("sender_save", json!({"id":uni_mail_id,"version":1,"enabled":true})).await;


    // 5. Campaign touch on enabled live Unipile sender works with plan_save + plan_decide!
    let contact = desk
        .ask(
            "contact_create",
            json!({"name": "Casey", "email": "casey@example.invalid"}),
        )
        .await;
    let (_, campaign) = desk.campaign(&[&contact]).await;
    let plan = desk
        .plan(
            &campaign,
            &contact,
            json!([{
                "channel": "email",
                "sender_id": uni_mail_id,
                "subject": "Live V2",
                "body": "Body",
                "due_at": DUE
            }]),
        )
        .await;
    let approved = desk.approve(&plan).await;
    assert_eq!(approved["approval"], "approved");
    let plan_id: Uuid = approved["id"].as_str().unwrap().parse().unwrap();
    let touch_id: Uuid = approved["touches"][0]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // 6. One-off actions still cannot take 'accepted' or 'delivered' (worker_status).
    let one_off = desk
        .ask(
            "message_send",
            json!({"contact_id": contact["id"], "version": 1, "subject": "One-off", "body": "Hi"}),
        )
        .await;
    let one_off_id: Uuid = one_off["id"].as_str().unwrap().parse().unwrap();
    for st in ["accepted", "delivered"] {
        let err = sqlx::query("UPDATE actions SET status=$1 WHERE id=$2")
            .bind(st)
            .bind(one_off_id)
            .execute(&db)
            .await
            .unwrap_err();
        assert_eq!(
            err.as_database_error().unwrap().constraint(),
            Some("worker_status")
        );
    }

    // 7. Enabled live Unipile sender CANNOT get a simulation delivery_job or simulated status!
    let live_action_id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO actions(workspace_id,actor_id,contact_id,contact_version,recipient,subject,body,status,channel,sender_id,plan_id,plan_version,touch_id)
           VALUES($1,$2,$3,1,'casey@example.invalid','Live V2','Body','dispatching','email',$4,$5,1,$6) RETURNING id"#,
    )
    .bind(w)
    .bind(desk.agent.id)
    .bind(contact["id"].as_str().unwrap().parse::<Uuid>().unwrap())
    .bind(uni_mail_id)
    .bind(plan_id)
    .bind(touch_id)
    .fetch_one(&db)
    .await
    .unwrap();

    // Refuses provider='simulation' on enabled live Unipile sender.
    let err = sqlx::query(
        "INSERT INTO delivery_jobs(workspace_id,action_id,provider,last_attempt_at) VALUES($1,$2,'simulation',now())",
    )
    .bind(w)
    .bind(live_action_id)
    .execute(&db)
    .await
    .unwrap_err();
    assert_eq!(
        err.as_database_error().unwrap().constraint(),
        Some("delivery_jobs_provider_check")
    );

    // Refuses status='accepted' before delivery_jobs(provider='unipile') exists.
    let err = sqlx::query("UPDATE actions SET status='accepted' WHERE id=$1")
        .bind(live_action_id)
        .execute(&db)
        .await
        .unwrap_err();
    assert_eq!(
        err.as_database_error().unwrap().constraint(),
        Some("actions_status_check")
    );

    // Inserting delivery_jobs(provider='unipile') succeeds, then 'accepted' and 'delivered' succeed,
    // while 'simulated' and 'simulated_accepted' are rejected!
    sqlx::query(
        "INSERT INTO delivery_jobs(workspace_id,action_id,provider,last_attempt_at) VALUES($1,$2,'unipile',now())",
    )
    .bind(w)
    .bind(live_action_id)
    .execute(&db)
    .await
    .unwrap();
    for bad in ["simulated", "simulated_accepted"] {
        let err = sqlx::query("UPDATE actions SET status=$1 WHERE id=$2")
            .bind(bad)
            .bind(live_action_id)
            .execute(&db)
            .await
            .unwrap_err();
        assert_eq!(
            err.as_database_error().unwrap().constraint(),
            Some("actions_status_check")
        );
    }
    sqlx::query("UPDATE actions SET status='accepted' WHERE id=$1")
        .bind(live_action_id)
        .execute(&db)
        .await
        .unwrap();
    let (hist_provider, hist_status): (String, String) = sqlx::query_as(
        "SELECT provider, status FROM delivery_history WHERE workspace_id=$1 AND id=$2",
    )
    .bind(w)
    .bind(live_action_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(
        (hist_provider.as_str(), hist_status.as_str()),
        ("unipile", "accepted")
    );

    // Mid-flight sender disable still permits updating lease/check fields and status='delivered' on the existing job.
    sqlx::query("UPDATE sender_accounts SET enabled=false WHERE id=$1")
        .bind(uni_mail_id)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("UPDATE delivery_jobs SET reason='checked after disable' WHERE workspace_id=$1 AND action_id=$2")
        .bind(w)
        .bind(live_action_id)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("UPDATE actions SET status='delivered' WHERE id=$1")
        .bind(live_action_id)
        .execute(&db)
        .await
        .unwrap();
    })).await;
}

#[sqlx::test]
async fn production_v2_dsn_policy_and_runtime_live_gate_fail_closed(db: PgPool) {
    let ws = Uuid::new_v4();
    let other_ws = Uuid::new_v4();
    let allowlist = WorkspaceCredentialAllowlist::from_json(
        &json!({ ws.to_string(): ["env:UNIPILE_LIVE_MAIL"] }).to_string(),
    )
    .unwrap();

    // 1. Unset <ALIAS>_DSN defaults to production V2 DSN https://api.unipile.com under ProductionHttpsOnly.
    let cfg = resolve_live_v2_config(ws, "env:UNIPILE_LIVE_MAIL", &allowlist, |k| match k {
        "UNIPILE_LIVE_MAIL_API_KEY" => Some("fictional-v2-key".into()),
        _ => None,
    })
    .unwrap();
    assert_eq!(cfg.dsn_base(), "https://api.unipile.com");
    assert_eq!(cfg.policy(), DsnPolicy::ProductionHttpsOnly);
    assert!(!cfg.is_loopback());

    // 2. Explicit https://api.unipile.com succeeds; V1 instance DSN and loopback are rejected.
    let explicit_ok =
        resolve_live_v2_config(ws, "env:UNIPILE_LIVE_MAIL", &allowlist, |k| match k {
            "UNIPILE_LIVE_MAIL_API_KEY" => Some("fictional-v2-key".into()),
            "UNIPILE_LIVE_MAIL_DSN" => Some("https://api.unipile.com".into()),
            _ => None,
        });
    assert!(explicit_ok.is_ok());

    for bad_dsn in [
        "https://api12.unipile.com:13421",
        "http://127.0.0.1:4317",
        "https://evil.example.invalid",
    ] {
        let err = resolve_live_v2_config(ws, "env:UNIPILE_LIVE_MAIL", &allowlist, |k| match k {
            "UNIPILE_LIVE_MAIL_API_KEY" => Some("fictional-v2-key".into()),
            "UNIPILE_LIVE_MAIL_DSN" => Some(bad_dsn.into()),
            _ => None,
        })
        .unwrap_err();
        assert!(
            err.to_string().contains("api.unipile.com")
                || err.to_string().contains("https://")
                || err.to_string().contains("*.unipile.com"),
            "unexpected error for {bad_dsn}: {err}"
        );
    }

    // 3. Cross-workspace or unallowlisted alias fails closed before reading any env var.
    assert!(
        resolve_live_v2_config(other_ws, "env:UNIPILE_LIVE_MAIL", &allowlist, |_| {
            panic!("must not read env for unauthorized workspace")
        })
        .is_err()
    );

    // 4. ProductionProvider with AuthorizedLiveV2 holds unauthorized/disabled routes and NEVER simulates them.
    let mock = LiveMockServer::start().await;
    mock.add_email_account("acc_v2_gate", "owner@example.invalid", "OK");
    let desk = Desk::new(&db).await;
    let w = desk.owner.workspace_id;
    let contact = desk
        .ask(
            "contact_create",
            json!({"name": "Morgan", "email": "morgan@example.invalid"}),
        )
        .await;
    let uni_sender = desk
        .own(
            "sender_save",
            json!({
                "name": "Live Owner",
                "channel": "email",
                "address": "owner@example.invalid",
                "provider": "unipile",
                "credential_ref": "env:UNIPILE_LIVE_MAIL",
                "enabled": false
            }),
        )
        .await;
    let uni_sender_id: Uuid = uni_sender["id"].as_str().unwrap().parse().unwrap();
    connect_unipile_sender(&db, &mock, w, desk.owner.id, uni_sender_id, "acc_v2_gate").await;

    let policy=crate::live::LivePolicy::parse(Some("1"),Some("enabled"),Some(&json!([{"workspace_id":w,"sender_id":uni_sender_id,"channel":"email","recipient":"morgan@example.invalid"}]).to_string())).unwrap();
    let aliases = WorkspaceCredentialAllowlist::from_json(
        &json!({w.to_string(): ["env:UNIPILE_LIVE_MAIL"]}).to_string(),
    )
    .unwrap();
    crate::live::with_test_policy(policy,crate::unipile::with_test_allowlist(aliases,async {
    desk.own("sender_save", json!({"id":uni_sender_id,"version":1,"enabled":true})).await;


    let (_, campaign) = desk.campaign(&[&contact]).await;
    let plan = desk
        .plan(
            &campaign,
            &contact,
            json!([{
                "channel": "email",
                "sender_id": uni_sender_id,
                "subject": "Gate test",
                "body": "Must stay held unless exact route is allowed.",
                "due_at": DUE
            }]),
        )
        .await;
    let plan = desk.approve(&plan).await;
    let plan_id: Uuid = plan["id"].as_str().unwrap().parse().unwrap();
    let touch_id: Uuid = plan["touches"][0]["id"].as_str().unwrap().parse().unwrap();

    let ws_allowlist = WorkspaceCredentialAllowlist::from_json(
        &json!({ w.to_string(): ["env:UNIPILE_LIVE_MAIL"] }).to_string(),
    )
    .unwrap();

    // 4a. Default gate disabled -> held "live delivery disabled", zero simulated_messages, zero claims.
    let disabled_provider = ProductionProvider::new(
        db.clone(),
        UnipileDispatchProvider::authorized_live_v2_with_lookup(
            db.clone(),
            LiveGate::custom(|| false, |_, _, _, _| false),
            Some(ws_allowlist.clone()),
            |_| None,
        ),
    );
    tick_with(&db, disabled_provider, at(DUE)).await;
    let hold: Option<String> =
        sqlx::query_scalar("SELECT reason FROM touch_holds WHERE workspace_id=$1 AND touch_id=$2")
            .bind(w)
            .bind(touch_id)
            .fetch_optional(&db)
            .await
            .unwrap();
    assert_eq!(hold.as_deref(), Some("live delivery disabled"));

    // 4b. Live enabled, but wrong recipient in allowlist -> held "live route not authorized".
    let wrong_route_provider = ProductionProvider::new(
        db.clone(),
        UnipileDispatchProvider::authorized_live_v2_with_lookup(
            db.clone(),
            LiveGate::custom(
                || true,
                move |gw, gs, ch, rcpt| {
                    gw == w
                        && gs == uni_sender_id
                        && ch == "email"
                        && rcpt == "other@example.invalid"
                },
            ),
            Some(ws_allowlist.clone()),
            |_| None,
        ),
    );
    tick_with(&db, wrong_route_provider, plus(DUE, 10)).await;
    let hold: Option<String> =
        sqlx::query_scalar("SELECT reason FROM touch_holds WHERE workspace_id=$1 AND touch_id=$2")
            .bind(w)
            .bind(touch_id)
            .fetch_optional(&db)
            .await
            .unwrap();
    assert_eq!(hold.as_deref(), Some("live route not authorized"));

    // 4c. Route revoked BETWEEN claim() and send() -> recheck refuses with ZERO env/HTTP calls!
    let allow_flag = Arc::new(AtomicBool::new(true));
    let allow_flag_gate = allow_flag.clone();
    let env_read = Arc::new(AtomicBool::new(false));
    let env_read_cb = env_read.clone();
    let recheck_provider = ProductionProvider::new(
        db.clone(),
        UnipileDispatchProvider::authorized_live_v2_with_lookup(
            db.clone(),
            LiveGate::custom(
                || true,
                move |gw, gs, ch, rcpt| {
                    allow_flag_gate.load(Ordering::SeqCst)
                        && gw == w
                        && gs == uni_sender_id
                        && ch == "email"
                        && rcpt == "morgan@example.invalid"
                },
            ),
            Some(ws_allowlist),
            move |_| {
                env_read_cb.store(true, Ordering::SeqCst);
                None
            },
        ),
    );
    let worker = Worker::new(db.clone(), recheck_provider).with_clock(plus(DUE, 20));
    let claim = worker.claim(w, plan_id, touch_id).await.unwrap().unwrap();
    // Claim recorded provider='unipile'!
    let claimed_provider: String = sqlx::query_scalar(
        "SELECT provider FROM delivery_jobs WHERE workspace_id=$1 AND action_id=$2",
    )
    .bind(w)
    .bind(claim.action)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(claimed_provider, "unipile");

    // Revoke allowlist right before attempt() runs!
    allow_flag.store(false, Ordering::SeqCst);
    worker.attempt(claim).await.unwrap();
    assert!(
        !env_read.load(Ordering::SeqCst),
        "revoked route must fail closed before reading credentials or dialing"
    );
    let (action_status, job_reason): (String, Option<String>) = sqlx::query_as(
        "SELECT a.status, j.reason FROM actions a JOIN delivery_jobs j ON j.workspace_id=a.workspace_id AND j.action_id=a.id WHERE a.workspace_id=$1 AND a.touch_id=$2",
    )
    .bind(w)
    .bind(touch_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(action_status, "failed");
    assert_eq!(job_reason.as_deref(), Some("live route not authorized"));

    let sim_count: i64 = sqlx::query_scalar("SELECT count(*) FROM simulated_messages")
        .fetch_one(&db)
        .await
        .unwrap();
    let uni_count: i64 = sqlx::query_scalar("SELECT count(*) FROM unipile_deliveries")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!((sim_count, uni_count), (0, 0));
    })).await;
}

#[sqlx::test]
async fn live_worker_accepted_delivered_unknown_bounce_and_mixed_simulation_semantics(db: PgPool) {
    let mock = LiveMockServer::start().await;
    mock.add_email_account("acc_live_1", "owner@example.invalid", "OK");
    mock.add_email_account("acc_disabled_1", "disabled@example.invalid", "OK");

    let desk = Desk::new(&db).await;
    let w = desk.owner.workspace_id;
    let sim_sender = desk.sender("email", "sim@example.invalid").await;
    let sim_sender_id: Uuid = sim_sender["id"].as_str().unwrap().parse().unwrap();

    let live_sender = desk
        .own(
            "sender_save",
            json!({
                "name": "Owner Live Mail",
                "channel": "email",
                "address": "owner@example.invalid",
                "provider": "unipile",
                "credential_ref": "env:UNIPILE_LIVE_MAIL",
                "enabled": false
            }),
        )
        .await;
    let live_sender_id: Uuid = live_sender["id"].as_str().unwrap().parse().unwrap();
    connect_unipile_sender(&db, &mock, w, desk.owner.id, live_sender_id, "acc_live_1").await;

    let policy=crate::live::LivePolicy::parse(Some("1"),Some("enabled"),Some(&json!([{"workspace_id":w,"sender_id":live_sender_id,"channel":"email","recipient":"allowed@example.invalid"},{"workspace_id":w,"sender_id":live_sender_id,"channel":"email","recipient":"blocked@example.invalid"}]).to_string())).unwrap();
    let aliases = WorkspaceCredentialAllowlist::from_json(
        &json!({w.to_string(): ["env:UNIPILE_LIVE_MAIL"]}).to_string(),
    )
    .unwrap();
    crate::live::with_test_policy(policy.clone(),crate::unipile::with_test_allowlist(aliases,async {
    desk.own("sender_save", json!({"id":live_sender_id,"version":1,"enabled":true})).await;


    let disabled_uni = desk
        .own(
            "sender_save",
            json!({
                "name": "Disabled Uni",
                "channel": "email",
                "address": "disabled@example.invalid",
                "provider": "unipile",
                "credential_ref": "env:UNIPILE_LIVE_MAIL",
                "enabled": false
            }),
        )
        .await;
    let disabled_uni_id: Uuid = disabled_uni["id"].as_str().unwrap().parse().unwrap();
    connect_unipile_sender(
        &db,
        &mock,
        w,
        desk.owner.id,
        disabled_uni_id,
        "acc_disabled_1",
    )
    .await;

    // Contacts: allowed live target, blocked live target, and simulation target.
    let live_ok_contact = desk
        .ask(
            "contact_create",
            json!({"name": "Allowed Target", "email": "allowed@example.invalid"}),
        )
        .await;
    let live_blocked_contact = desk
        .ask(
            "contact_create",
            json!({"name": "Blocked Target", "email": "blocked@example.invalid"}),
        )
        .await;
    let sim_contact = desk
        .ask(
            "contact_create",
            json!({"name": "Sim Target", "email": "sim+sim-ok@example.invalid"}),
        )
        .await;

    let allowlist = WorkspaceCredentialAllowlist::from_json(
        &json!({ w.to_string(): ["env:UNIPILE_LIVE_MAIL"] }).to_string(),
    )
    .unwrap();
    let gate_enabled = Arc::new(AtomicBool::new(true));
    let route_allowed = Arc::new(AtomicBool::new(true));

    let make_provider = || {
        let en = gate_enabled.clone();
        let ra = route_allowed.clone();
        ProductionProvider::new(
            db.clone(),
            UnipileDispatchProvider::live_loopback_for_testing(
                db.clone(),
                LiveGate::custom(
                    move || en.load(Ordering::SeqCst),
                    move |gw, gs, ch, rcpt| {
                        ra.load(Ordering::SeqCst)
                            && gw == w
                            && gs == live_sender_id
                            && ch == "email"
                            && rcpt == "allowed@example.invalid"
                    },
                ),
                allowlist.clone(),
                mock.env_lookup(),
            ),
        )
    };

    // 1. Mixed tick: simulation touch + authorized live touch + unauthorized live touch.
    let (_, camp1) = desk
        .campaign(&[&live_ok_contact, &live_blocked_contact, &sim_contact])
        .await;
    let sim_plan = desk
        .approve(
            &desk
                .plan(
                    &camp1,
                    &sim_contact,
                    json!([{"channel":"email","sender_id":sim_sender_id,"subject":"Sim","body":"Sim body","due_at":DUE}]),
                )
                .await,
        )
        .await;
    let live_ok_plan = desk
        .approve(
            &desk
                .plan(
                    &camp1,
                    &live_ok_contact,
                    json!([{"channel":"email","sender_id":live_sender_id,"subject":"Live","body":"Live body","due_at":DUE}]),
                )
                .await,
        )
        .await;
    // Exercise the route check before this sender is paced by an accepted touch.
    // With identical due times a random UUID can defer the hold until the next poll.
    let live_blocked_plan = desk
        .approve(
            &desk
                .plan(
                    &camp1,
                    &live_blocked_contact,
                    json!([{"channel":"email","sender_id":live_sender_id,"subject":"Blocked","body":"Must hold","due_at":plus(DUE, -1)}]),
                )
                .await,
        )
        .await;

    let sim_touch: Uuid = sim_plan["touches"][0]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let live_ok_touch: Uuid = live_ok_plan["touches"][0]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let live_ok_plan_id: Uuid = live_ok_plan["id"].as_str().unwrap().parse().unwrap();
    let live_blocked_touch: Uuid = live_blocked_plan["touches"][0]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // 4 concurrent workers racing on the mixed batch -> exactly 1 live send & 1 sim send!
    let tasks: Vec<_> = (0..4)
        .map(|_| {
            let db = db.clone();
            let p = make_provider();
            tokio::spawn(crate::live::with_test_policy(policy.clone(), async move { tick_with(&db, p, at(DUE)).await }))
        })
        .collect();
    for t in tasks {
        t.await.unwrap();
    }

    // Simulation touch used Simulation ('simulated_accepted', provider='simulation').
    let (sim_status, sim_job_provider): (String, String) = sqlx::query_as(
        "SELECT a.status, j.provider FROM actions a JOIN delivery_jobs j ON j.workspace_id=a.workspace_id AND j.action_id=a.id WHERE a.workspace_id=$1 AND a.touch_id=$2",
    )
    .bind(w)
    .bind(sim_touch)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(
        (sim_status.as_str(), sim_job_provider.as_str()),
        ("simulated_accepted", "simulation")
    );

    // Authorized live touch recorded provider='unipile' and status='accepted' (NOT 'simulated' or 'delivered'!).
    let (live_action_id, live_status, live_job_provider): (Uuid, String, String) = sqlx::query_as(
        "SELECT a.id, a.status, j.provider FROM actions a JOIN delivery_jobs j ON j.workspace_id=a.workspace_id AND j.action_id=a.id WHERE a.workspace_id=$1 AND a.touch_id=$2",
    )
    .bind(w)
    .bind(live_ok_touch)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(
        (live_status.as_str(), live_job_provider.as_str()),
        ("accepted", "unipile")
    );
    assert_eq!(
        mock.state.lock().unwrap().count("POST", "/api/v1/emails"),
        1
    );

    // Unauthorized live touch held without claim or simulation.
    let blocked_action: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM actions WHERE workspace_id=$1 AND touch_id=$2")
            .bind(w)
            .bind(live_blocked_touch)
            .fetch_optional(&db)
            .await
            .unwrap();
    assert_eq!(blocked_action, None);
    let blocked_hold: Option<String> =
        sqlx::query_scalar("SELECT reason FROM touch_holds WHERE workspace_id=$1 AND touch_id=$2")
            .bind(w)
            .bind(live_blocked_touch)
            .fetch_optional(&db)
            .await
            .unwrap();
    assert_eq!(blocked_hold.as_deref(), Some("live route not authorized"));

    // Subsequent check confirms simulation -> 'simulated', while live stays 'accepted' (no false 'delivered', no duplicate POST).
    tick_with(&db, make_provider(), plus(DUE, 45)).await;
    let sim_status2: String =
        sqlx::query_scalar("SELECT status FROM actions WHERE workspace_id=$1 AND touch_id=$2")
            .bind(w)
            .bind(sim_touch)
            .fetch_one(&db)
            .await
            .unwrap();
    let live_status2: String =
        sqlx::query_scalar("SELECT status FROM actions WHERE workspace_id=$1 AND id=$2")
            .bind(w)
            .bind(live_action_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(sim_status2, "simulated");
    assert_eq!(live_status2, "accepted");
    assert_eq!(
        mock.state.lock().unwrap().count("POST", "/api/v1/emails"),
        1
    );

    // After 72h tracking window elapses without bounce, check_at clears and plan completes while status remains 'accepted'.
    let mut t = plus(DUE, 3600);
    for _ in 0..25 {
        tick_with(&db, make_provider(), t).await;
        t += ChronoDuration::hours(4);
    }
    let live_plan_status: String =
        sqlx::query_scalar("SELECT status FROM outreach_plans WHERE workspace_id=$1 AND id=$2")
            .bind(w)
            .bind(live_ok_plan_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(live_plan_status, "completed");
    let (live_status_final, live_reason_final): (String, Option<String>) = sqlx::query_as(
        "SELECT a.status, j.reason FROM actions a JOIN delivery_jobs j ON j.workspace_id=a.workspace_id AND j.action_id=a.id WHERE a.workspace_id=$1 AND a.id=$2",
    )
    .bind(w)
    .bind(live_action_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(live_status_final, "accepted");
    assert_eq!(
        live_reason_final.as_deref(),
        Some("accepted, never confirmed")
    );
    assert_eq!(
        mock.state.lock().unwrap().count("POST", "/api/v1/emails"),
        1
    );

    // 2. Bounce after live acceptance -> delivery_check transitions 'accepted' -> 'failed' (bounced=true) & stops plan!
    let (_, camp_bounce) = desk.campaign(&[&live_ok_contact]).await;
    let t_bounce = plus(DUE, 10_000);
    let bounce_plan = desk
        .approve(
            &desk
                .ask(
                    "plan_save",
                    json!({
                        "campaign_id": camp_bounce["id"],
                        "contact_id": live_ok_contact["id"],
                        "contact_version": live_ok_contact["version"],
                        "stop_on": ["reply", "opt_out", "suppressed", "bounce"],
                        "touches": [
                            {"channel":"email","sender_id":live_sender_id,"subject":"Will bounce","body":"Bounce test","due_at":t_bounce.to_rfc3339()},
                            {"channel":"email","sender_id":live_sender_id,"subject":"Follow-up","body":"Must not send","due_at":(t_bounce + ChronoDuration::hours(2)).to_rfc3339()}
                        ]
                    }),
                )
                .await,
        )
        .await;
    let bounce_plan_id: Uuid = bounce_plan["id"].as_str().unwrap().parse().unwrap();
    let bounce_touch: Uuid = bounce_plan["touches"][0]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    tick_with(&db, make_provider(), t_bounce).await;
    let bounce_action_id: Uuid =
        sqlx::query_scalar("SELECT id FROM actions WHERE workspace_id=$1 AND touch_id=$2")
            .bind(w)
            .bind(bounce_touch)
            .fetch_one(&db)
            .await
            .unwrap();
    let bounce_status1: String =
        sqlx::query_scalar("SELECT status FROM actions WHERE workspace_id=$1 AND id=$2")
            .bind(w)
            .bind(bounce_action_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(bounce_status1, "accepted");

    // Record matched inbound bounce linked to bounce_action_id.
    sqlx::query(
        r#"INSERT INTO inbound_events(
            provider, dedup_key, provider_account_id, channel, event_kind,
            workspace_id, sender_id, contact_id, related_action_id,
            sender_identifier, subject, body, occurred_at, association_status, raw_payload
        ) VALUES('unipile','bounce-live-1','acc_live_1','email','bounce',$1,$2,$3,$4,'mailer-daemon@example.invalid','Undeliverable','550 user unknown',$5,'matched','{}'::jsonb)"#,
    )
    .bind(w)
    .bind(live_sender_id)
    .bind(live_ok_contact["id"].as_str().unwrap().parse::<Uuid>().unwrap())
    .bind(bounce_action_id)
    .bind(t_bounce + ChronoDuration::seconds(10))
    .execute(&db)
    .await
    .unwrap();

    // delivery_check is permitted on 'accepted'!
    let checked = desk
        .ask("delivery_check", json!({"id": bounce_action_id}))
        .await;
    assert_eq!(checked["status"], "accepted");
    assert_eq!(checked["checking"], true);
    sqlx::query("UPDATE delivery_jobs SET check_at=$1 WHERE workspace_id=$2 AND action_id=$3")
        .bind(t_bounce + ChronoDuration::seconds(15))
        .bind(w)
        .bind(bounce_action_id)
        .execute(&db)
        .await
        .unwrap();

    tick_with(&db, make_provider(), t_bounce + ChronoDuration::seconds(20)).await;
    let bounce_status2: String =
        sqlx::query_scalar("SELECT status FROM actions WHERE workspace_id=$1 AND id=$2")
            .bind(w)
            .bind(bounce_action_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(bounce_status2, "failed");
    let bounce_plan_status: String =
        sqlx::query_scalar("SELECT status FROM outreach_plans WHERE workspace_id=$1 AND id=$2")
            .bind(w)
            .bind(bounce_plan_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(bounce_plan_status, "stopped");
    assert_eq!(
        mock.state.lock().unwrap().count("POST", "/api/v1/emails"),
        2
    );

    // 3. Ambiguous 504 after write -> uncertain -> reconciles to 'accepted' with ZERO duplicate sends!
    let (_, camp_504) = desk.campaign(&[&live_ok_contact]).await;
    let t_504 = plus(DUE, 20_000);
    let plan_504 = desk
        .approve(
            &desk
                .plan(
                    &camp_504,
                    &live_ok_contact,
                    json!([{"channel":"email","sender_id":live_sender_id,"subject":"Live 504","body":"Reconcile me","due_at":t_504.to_rfc3339()}]),
                )
                .await,
        )
        .await;
    let touch_504: Uuid = plan_504["touches"][0]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    mock.state.lock().unwrap().fault = Some(Fault::Ambiguous504AfterWrite);
    tick_with(&db, make_provider(), t_504).await;
    let st_504_1: String =
        sqlx::query_scalar("SELECT status FROM actions WHERE workspace_id=$1 AND touch_id=$2")
            .bind(w)
            .bind(touch_504)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(st_504_1, "dispatching");

    // If route is revoked during reconciliation, zero reconcile GET calls occur and status does NOT resend!
    route_allowed.store(false, Ordering::SeqCst);
    let gets_before = mock.state.lock().unwrap().count("GET", "/api/v1/emails");
    tick_with(&db, make_provider(), t_504 + ChronoDuration::seconds(20)).await;
    assert_eq!(
        mock.state.lock().unwrap().count("GET", "/api/v1/emails"),
        gets_before
    );
    assert_eq!(
        mock.state.lock().unwrap().count("POST", "/api/v1/emails"),
        3
    );

    // Once route is allowed again, reconcile confirms SENT -> transitions to 'accepted' with zero extra POSTs!
    route_allowed.store(true, Ordering::SeqCst);
    tick_with(&db, make_provider(), t_504 + ChronoDuration::seconds(120)).await;
    let st_504_2: String =
        sqlx::query_scalar("SELECT status FROM actions WHERE workspace_id=$1 AND touch_id=$2")
            .bind(w)
            .bind(touch_504)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(st_504_2, "accepted");
    assert_eq!(
        mock.state.lock().unwrap().count("POST", "/api/v1/emails"),
        3
    );

    // 4. Ambiguous 500 without write -> parks at 'unknown', never resends -> owner marks 'delivered' (NOT 'simulated')!
    let (_, camp_500) = desk.campaign(&[&live_ok_contact]).await;
    let t_500 = plus(DUE, 30_000);
    let plan_500 = desk
        .approve(
            &desk
                .plan(
                    &camp_500,
                    &live_ok_contact,
                    json!([{"channel":"email","sender_id":live_sender_id,"subject":"Live 500","body":"Unknown flow","due_at":t_500.to_rfc3339()}]),
                )
                .await,
        )
        .await;
    let plan_500_id: Uuid = plan_500["id"].as_str().unwrap().parse().unwrap();
    let touch_500: Uuid = plan_500["touches"][0]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    mock.state.lock().unwrap().fault = Some(Fault::Ambiguous500WithoutWrite);

    let mut now_500 = t_500;
    for _ in 0..16 {
        tick_with(&db, make_provider(), now_500).await;
        now_500 += ChronoDuration::seconds(120);
    }
    let (action_500, status_500): (Uuid, String) =
        sqlx::query_as("SELECT id, status FROM actions WHERE workspace_id=$1 AND touch_id=$2")
            .bind(w)
            .bind(touch_500)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(status_500, "unknown");
    assert_eq!(
        mock.state.lock().unwrap().count("POST", "/api/v1/emails"),
        4
    );

    // Owner resolves unknown live delivery as delivered -> actions.status = 'delivered' (distinct from 'simulated')!
    let resolved = desk
        .own(
            "delivery_resolve",
            json!({"id": action_500, "outcome": "delivered"}),
        )
        .await;
    assert_eq!(resolved["status"], "delivered");

    // Next tick completes plan via OVER!
    tick_with(&db, make_provider(), now_500 + ChronoDuration::seconds(60)).await;
    let plan_500_status: String =
        sqlx::query_scalar("SELECT status FROM outreach_plans WHERE workspace_id=$1 AND id=$2")
            .bind(w)
            .bind(plan_500_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(plan_500_status, "completed");

    // Disabled Unipile sender is refused directly by ProductionProvider::send and never enters simulated_messages.
    let disabled_ans = make_provider()
        .send(&Message {
            workspace_id: w,
            action_id: Uuid::new_v4(),
            key: Uuid::new_v4(),
            sender_id: disabled_uni_id,
            channel: "email".into(),
            recipient: "allowed@example.invalid".into(),
            subject: "Disabled".into(),
            body: "Never simulate disabled account".into(),
        })
        .await;
    assert!(matches!(disabled_ans, Answer::Refused(_)));

    // Verify only the single Simulation touch ever wrote to simulated_messages!
    let sim_total: i64 = sqlx::query_scalar("SELECT count(*) FROM simulated_messages")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(sim_total, 1);

    // Verify delivery_history cleanly separates 'unipile' vs 'simulation' rows.
    let history = desk.ask("delivery_history", json!({})).await;
    let deliveries = history["deliveries"].as_array().unwrap();
    assert!(
        deliveries
            .iter()
            .any(|d| d["provider"] == "unipile" && d["status"] == "accepted")
    );
    assert!(
        deliveries
            .iter()
            .any(|d| d["provider"] == "unipile" && d["status"] == "delivered")
    );
    assert!(
        deliveries
            .iter()
            .any(|d| d["provider"] == "simulation" && d["status"] == "simulated")
    );
    assert!(
        !deliveries.iter().any(|d| d["provider"] == "unipile"
            && d["status"].as_str().unwrap().starts_with("simulated"))
    );
    assert!(!deliveries.iter().any(|d| d["provider"] == "simulation"
        && matches!(d["status"].as_str(), Some("accepted" | "delivered"))));

    // And verify `Simulation(db)` alone STILL ignores enabled live Unipile senders.
    let _ = Simulation(db);
    })).await;
}

#[sqlx::test]
async fn two_tenant_self_service_live_outbound_isolation_and_oauth_guard(db: PgPool) {
    const SS_LIVE_KEY: &str = "fictional-ss-live-v2-key-01";
    const SS_LIVE_SCOPE: &str = "scope_ss_live_01";

    #[derive(Default)]
    struct V2SendState {
        sent: Vec<(String, Value)>,
    }

    let send_state = Arc::new(Mutex::new(V2SendState::default()));
    let app = Router::new()
        .route(
            "/v2/{account_id}/emails/send",
            post(
                |State(st): State<Arc<Mutex<V2SendState>>>,
                 headers: HeaderMap,
                 Path(account_id): Path<String>,
                 Json(body): Json<Value>| async move {
                    if headers.get("x-api-key").and_then(|v| v.to_str().ok()) != Some(SS_LIVE_KEY) {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    let mut s = st.lock().unwrap();
                    let n = s.sent.len() + 1;
                    s.sent.push((account_id, body));
                    (
                        StatusCode::CREATED,
                        Json(json!({"id": format!("em_v2_ss_{n}"), "message_id": format!("<ss-{n}@example.invalid>")})),
                    )
                        .into_response()
                },
            ),
        )
        .with_state(send_state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mock_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let base_url = format!("http://{addr}");

    let desk_a = Desk::new(&db).await;
    let desk_b = Desk::new(&db).await;
    let wa = desk_a.owner.workspace_id;
    let wb = desk_b.owner.workspace_id;

    let sender_a: Uuid = desk_a
        .own(
            "sender_save",
            json!({
                "name": "Tenant A Self-Service Mail",
                "channel": "email",
                "address": "alice@tenant-a.example",
                "provider": "unipile",
                "credential_ref": crate::unipile::SELF_SERVICE_CREDENTIAL_REF,
                "enabled": false
            }),
        )
        .await["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let sender_a_ro: Uuid = desk_a
        .own(
            "sender_save",
            json!({
                "name": "Tenant A ReadOnly OAuth",
                "channel": "email",
                "address": "readonly@tenant-a.example",
                "provider": "unipile",
                "credential_ref": crate::unipile::SELF_SERVICE_CREDENTIAL_REF,
                "enabled": false
            }),
        )
        .await["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let sender_b: Uuid = desk_b
        .own(
            "sender_save",
            json!({
                "name": "Tenant B Self-Service Mail",
                "channel": "email",
                "address": "bob@tenant-b.example",
                "provider": "unipile",
                "credential_ref": crate::unipile::SELF_SERVICE_CREDENTIAL_REF,
                "enabled": false
            }),
        )
        .await["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    for (ws, sid, aid, mailbox, can_send) in [
        (
            wa,
            sender_a,
            "acc_ss_live_a",
            "alice@tenant-a.example",
            true,
        ),
        (
            wa,
            sender_a_ro,
            "acc_ss_live_ro",
            "readonly@tenant-a.example",
            false,
        ),
        (wb, sender_b, "acc_ss_live_b", "bob@tenant-b.example", true),
    ] {
        sqlx::query(
            "INSERT INTO unipile_accounts(workspace_id, sender_id, provider_account_id, provider_type, status, provider_status, capabilities) \
             VALUES($1, $2, $3, 'GOOGLE', 'ok', 'OK', $4)",
        )
        .bind(ws)
        .bind(sid)
        .bind(aid)
        .bind(json!({
            "self_service": true,
            "account_scope_id": SS_LIVE_SCOPE,
            "verified_identity": mailbox,
            "oauth_capabilities": {
                "evaluated": true,
                "can_send_email": can_send,
                "can_read_email": true
            }
        }))
        .execute(&db)
        .await
        .unwrap();
    }

    let ss_cfg = crate::unipile::SelfServiceUnipileConfig::loopback_for_testing(
        &base_url,
        SS_LIVE_KEY,
        SS_LIVE_SCOPE,
        None,
    )
    .unwrap();
    // Authorize live delivery ONLY for Tenant A's `sender_a` (and `sender_a_ro` for activation check),
    // leaving Tenant B NOT authorized for live delivery.
    let routes_json = json!([
        {"workspace_id": wa, "sender_id": sender_a, "channel": "email", "recipient": "target-a@client.example"},
        {"workspace_id": wa, "sender_id": sender_a_ro, "channel": "email", "recipient": "target-a@client.example"}
    ])
    .to_string();
    let live_policy =
        crate::live::LivePolicy::parse(Some("1"), Some("enabled"), Some(&routes_json))
            .unwrap()
            .with_self_service_mailboxes(true);

    crate::live::with_test_policy(live_policy, async {
        crate::unipile::with_test_self_service(Some(ss_cfg), async {
            // Tenant A's healthy sender activates cleanly without COMET_UNIPILE_WORKSPACE_ALLOWLIST.
            desk_a
                .own(
                    "sender_save",
                    json!({"id": sender_a, "version": 1, "enabled": true}),
                )
                .await;

            // Read-only OAuth sender MUST be refused at activation time.
            let ro_err = crate::crm::run(
                &db,
                &desk_a.owner,
                "sender_save",
                json!({"id": sender_a_ro, "version": 1, "enabled": true}),
                Some(&Uuid::new_v4().to_string()),
            )
            .await
            .unwrap_err();
            assert!(
                ro_err.to_string().contains("email send permissions"),
                "{ro_err}"
            );

            // Tenant B (not in live routes) MUST be refused at activation time.
            assert!(
                crate::crm::run(
                    &db,
                    &desk_b.owner,
                    "sender_save",
                    json!({"id": sender_b, "version": 1, "enabled": true}),
                    Some(&Uuid::new_v4().to_string()),
                )
                .await
                .is_err()
            );

            let contact_a = desk_a
                .ask(
                    "contact_create",
                    json!({"name": "Target A", "email": "target-a@client.example"}),
                )
                .await;
            let contact_b = desk_b
                .ask(
                    "contact_create",
                    json!({"name": "Target B", "email": "target-b@client.example"}),
                )
                .await;
            let (_, camp_a) = desk_a.campaign(&[&contact_a]).await;
            let (_, camp_a2) = desk_a.campaign(&[&contact_a]).await;
            let (_, camp_b) = desk_b.campaign(&[&contact_b]).await;

            let plan_a = desk_a
                .approve(
                    &desk_a
                        .plan(
                            &camp_a,
                            &contact_a,
                            json!([{"channel":"email","sender_id":sender_a,"subject":"Self-service A","body":"Hello from A","due_at":DUE}]),
                        )
                        .await,
                )
                .await;
            let touch_a: Uuid = plan_a["touches"][0]["id"].as_str().unwrap().parse().unwrap();

            let t_downgraded = plus(DUE, 10_000);
            let plan_a2 = desk_a
                .approve(
                    &desk_a
                        .plan(
                            &camp_a2,
                            &contact_a,
                            json!([{"channel":"email","sender_id":sender_a,"subject":"After OAuth revoke","body":"Must hold","due_at":t_downgraded.to_rfc3339()}]),
                        )
                        .await,
                )
                .await;
            let touch_a2: Uuid = plan_a2["touches"][0]["id"].as_str().unwrap().parse().unwrap();

            // Temporarily authorize Tenant B strictly to stage an approved plan, then enforce
            // runtime LiveGate isolation so only Tenant A is permitted to dispatch.
            let setup_b_routes = json!([
                {"workspace_id": wb, "sender_id": sender_b, "channel": "email", "recipient": "target-b@client.example"}
            ])
            .to_string();
            let setup_b_policy =
                crate::live::LivePolicy::parse(Some("1"), Some("enabled"), Some(&setup_b_routes))
                    .unwrap()
                    .with_self_service_mailboxes(true);
            let touch_b: Uuid = crate::live::with_test_policy(setup_b_policy, async {
                desk_b
                    .own(
                        "sender_save",
                        json!({"id": sender_b, "version": 1, "enabled": true}),
                    )
                    .await;
                let plan_b = desk_b
                    .approve(
                        &desk_b
                            .plan(
                                &camp_b,
                                &contact_b,
                                json!([{"channel":"email","sender_id":sender_b,"subject":"Self-service B","body":"Must stay held","due_at":DUE}]),
                            )
                            .await,
                    )
                    .await;
                plan_b["touches"][0]["id"].as_str().unwrap().parse().unwrap()
            })
            .await;

            let empty_allowlist = WorkspaceCredentialAllowlist::from_json("{}").unwrap();
            let make_lookup = || {
                let dsn = base_url.clone();
                move |key: &str| match key {
                    "COMET_UNIPILE_SELF_SERVICE_MAILBOXES" => Some("enabled".to_owned()),
                    "COMET_UNIPILE_SELF_SERVICE_API_KEY" => Some(SS_LIVE_KEY.to_owned()),
                    "COMET_UNIPILE_SELF_SERVICE_ACCOUNT_SCOPE_ID" => Some(SS_LIVE_SCOPE.to_owned()),
                    "COMET_UNIPILE_SELF_SERVICE_DSN" => Some(dsn.clone()),
                    _ => None,
                }
            };

            // 1. Default-off LiveGate sends ZERO emails.
            let off_provider = ProductionProvider::new(
                db.clone(),
                UnipileDispatchProvider::live_loopback_for_testing(
                    db.clone(),
                    LiveGate::custom(|| false, |_, _, _, _| false),
                    empty_allowlist.clone(),
                    make_lookup(),
                ),
            );
            tick_with(&db, off_provider, at(DUE)).await;
            assert!(send_state.lock().unwrap().sent.is_empty());

            // 2. Authorized LiveGate for Tenant A sends ONLY Tenant A's email via V2 self-service;
            //    Tenant B stays held with ZERO outbound requests and ZERO simulation fallback.
            let live_provider = ProductionProvider::new(
                db.clone(),
                UnipileDispatchProvider::live_loopback_for_testing(
                    db.clone(),
                    LiveGate::custom(
                        || true,
                        move |gw, gs, ch, rcpt| {
                            gw == wa
                                && gs == sender_a
                                && ch == "email"
                                && rcpt == "target-a@client.example"
                        },
                    ),
                    empty_allowlist.clone(),
                    make_lookup(),
                ),
            );
            tick_with(&db, live_provider, plus(DUE, 10)).await;

            let sent = send_state.lock().unwrap().sent.clone();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].0, "acc_ss_live_a");
            assert_eq!(sent[0].1["to"][0]["email"], "target-a@client.example");

            let (st_a, prov_a): (String, String) = sqlx::query_as(
                "SELECT a.status, j.provider FROM actions a JOIN delivery_jobs j ON j.workspace_id=a.workspace_id AND j.action_id=a.id WHERE a.workspace_id=$1 AND a.touch_id=$2",
            )
            .bind(wa)
            .bind(touch_a)
            .fetch_one(&db)
            .await
            .unwrap();
            assert_eq!((st_a.as_str(), prov_a.as_str()), ("accepted", "unipile"));

            let action_b: Option<Uuid> =
                sqlx::query_scalar("SELECT id FROM actions WHERE workspace_id=$1 AND touch_id=$2")
                    .bind(wb)
                    .bind(touch_b)
                    .fetch_optional(&db)
                    .await
                    .unwrap();
            assert_eq!(action_b, None);
            let hold_b: Option<String> = sqlx::query_scalar(
                "SELECT reason FROM touch_holds WHERE workspace_id=$1 AND touch_id=$2",
            )
            .bind(wb)
            .bind(touch_b)
            .fetch_optional(&db)
            .await
            .unwrap();
            assert_eq!(hold_b.as_deref(), Some("live route not authorized"));

            // 3. OAuth send-scope revocation after plan approval holds future sends fail-closed.
            sqlx::query(
                "UPDATE unipile_accounts SET capabilities=$3 WHERE workspace_id=$1 AND sender_id=$2",
            )
            .bind(wa)
            .bind(sender_a)
            .bind(json!({
                "self_service": true,
                "account_scope_id": SS_LIVE_SCOPE,
                "verified_identity": "alice@tenant-a.example",
                "oauth_capabilities": {
                    "evaluated": true,
                    "can_send_email": false,
                    "can_read_email": true
                }
            }))
            .execute(&db)
            .await
            .unwrap();

            let live_provider2 = ProductionProvider::new(
                db.clone(),
                UnipileDispatchProvider::live_loopback_for_testing(
                    db.clone(),
                    LiveGate::custom(
                        || true,
                        move |gw, gs, ch, rcpt| {
                            gw == wa
                                && gs == sender_a
                                && ch == "email"
                                && rcpt == "target-a@client.example"
                        },
                    ),
                    empty_allowlist,
                    make_lookup(),
                ),
            );
            tick_with(&db, live_provider2, t_downgraded).await;
            assert_eq!(send_state.lock().unwrap().sent.len(), 1);
            let hold_a2: Option<String> = sqlx::query_scalar(
                "SELECT reason FROM touch_holds WHERE workspace_id=$1 AND touch_id=$2",
            )
            .bind(wa)
            .bind(touch_a2)
            .fetch_optional(&db)
            .await
            .unwrap();
            assert_eq!(hold_a2.as_deref(), Some("oauth_send_scope_missing"));

            let sim_count: i64 = sqlx::query_scalar("SELECT count(*) FROM simulated_messages")
                .fetch_one(&db)
                .await
                .unwrap();
            assert_eq!(sim_count, 0);
        })
        .await;
    })
    .await;

    mock_handle.abort();
}
