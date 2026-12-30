//! Simulated/loopback V2 LinkedIn messaging tests covering:
//! - `GET /v2/{account_id}/linkedin/inmail-credits` HTTP transport and sanitized owner helper
//!   `unipile::linkedin_credits` / `linkedin_credits_with_lookup`.
//! - Existing conversation replies: preferring a known thread for the same `(contact, sender)`
//!   across `inbound_threads` and prior sent `unipile_deliveries`, peer validation via
//!   `GET /v2/{account_id}/chats/{chat_id}`, refusal on peer mismatch / group / read-only chats,
//!   fallback to 1:1 DM on 404 deleted thread, and cold-restart uncertain reconciliation.
//! - Sales Navigator before Classic InMail preflight, credit exhaustion refusals, explicit
//!   `COMET_LINKEDIN_INMAIL=enabled` enforcement (never auto-spending from a subject), and
//!   Recruiter refusal.
//! - Final production dispatch `COMET_LINKEDIN_AUTHORIZED=enabled` gate and human-approval-only
//!   enforcement (refusing non-human decisions, invalidated approvals, and ad-hoc sends).
//!
//! All network calls target an ephemeral `127.0.0.1` mock server using fictional fixtures only.

use super::super::Worker;
use super::*;
use crate::crm::campaigns::tests::Desk;
use crate::live::{LivePolicy, with_test_policy};
use crate::unipile::{
    DeliveryOutcome, DsnPolicy, LinkedinApiFlavor, LinkedinInmail, LinkedinInmailCredits,
    LinkedinMessage, LiveDeliveryGate, OutboundIds, OutboundPayload, OutboundRequest,
    ProviderCallError, ReconcileOutcome, UnipileClient, UnipileConfig, UnipileOutboundAdapter,
    WorkspaceCredentialAllowlist, linkedin_credits, linkedin_credits_with_lookup,
    parse_linkedin_flag, preferred_inmail_api, with_test_allowlist, with_test_linkedin_authorized,
    with_test_linkedin_inmail,
};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::watch;

const DUE: &str = "2031-03-04T09:00:00Z"; // Tuesday.
const MOCK_LI_KEY: &str = "fictional-v2-linkedin-test-key";
const MOCK_MAIL_KEY: &str = "fictional-v2-mail-test-key";

fn at(s: &str) -> DateTime<Utc> {
    s.parse().unwrap()
}

fn plus(s: &str, secs: i64) -> DateTime<Utc> {
    at(s) + ChronoDuration::seconds(secs)
}

#[derive(Clone, Debug)]
struct RecordedReq {
    method: String,
    path: String,
    cache_control: Option<String>,
    body: Option<Value>,
}

#[derive(Clone, Debug)]
enum MockReply {
    Json(StatusCode, Value, Vec<(String, String)>),
    Raw(StatusCode, String),
}

impl MockReply {
    fn into_response(self) -> Response {
        match self {
            Self::Json(status, val, headers) => {
                let mut resp = (status, Json(val)).into_response();
                for (k, v) in headers {
                    resp.headers_mut().insert(
                        axum::http::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                        axum::http::header::HeaderValue::from_str(&v).unwrap(),
                    );
                }
                resp
            }
            Self::Raw(status, raw) => (status, raw).into_response(),
        }
    }
}

#[derive(Default)]
struct V2LinkedinMockState {
    requests: Vec<RecordedReq>,
    credits_replies: VecDeque<MockReply>,
    default_credits: Value,
    users: HashMap<String, Value>,
    chats: HashMap<String, Value>,
    chat_messages: HashMap<String, Vec<Value>>,
    send_message_replies: VecDeque<MockReply>,
    start_chat_replies: VecDeque<MockReply>,
    send_email_replies: VecDeque<MockReply>,
    next_id: u64,
}

impl V2LinkedinMockState {
    fn alloc(&mut self, prefix: &str) -> String {
        self.next_id += 1;
        format!("{prefix}_{}", self.next_id)
    }

    fn count_posts(&self, suffix: &str) -> usize {
        self.requests
            .iter()
            .filter(|r| r.method == "POST" && r.path.ends_with(suffix))
            .count()
    }

    fn total_posts(&self) -> usize {
        self.requests.iter().filter(|r| r.method == "POST").count()
    }

    fn count_gets(&self, suffix: &str) -> usize {
        self.requests
            .iter()
            .filter(|r| r.method == "GET" && r.path.ends_with(suffix))
            .count()
    }
}

struct V2LinkedinMock {
    base_url: String,
    state: Arc<Mutex<V2LinkedinMockState>>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for V2LinkedinMock {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl V2LinkedinMock {
    async fn start() -> Self {
        let init = V2LinkedinMockState {
            default_credits: json!({
                "object": "InmailCredits",
                "credits": {
                    "classic": 5,
                    "sales_navigator": 12,
                    "recruiter": null
                }
            }),
            ..Default::default()
        };
        let state = Arc::new(Mutex::new(init));
        let app = Router::new()
            .route(
                "/v2/{account_id}/linkedin/inmail-credits",
                get(h_inmail_credits),
            )
            .route("/v2/{account_id}/users/{user_id}", get(h_get_user))
            .route("/v2/{account_id}/chats/{chat_id}", get(h_get_chat))
            .route(
                "/v2/{account_id}/chats/{chat_id}/messages/send",
                post(h_send_chat_message),
            )
            .route(
                "/v2/{account_id}/chats/{chat_id}/messages",
                get(h_list_chat_messages),
            )
            .route(
                "/v2/{account_id}/inboxes/{inbox_id}/chats/send",
                post(h_start_chat),
            )
            .route("/v2/{account_id}/emails/send", post(h_send_email))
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

    fn v2_client(&self) -> UnipileClient {
        let cfg =
            UnipileConfig::loopback_for_testing_v2(&self.base_url, MOCK_LI_KEY, None).unwrap();
        UnipileClient::new(cfg).unwrap()
    }

    fn env_lookup(&self) -> impl Fn(&str) -> Option<String> + Send + Sync + 'static {
        let base = self.base_url.clone();
        move |key: &str| match key {
            "COMET_UNIPILE_V2" => Some("1".to_owned()),
            "UNIPILE_LI_OWN_API_KEY" => Some(MOCK_LI_KEY.to_owned()),
            "UNIPILE_LI_OWN_DSN" => Some(base.clone()),
            "UNIPILE_MAIL_OWN_API_KEY" => Some(MOCK_MAIL_KEY.to_owned()),
            "UNIPILE_MAIL_OWN_DSN" => Some(base.clone()),
            _ => None,
        }
    }

    fn set_credits(
        &self,
        classic: Option<u64>,
        sales_navigator: Option<u64>,
        recruiter: Option<u64>,
    ) {
        self.state.lock().unwrap().default_credits = json!({
            "object": "InmailCredits",
            "credits": {
                "classic": classic,
                "sales_navigator": sales_navigator,
                "recruiter": recruiter
            }
        });
    }

    fn add_user(&self, slug: &str, provider_id: &str, sales_profile_id: Option<&str>) {
        let mut obj = json!({
            "object": "UserProfile",
            "id": provider_id,
            "public_identifier": slug,
            "provider": "linkedin",
            "specifics": {}
        });
        if let Some(sp) = sales_profile_id {
            obj["specifics"] = json!({"linkedin": {"sales_profile_id": sp}});
        }
        self.state
            .lock()
            .unwrap()
            .users
            .insert(slug.to_owned(), obj);
    }

    fn add_chat(&self, chat_id: &str, chat: Value) {
        self.state
            .lock()
            .unwrap()
            .chats
            .insert(chat_id.to_owned(), chat);
    }
}

fn rec_req(
    state: &Arc<Mutex<V2LinkedinMockState>>,
    method: &str,
    path: String,
    headers: &HeaderMap,
    body: Option<Value>,
) {
    state.lock().unwrap().requests.push(RecordedReq {
        method: method.to_owned(),
        path,
        cache_control: headers
            .get("cache-control")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned),
        body,
    });
}

async fn h_inmail_credits(
    State(state): State<Arc<Mutex<V2LinkedinMockState>>>,
    Path(account_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    rec_req(
        &state,
        "GET",
        format!("/v2/{account_id}/linkedin/inmail-credits"),
        &headers,
        None,
    );
    let reply = {
        let mut s = state.lock().unwrap();
        s.credits_replies
            .pop_front()
            .unwrap_or_else(|| MockReply::Json(StatusCode::OK, s.default_credits.clone(), vec![]))
    };
    reply.into_response()
}

async fn h_get_user(
    State(state): State<Arc<Mutex<V2LinkedinMockState>>>,
    Path((account_id, user_id)): Path<(String, String)>,
    headers: HeaderMap,
    Query(_q): Query<BTreeMap<String, String>>,
) -> Response {
    rec_req(
        &state,
        "GET",
        format!("/v2/{account_id}/users/{user_id}"),
        &headers,
        None,
    );
    let found = state.lock().unwrap().users.get(&user_id).cloned();
    match found {
        Some(v) => (StatusCode::OK, Json(v)).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"type": "provider/not_found", "detail": "user not found"})),
        )
            .into_response(),
    }
}

async fn h_get_chat(
    State(state): State<Arc<Mutex<V2LinkedinMockState>>>,
    Path((account_id, chat_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    rec_req(
        &state,
        "GET",
        format!("/v2/{account_id}/chats/{chat_id}"),
        &headers,
        None,
    );
    let found = state.lock().unwrap().chats.get(&chat_id).cloned();
    match found {
        Some(v) => (StatusCode::OK, Json(v)).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"type": "provider/not_found", "detail": "chat not found"})),
        )
            .into_response(),
    }
}

async fn h_send_chat_message(
    State(state): State<Arc<Mutex<V2LinkedinMockState>>>,
    Path((account_id, chat_id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    rec_req(
        &state,
        "POST",
        format!("/v2/{account_id}/chats/{chat_id}/messages/send"),
        &headers,
        Some(body.clone()),
    );
    let reply = state.lock().unwrap().send_message_replies.pop_front();
    let text = body["text"].as_str().unwrap_or("").to_owned();
    let msg_id = {
        let mut s = state.lock().unwrap();
        let id = s.alloc("v2_msg");
        s.chat_messages
            .entry(chat_id.clone())
            .or_default()
            .push(json!({
                "object": "Message",
                "id": id,
                "text": text,
                "is_sender": true,
                "is_deleted": false,
                "is_event": false,
                "timestamp": Utc::now().to_rfc3339()
            }));
        id
    };
    match reply {
        Some(custom) => custom.into_response(),
        None => (
            StatusCode::OK,
            Json(json!({"object": "MessageSent", "message_id": msg_id})),
        )
            .into_response(),
    }
}

async fn h_list_chat_messages(
    State(state): State<Arc<Mutex<V2LinkedinMockState>>>,
    Path((account_id, chat_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    rec_req(
        &state,
        "GET",
        format!("/v2/{account_id}/chats/{chat_id}/messages"),
        &headers,
        None,
    );
    let data = state
        .lock()
        .unwrap()
        .chat_messages
        .get(&chat_id)
        .cloned()
        .unwrap_or_default();
    (StatusCode::OK, Json(json!({"data": data}))).into_response()
}

async fn h_start_chat(
    State(state): State<Arc<Mutex<V2LinkedinMockState>>>,
    Path((account_id, inbox_id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    rec_req(
        &state,
        "POST",
        format!("/v2/{account_id}/inboxes/{inbox_id}/chats/send"),
        &headers,
        Some(body.clone()),
    );
    let reply = state.lock().unwrap().start_chat_replies.pop_front();
    let (chat_id, msg_id) = {
        let mut s = state.lock().unwrap();
        let cid = s.alloc("v2_chat");
        let mid = s.alloc("v2_msg");
        let peer = body["users_ids"].as_str().unwrap_or("").to_owned();
        let text = body["text"].as_str().unwrap_or("").to_owned();
        s.chats.insert(
            cid.clone(),
            json!({
                "object": "Chat",
                "id": cid,
                "type": "1to1",
                "inbox_id": inbox_id,
                "is_1to1": true,
                "is_group": false,
                "is_channel": false,
                "user_id": peer
            }),
        );
        s.chat_messages.entry(cid.clone()).or_default().push(json!({
            "object": "Message",
            "id": mid,
            "text": text,
            "is_sender": true,
            "timestamp": Utc::now().to_rfc3339()
        }));
        (cid, mid)
    };
    match reply {
        Some(custom) => custom.into_response(),
        None => (
            StatusCode::OK,
            Json(json!({
                "object": "ChatStarted",
                "chat_id": chat_id,
                "message_id": msg_id
            })),
        )
            .into_response(),
    }
}

async fn h_send_email(
    State(state): State<Arc<Mutex<V2LinkedinMockState>>>,
    Path(account_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    rec_req(
        &state,
        "POST",
        format!("/v2/{account_id}/emails/send"),
        &headers,
        Some(body),
    );
    let reply = state.lock().unwrap().send_email_replies.pop_front();
    let id = state.lock().unwrap().alloc("v2_eml");
    match reply {
        Some(custom) => custom.into_response(),
        None => (
            StatusCode::OK,
            Json(json!({
                "object": "EmailSent",
                "id": id,
                "message_id": format!("<{id}@example.invalid>")
            })),
        )
            .into_response(),
    }
}

async fn seed_verified_linkedin_sender(
    db: &PgPool,
    desk: &Desk,
    address: &str,
    provider_account_id: &str,
    inmail_supported: bool,
    features: &[&str],
) -> Uuid {
    let w = desk.owner.workspace_id;
    let sender = desk
        .own(
            "sender_save",
            json!({
                "name": format!("LinkedIn {address}"),
                "channel": "linkedin",
                "address": address,
                "provider": "unipile",
                "credential_ref": "env:UNIPILE_LI_OWN",
                "enabled": false
            }),
        )
        .await;
    let sender_id: Uuid = sender["id"].as_str().unwrap().parse().unwrap();
    sqlx::query(
        r#"INSERT INTO unipile_accounts(
            workspace_id, sender_id, provider_account_id, provider_type, status, provider_status, capabilities, last_synced_at
        ) VALUES($1,$2,$3,'LINKEDIN','ok','RUNNING',$4,now())"#,
    )
    .bind(w)
    .bind(sender_id)
    .bind(provider_account_id)
    .bind(json!({
        "provider_type": "LINKEDIN",
        "verified_identity": address,
        "premium_features": features,
        "inmail_supported": inmail_supported
    }))
    .execute(db)
    .await
    .unwrap();
    sender_id
}

async fn seed_verified_email_sender(
    db: &PgPool,
    desk: &Desk,
    address: &str,
    provider_account_id: &str,
) -> Uuid {
    let w = desk.owner.workspace_id;
    let sender = desk
        .own(
            "sender_save",
            json!({
                "name": format!("Mail {address}"),
                "channel": "email",
                "address": address,
                "provider": "unipile",
                "credential_ref": "env:UNIPILE_MAIL_OWN",
                "enabled": false
            }),
        )
        .await;
    let sender_id: Uuid = sender["id"].as_str().unwrap().parse().unwrap();
    sqlx::query(
        r#"INSERT INTO unipile_accounts(
            workspace_id, sender_id, provider_account_id, provider_type, status, provider_status, capabilities, last_synced_at
        ) VALUES($1,$2,$3,'GOOGLE','ok','RUNNING',$4,now())"#,
    )
    .bind(w)
    .bind(sender_id)
    .bind(provider_account_id)
    .bind(json!({
        "provider_type": "GOOGLE",
        "verified_identity": address
    }))
    .execute(db)
    .await
    .unwrap();
    sender_id
}

async fn create_contact_with_linkedin(
    desk: &Desk,
    name: &str,
    email: &str,
    linkedin_address: &str,
) -> Value {
    let c = desk
        .ask("contact_create", json!({"name": name, "email": email}))
        .await;
    desk.own(
        "contact_address_set",
        json!({
            "contact_id": c["id"],
            "version": c["version"],
            "channel": "linkedin",
            "address": linkedin_address
        }),
    )
    .await;
    desk.ask("contact_context", json!({"id": c["id"]})).await["contact"].clone()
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
async fn v2_linkedin_inmail_credits_http_and_owner_helper_sanitization(db: PgPool) {
    // 1. Flag parser is exact ("enabled" only) and preferred_inmail_api picks Sales Nav before Classic.
    assert!(parse_linkedin_flag(Some("enabled")));
    for bad in [
        None,
        Some(""),
        Some("1"),
        Some("true"),
        Some("ENABLED"),
        Some("enabled "),
    ] {
        assert!(!parse_linkedin_flag(bad), "expected false for {bad:?}");
    }
    assert_eq!(
        preferred_inmail_api(&LinkedinInmailCredits {
            classic: Some(5),
            sales_navigator: Some(12),
            recruiter: Some(20),
        }),
        Some(LinkedinApiFlavor::SalesNavigator)
    );
    assert_eq!(
        preferred_inmail_api(&LinkedinInmailCredits {
            classic: Some(5),
            sales_navigator: Some(0),
            recruiter: Some(20),
        }),
        Some(LinkedinApiFlavor::Classic)
    );
    assert_eq!(
        preferred_inmail_api(&LinkedinInmailCredits {
            classic: Some(0),
            sales_navigator: None,
            recruiter: Some(20),
        }),
        None
    );

    // 2. Low-level V2 HTTP client: GET /v2/{account_id}/linkedin/inmail-credits + Cache-Control: no-cache.
    let mock = V2LinkedinMock::start().await;
    let client = mock.v2_client();
    let credits = client
        .linkedin_inmail_credits("acc_li_cred_01")
        .await
        .unwrap();
    assert_eq!(credits.classic, Some(5));
    assert_eq!(credits.sales_navigator, Some(12));
    assert_eq!(credits.recruiter, None);
    {
        let s = mock.state.lock().unwrap();
        let req = s.requests.last().unwrap();
        assert_eq!(req.method, "GET");
        assert_eq!(req.path, "/v2/acc_li_cred_01/linkedin/inmail-credits");
        assert_eq!(req.cache_control.as_deref(), Some("no-cache"));
    }

    // Invalid account ID fails closed before HTTP; V1 client fails with 501; malformed JSON fails as Transient.
    let reqs_before = mock.state.lock().unwrap().requests.len();
    assert!(matches!(
        client.linkedin_inmail_credits("bad_id").await,
        Err(ProviderCallError::Permanent { ref code, .. }) if code == "v2/invalid_account_id"
    ));
    assert_eq!(mock.state.lock().unwrap().requests.len(), reqs_before);

    let v1_client = UnipileClient::new(
        UnipileConfig::loopback_for_testing(&mock.base_url, MOCK_LI_KEY, None).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        v1_client.linkedin_inmail_credits("acc_li_cred_01").await,
        Err(ProviderCallError::Permanent {
            http_status: 501,
            ..
        })
    ));

    mock.state
        .lock()
        .unwrap()
        .credits_replies
        .push_back(MockReply::Raw(StatusCode::OK, "not-json".into()));
    assert!(matches!(
        client.linkedin_inmail_credits("acc_li_cred_01").await,
        Err(ProviderCallError::Transient { ref code, .. }) if code == "provider/malformed_read_response"
    ));

    mock.state
        .lock()
        .unwrap()
        .credits_replies
        .push_back(MockReply::Json(
            StatusCode::TOO_MANY_REQUESTS,
            json!({"type": "api/too_many_requests", "detail": "rate limited"}),
            vec![("retry-after".into(), "30".into())],
        ));
    assert!(matches!(
        client.linkedin_inmail_credits("acc_li_cred_01").await,
        Err(ProviderCallError::Throttled {
            http_status: 429,
            ..
        })
    ));

    // 3. Owner helper `linkedin_credits` / `linkedin_credits_with_lookup` returns limited sanitized JSON.
    let desk = Desk::new(&db).await;
    let w = desk.owner.workspace_id;
    let other_desk = Desk::new(&db).await;
    let li_sender = seed_verified_linkedin_sender(
        &db,
        &desk,
        "ACoFictionalOwner01",
        "acc_li_cred_owner",
        true,
        &["sales_navigator"],
    )
    .await;
    let mail_sender =
        seed_verified_email_sender(&db, &desk, "owner@example.invalid", "acc_mail_cred_owner")
            .await;

    let allowlist = WorkspaceCredentialAllowlist::from_json(
        &json!({ w.to_string(): ["env:UNIPILE_LI_OWN", "env:UNIPILE_MAIL_OWN"] }).to_string(),
    )
    .unwrap();

    // Fails closed when V2 is off (default env) — also exercises public `linkedin_credits` directly.
    with_test_allowlist(
        allowlist.clone(),
        Box::pin(async {
            let err = linkedin_credits(&db, w, li_sender).await.unwrap_err();
            assert!(err.to_string().contains("Unipile V2"), "{err}");
        }),
    )
    .await;

    let v2_only = LivePolicy::parse(Some("1"), None, None).unwrap();
    with_test_policy(v2_only, Box::pin(async {
        // Non-linkedin sender refused.
        let mail_err = linkedin_credits_with_lookup(
            &db,
            w,
            mail_sender,
            &allowlist,
            DsnPolicy::LoopbackHttpOnly,
            mock.env_lookup(),
        )
        .await
        .unwrap_err();
        assert!(mail_err.to_string().contains("linkedin"), "{mail_err}");

        // Cross-workspace lookup refused.
        assert!(
            linkedin_credits_with_lookup(
                &db,
                other_desk.owner.workspace_id,
                li_sender,
                &allowlist,
                DsnPolicy::LoopbackHttpOnly,
                mock.env_lookup(),
            )
            .await
            .is_err()
        );

        // Authorized V2 lookup with COMET_LINKEDIN_INMAIL off -> sanitized JSON, can_send_inmail=false.
        let out_off = with_test_linkedin_inmail(false, async {
            linkedin_credits_with_lookup(
                &db,
                w,
                li_sender,
                &allowlist,
                DsnPolicy::LoopbackHttpOnly,
                mock.env_lookup(),
            )
            .await
            .unwrap()
        })
        .await;
        assert_eq!(out_off["sender_id"], li_sender.to_string());
        assert_eq!(out_off["channel"], "linkedin");
        assert_eq!(out_off["inmail_supported"], true);
        assert_eq!(out_off["inmail_authorized"], false);
        assert_eq!(out_off["credits"]["sales_navigator"], 12);
        assert_eq!(out_off["credits"]["classic"], 5);
        assert_eq!(out_off["credits"]["recruiter"], Value::Null);
        assert_eq!(out_off["preferred_api"], "sales_navigator");
        assert_eq!(out_off["can_send_inmail"], false);
        // Must NEVER leak secrets, env var names, or raw provider_account_id.
        let rendered = out_off.to_string();
        assert!(!rendered.contains(MOCK_LI_KEY));
        assert!(!rendered.contains("UNIPILE_LI_OWN"));
        assert!(!rendered.contains("acc_li_cred_owner"));

        // With COMET_LINKEDIN_INMAIL=enabled -> can_send_inmail=true; when Sales Nav=0 -> prefers classic.
        mock.set_credits(Some(4), Some(0), Some(9));
        let out_on = with_test_linkedin_inmail(true, async {
            linkedin_credits_with_lookup(
                &db,
                w,
                li_sender,
                &allowlist,
                DsnPolicy::LoopbackHttpOnly,
                mock.env_lookup(),
            )
            .await
            .unwrap()
        })
        .await;
        assert_eq!(out_on["inmail_authorized"], true);
        assert_eq!(out_on["preferred_api"], "classic");
        assert_eq!(out_on["can_send_inmail"], true);

        // Disconnected or unhealthy account fails closed before dialing HTTP.
        sqlx::query(
            "UPDATE unipile_accounts SET status='credentials_required' WHERE workspace_id=$1 AND sender_id=$2",
        )
        .bind(w)
        .bind(li_sender)
        .execute(&db)
        .await
        .unwrap();
        let before = mock.state.lock().unwrap().requests.len();
        assert!(
            linkedin_credits_with_lookup(
                &db,
                w,
                li_sender,
                &allowlist,
                DsnPolicy::LoopbackHttpOnly,
                mock.env_lookup(),
            )
            .await
            .is_err()
        );
        assert_eq!(mock.state.lock().unwrap().requests.len(), before);
    }))
    .await;
}

#[sqlx::test]
async fn v2_linkedin_existing_thread_reply_prefers_known_thread_and_validates_peer(db: PgPool) {
    let mock = V2LinkedinMock::start().await;
    mock.add_user(
        "fictional-alex",
        "ACoFictionalAlex01",
        Some("ACwFictionalAlex01"),
    );
    mock.add_user("fictional-sam", "ACoFictionalSam02", None);
    mock.add_user("fictional-taylor", "ACoFictionalTaylor03", None);
    mock.add_user("fictional-morgan", "ACoFictionalMorgan04", None);

    let desk = Desk::new(&db).await;
    let w = desk.owner.workspace_id;
    let li_sender = seed_verified_linkedin_sender(
        &db,
        &desk,
        "ACoFictionalOwner02",
        "acc_v2_li_threads",
        true,
        &["sales_navigator"],
    )
    .await;
    let other_sender = seed_verified_linkedin_sender(
        &db,
        &desk,
        "ACoFictionalOwnerOther",
        "acc_v2_li_other",
        false,
        &[],
    )
    .await;

    let alex = create_contact_with_linkedin(
        &desk,
        "Alex Fictional",
        "alex@example.invalid",
        "https://www.linkedin.com/in/fictional-alex/",
    )
    .await;
    let sam = create_contact_with_linkedin(
        &desk,
        "Sam Fictional",
        "sam@example.invalid",
        "https://www.linkedin.com/in/fictional-sam/",
    )
    .await;
    let taylor = create_contact_with_linkedin(
        &desk,
        "Taylor Fictional",
        "taylor@example.invalid",
        "https://www.linkedin.com/in/fictional-taylor/",
    )
    .await;
    let morgan = create_contact_with_linkedin(
        &desk,
        "Morgan Fictional",
        "morgan@example.invalid",
        "https://www.linkedin.com/in/fictional-morgan/",
    )
    .await;

    let alex_id: Uuid = alex["id"].as_str().unwrap().parse().unwrap();
    let sam_id: Uuid = sam["id"].as_str().unwrap().parse().unwrap();
    let taylor_id: Uuid = taylor["id"].as_str().unwrap().parse().unwrap();
    let morgan_id: Uuid = morgan["id"].as_str().unwrap().parse().unwrap();

    let policy = LivePolicy::parse(
        Some("1"),
        Some("enabled"),
        Some(
            &json!([
                {"workspace_id": w, "sender_id": li_sender, "channel": "linkedin", "recipient": "https://www.linkedin.com/in/fictional-alex/"},
                {"workspace_id": w, "sender_id": li_sender, "channel": "linkedin", "recipient": "https://www.linkedin.com/in/fictional-sam/"},
                {"workspace_id": w, "sender_id": li_sender, "channel": "linkedin", "recipient": "https://www.linkedin.com/in/fictional-taylor/"},
                {"workspace_id": w, "sender_id": li_sender, "channel": "linkedin", "recipient": "https://www.linkedin.com/in/fictional-morgan/"}
            ])
            .to_string(),
        ),
    )
    .unwrap();
    let allowlist = WorkspaceCredentialAllowlist::from_json(
        &json!({ w.to_string(): ["env:UNIPILE_LI_OWN"] }).to_string(),
    )
    .unwrap();

    // Seed known inbound thread for Alex on li_sender (valid Sales Nav cross-product peer ACw...).
    mock.add_chat(
        "chat_alex_known_sn",
        json!({
            "object": "Chat",
            "id": "chat_alex_known_sn",
            "type": "1to1",
            "inbox_id": "SALES_NAVIGATOR_PRIMARY",
            "is_1to1": true,
            "is_group": false,
            "is_channel": false,
            "user_id": "ACwFictionalAlex01",
            "user": {"id": "ACwFictionalAlex01", "public_identifier": "fictional-alex"}
        }),
    );
    sqlx::query(
        r#"INSERT INTO inbound_threads(
            workspace_id, channel, sender_id, contact_id, provider, provider_account_id, provider_thread_id, last_message_at
        ) VALUES($1,'linkedin',$2,$3,'unipile','acc_v2_li_threads','chat_alex_known_sn',now())"#,
    )
    .bind(w)
    .bind(li_sender)
    .bind(alex_id)
    .execute(&db)
    .await
    .unwrap();

    // Seed a thread for Sam on a DIFFERENT sender (`other_sender`) -> must NOT be used by `li_sender`!
    mock.add_chat(
        "chat_sam_wrong_sender",
        json!({
            "object": "Chat",
            "id": "chat_sam_wrong_sender",
            "type": "1to1",
            "is_1to1": true,
            "user_id": "ACoFictionalSam02"
        }),
    );
    sqlx::query(
        r#"INSERT INTO inbound_threads(
            workspace_id, channel, sender_id, contact_id, provider, provider_account_id, provider_thread_id, last_message_at
        ) VALUES($1,'linkedin',$2,$3,'unipile','acc_v2_li_other','chat_sam_wrong_sender',now())"#,
    )
    .bind(w)
    .bind(other_sender)
    .bind(sam_id)
    .execute(&db)
    .await
    .unwrap();

    // Seed a deleted thread (404 on Unipile) for Taylor -> should cleanly fall back to 1:1 DM!
    sqlx::query(
        r#"INSERT INTO inbound_threads(
            workspace_id, channel, sender_id, contact_id, provider, provider_account_id, provider_thread_id, last_message_at
        ) VALUES($1,'linkedin',$2,$3,'unipile','acc_v2_li_threads','chat_taylor_deleted_404',now())"#,
    )
    .bind(w)
    .bind(li_sender)
    .bind(taylor_id)
    .execute(&db)
    .await
    .unwrap();

    // Seed a mismatched-peer thread for Morgan (DB says Morgan, Unipile says ACoDifferentPerson99!) -> MUST REFUSE!
    mock.add_chat(
        "chat_morgan_wrong_peer",
        json!({
            "object": "Chat",
            "id": "chat_morgan_wrong_peer",
            "type": "1to1",
            "is_1to1": true,
            "is_group": false,
            "user_id": "ACoDifferentPerson99"
        }),
    );
    sqlx::query(
        r#"INSERT INTO inbound_threads(
            workspace_id, channel, sender_id, contact_id, provider, provider_account_id, provider_thread_id, last_message_at
        ) VALUES($1,'linkedin',$2,$3,'unipile','acc_v2_li_threads','chat_morgan_wrong_peer',now())"#,
    )
    .bind(w)
    .bind(li_sender)
    .bind(morgan_id)
    .execute(&db)
    .await
    .unwrap();

    with_test_policy(policy.clone(), Box::pin(async {
        with_test_allowlist(allowlist.clone(), Box::pin(async {
            with_test_linkedin_authorized(true, Box::pin(async {
                desk.own(
                    "sender_save",
                    json!({"id": li_sender, "version": 1, "enabled": true}),
                )
                .await;

                let make_provider = || {
                    ProductionProvider::new(
                        db.clone(),
                        UnipileDispatchProvider::live_loopback_for_testing(
                            db.clone(),
                            LiveGate::runtime(),
                            allowlist.clone(),
                            mock.env_lookup(),
                        ),
                    )
                };

                // A. Alex replies in validated known thread `chat_alex_known_sn` (0 chats/send!).
                let (_, camp1) = desk.campaign(&[&alex]).await;
                let p_alex = desk
                    .approve(
                        &desk
                            .plan(
                                &camp1,
                                &alex,
                                json!([{"channel":"linkedin","sender_id":li_sender,"subject":"","body":"Replying in our known thread.","due_at":DUE}]),
                            )
                            .await,
                    )
                    .await;
                let t_alex: Uuid = p_alex["touches"][0]["id"].as_str().unwrap().parse().unwrap();
                tick_with(&db, make_provider(), at(DUE)).await;

                let (st_alex, chat_alex): (String, Option<String>) = sqlx::query_as(
                    "SELECT a.status, d.provider_chat_id FROM actions a JOIN unipile_deliveries d ON d.workspace_id=a.workspace_id AND d.action_id=a.id WHERE a.workspace_id=$1 AND a.touch_id=$2",
                )
                .bind(w)
                .bind(t_alex)
                .fetch_one(&db)
                .await
                .unwrap();
                assert_eq!(st_alex, "accepted");
                assert_eq!(chat_alex.as_deref(), Some("chat_alex_known_sn"));
                assert_eq!(mock.state.lock().unwrap().count_posts("/messages/send"), 1);
                assert_eq!(mock.state.lock().unwrap().count_posts("/chats/send"), 0);

                // B. Sam has no thread on `li_sender` (only on `other_sender`) -> starts fresh 1:1 DM.
                let (_, camp2) = desk.campaign(&[&sam]).await;
                let t_sam1_at = plus(DUE, 120);
                let p_sam1 = desk
                    .approve(
                        &desk
                            .plan(
                                &camp2,
                                &sam,
                                json!([{"channel":"linkedin","sender_id":li_sender,"subject":"","body":"First DM to Sam.","due_at":t_sam1_at.to_rfc3339()}]),
                            )
                            .await,
                    )
                    .await;
                let t_sam1: Uuid = p_sam1["touches"][0]["id"].as_str().unwrap().parse().unwrap();
                tick_with(&db, make_provider(), t_sam1_at).await;

                let sam_chat_id: String = sqlx::query_scalar(
                    "SELECT d.provider_chat_id FROM actions a JOIN unipile_deliveries d ON d.workspace_id=a.workspace_id AND d.action_id=a.id WHERE a.workspace_id=$1 AND a.touch_id=$2",
                )
                .bind(w)
                .bind(t_sam1)
                .fetch_one(&db)
                .await
                .unwrap();
                assert_ne!(sam_chat_id, "chat_sam_wrong_sender");
                assert_eq!(mock.state.lock().unwrap().count_posts("/chats/send"), 1);

                // B2. Follow-up DM to Sam on same sender reuses prior sent `unipile_deliveries` chat_id!
                let (_, camp2b) = desk.campaign(&[&sam]).await;
                let t_sam2_at = plus(DUE, 240);
                let p_sam2 = desk
                    .approve(
                        &desk
                            .plan(
                                &camp2b,
                                &sam,
                                json!([{"channel":"linkedin","sender_id":li_sender,"subject":"","body":"Follow-up in prior outbound thread.","due_at":t_sam2_at.to_rfc3339()}]),
                            )
                            .await,
                    )
                    .await;
                let t_sam2: Uuid = p_sam2["touches"][0]["id"].as_str().unwrap().parse().unwrap();
                tick_with(&db, make_provider(), t_sam2_at).await;

                let sam_chat_id2: String = sqlx::query_scalar(
                    "SELECT d.provider_chat_id FROM actions a JOIN unipile_deliveries d ON d.workspace_id=a.workspace_id AND d.action_id=a.id WHERE a.workspace_id=$1 AND a.touch_id=$2",
                )
                .bind(w)
                .bind(t_sam2)
                .fetch_one(&db)
                .await
                .unwrap();
                assert_eq!(sam_chat_id2, sam_chat_id);
                assert_eq!(mock.state.lock().unwrap().count_posts("/messages/send"), 2);
                assert_eq!(mock.state.lock().unwrap().count_posts("/chats/send"), 1);

                // C. Taylor's known thread returns 404 -> cleanly falls back to starting a fresh 1:1 DM.
                let (_, camp3) = desk.campaign(&[&taylor]).await;
                let t_tay_at = plus(DUE, 360);
                let p_tay = desk
                    .approve(
                        &desk
                            .plan(
                                &camp3,
                                &taylor,
                                json!([{"channel":"linkedin","sender_id":li_sender,"subject":"","body":"Fresh DM after 404 thread.","due_at":t_tay_at.to_rfc3339()}]),
                            )
                            .await,
                    )
                    .await;
                let t_tay: Uuid = p_tay["touches"][0]["id"].as_str().unwrap().parse().unwrap();
                tick_with(&db, make_provider(), t_tay_at).await;
                let st_tay: String = sqlx::query_scalar(
                    "SELECT status FROM actions WHERE workspace_id=$1 AND touch_id=$2",
                )
                .bind(w)
                .bind(t_tay)
                .fetch_one(&db)
                .await
                .unwrap();
                assert_eq!(st_tay, "accepted");
                assert_eq!(mock.state.lock().unwrap().count_posts("/chats/send"), 2);

                // D. Morgan's known thread belongs to a DIFFERENT peer -> REFUSED fail-closed with 0 POSTs!
                let posts_before = mock.state.lock().unwrap().total_posts();
                let (_, camp4) = desk.campaign(&[&morgan]).await;
                let t_morg_at = plus(DUE, 480);
                let p_morg = desk
                    .approve(
                        &desk
                            .plan(
                                &camp4,
                                &morgan,
                                json!([{"channel":"linkedin","sender_id":li_sender,"subject":"","body":"Must refuse peer mismatch.","due_at":t_morg_at.to_rfc3339()}]),
                            )
                            .await,
                    )
                    .await;
                let t_morg: Uuid = p_morg["touches"][0]["id"].as_str().unwrap().parse().unwrap();
                tick_with(&db, make_provider(), t_morg_at).await;
                let (st_morg, reason_morg): (String, Option<String>) = sqlx::query_as(
                    "SELECT a.status, j.reason FROM actions a JOIN delivery_jobs j ON j.workspace_id=a.workspace_id AND j.action_id=a.id WHERE a.workspace_id=$1 AND a.touch_id=$2",
                )
                .bind(w)
                .bind(t_morg)
                .fetch_one(&db)
                .await
                .unwrap();
                assert_eq!(st_morg, "failed");
                assert!(
                    reason_morg
                        .as_deref()
                        .is_some_and(|r| r.contains("v2/chat_peer_mismatch")),
                    "{reason_morg:?}"
                );
                assert_eq!(mock.state.lock().unwrap().total_posts(), posts_before);

                // E. Explicit `existing_chat_id` pointing to a group chat or read-only chat fails closed!
                mock.add_chat(
                    "chat_group_99",
                    json!({
                        "object": "Chat",
                        "id": "chat_group_99",
                        "type": "group",
                        "is_1to1": false,
                        "is_group": true,
                        "user_id": "ACoFictionalAlex01"
                    }),
                );
                mock.add_chat(
                    "chat_readonly_99",
                    json!({
                        "object": "Chat",
                        "id": "chat_readonly_99",
                        "type": "1to1",
                        "is_1to1": true,
                        "read_only": true,
                        "user_id": "ACoFictionalAlex01"
                    }),
                );
                let adapter =
                    UnipileOutboundAdapter::new(db.clone(), LiveDeliveryGate::SimulatedLoopbackOnly)
                        .with_allowlist(allowlist.clone());
                let v2_client = mock.v2_client();
                let group_out = adapter
                    .deliver(
                        w,
                        &v2_client,
                        OutboundRequest {
                            correlation_id: "comet:test:group-refuse".into(),
                            sender_id: li_sender,
                            action_id: None,
                            payload: OutboundPayload::LinkedinMessage(LinkedinMessage {
                                recipient: "ACoFictionalAlex01".into(),
                                existing_chat_id: Some("chat_group_99".into()),
                                body: "Never reply in group chat.".into(),
                            }),
                        },
                    )
                    .await
                    .unwrap();
                assert!(matches!(
                    group_out,
                    DeliveryOutcome::PermanentFailure { ref code, .. } if code == "v2/chat_not_1to1"
                ));
                let ro_out = adapter
                    .deliver(
                        w,
                        &v2_client,
                        OutboundRequest {
                            correlation_id: "comet:test:readonly-refuse".into(),
                            sender_id: li_sender,
                            action_id: None,
                            payload: OutboundPayload::LinkedinMessage(LinkedinMessage {
                                recipient: "ACoFictionalAlex01".into(),
                                existing_chat_id: Some("chat_readonly_99".into()),
                                body: "Never reply in read-only chat.".into(),
                            }),
                        },
                    )
                    .await
                    .unwrap();
                assert!(matches!(
                    ro_out,
                    DeliveryOutcome::PermanentFailure { ref code, .. } if code == "v2/chat_read_only"
                ));
                assert_eq!(mock.state.lock().unwrap().total_posts(), posts_before);

                // F. Ambiguous 504 on known-thread reply persists provider_chat_id and reconciles
                //    cleanly via GET /v2/{account_id}/chats/{chat_id}/messages across a fresh client!
                mock.state
                    .lock()
                    .unwrap()
                    .send_message_replies
                    .push_back(MockReply::Json(
                        StatusCode::GATEWAY_TIMEOUT,
                        json!({"type": "provider/timeout", "detail": "Timeout after write"}),
                        vec![],
                    ));
                let (_, camp5) = desk.campaign(&[&alex]).await;
                let t_unc_at = plus(DUE, 600);
                let p_unc = desk
                    .approve(
                        &desk
                            .plan(
                                &camp5,
                                &alex,
                                json!([{"channel":"linkedin","sender_id":li_sender,"subject":"","body":"Unique cold-restart reply body.","due_at":t_unc_at.to_rfc3339()}]),
                            )
                            .await,
                    )
                    .await;
                let t_unc: Uuid = p_unc["touches"][0]["id"].as_str().unwrap().parse().unwrap();
                tick_with(&db, make_provider(), t_unc_at).await;

                let (unc_status, unc_chat_id): (String, Option<String>) = sqlx::query_as(
                    "SELECT status, provider_chat_id FROM unipile_deliveries WHERE workspace_id=$1 AND correlation_id=$2",
                )
                .bind(w)
                .bind(touch_correlation_id(t_unc))
                .fetch_one(&db)
                .await
                .unwrap();
                assert_eq!(unc_status, "uncertain");
                assert_eq!(unc_chat_id.as_deref(), Some("chat_alex_known_sn"));

                // Simulate cold process restart with a distinct API key cache scope; direct
                // `list_chat_messages_for_account` still confirms sent with zero duplicate POSTs!
                let fresh_client = UnipileClient::new(
                    UnipileConfig::loopback_for_testing_v2(
                        &mock.base_url,
                        "fresh-restart-key",
                        None,
                    )
                    .unwrap(),
                )
                .unwrap();
                let posts_before_rec = mock.state.lock().unwrap().total_posts();
                let rec = adapter
                    .reconcile(w, &fresh_client, &touch_correlation_id(t_unc))
                    .await
                    .unwrap();
                assert!(matches!(
                    rec,
                    ReconcileOutcome::ConfirmedSent {
                        outbound_ids: OutboundIds {
                            provider_chat_id: Some(ref cid),
                            provider_message_id: Some(_),
                            ..
                        },
                        ..
                    } if cid == "chat_alex_known_sn"
                ));
                assert_eq!(mock.state.lock().unwrap().total_posts(), posts_before_rec);
            }))
            .await;
        }))
        .await;
    }))
    .await;
}

#[sqlx::test]
async fn v2_linkedin_inmail_preflight_credits_sales_nav_before_classic_and_refusals(db: PgPool) {
    let mock = V2LinkedinMock::start().await;
    mock.add_user(
        "fictional-riley",
        "ACoFictionalRiley01",
        Some("ACwFictionalRiley01,NAME_SEARCH,Tok1"),
    );

    let desk = Desk::new(&db).await;
    let w = desk.owner.workspace_id;
    let li_sender = seed_verified_linkedin_sender(
        &db,
        &desk,
        "ACoFictionalOwner03",
        "acc_v2_li_inmail",
        true,
        &["sales_navigator", "premium"],
    )
    .await;

    let riley = create_contact_with_linkedin(
        &desk,
        "Riley Fictional",
        "riley@example.invalid",
        "https://www.linkedin.com/in/fictional-riley/",
    )
    .await;
    let sales_only = create_contact_with_linkedin(
        &desk,
        "Jordan SalesNav",
        "jordan@example.invalid",
        "ACwFictionalJordan02",
    )
    .await;

    let policy = LivePolicy::parse(
        Some("1"),
        Some("enabled"),
        Some(
            &json!([
                {"workspace_id": w, "sender_id": li_sender, "channel": "linkedin", "recipient": "https://www.linkedin.com/in/fictional-riley/"},
                {"workspace_id": w, "sender_id": li_sender, "channel": "linkedin", "recipient": "ACwFictionalJordan02"}
            ])
            .to_string(),
        ),
    )
    .unwrap();
    let allowlist = WorkspaceCredentialAllowlist::from_json(
        &json!({ w.to_string(): ["env:UNIPILE_LI_OWN"] }).to_string(),
    )
    .unwrap();

    with_test_policy(policy, Box::pin(async {
        with_test_allowlist(allowlist.clone(), Box::pin(async {
            with_test_linkedin_authorized(true, Box::pin(async {
                desk.own(
                    "sender_save",
                    json!({"id": li_sender, "version": 1, "enabled": true}),
                )
                .await;

                let make_provider = || {
                    ProductionProvider::new(
                        db.clone(),
                        UnipileDispatchProvider::live_loopback_for_testing(
                            db.clone(),
                            LiveGate::runtime(),
                            allowlist.clone(),
                            mock.env_lookup(),
                        ),
                    )
                };

                // 1. Subject present WITHOUT COMET_LINKEDIN_INMAIL=enabled -> HELD in worker,
                //    REFUSED in adapter, 0 credit GETs, 0 POSTs (never auto-spends from subject!).
                let (_, camp1) = desk.campaign(&[&riley]).await;
                let p_inmail = desk
                    .approve(
                        &desk
                            .plan(
                                &camp1,
                                &riley,
                                json!([{"channel":"linkedin","sender_id":li_sender,"subject":"Executive intro","body":"Requires explicit InMail approval.","due_at":DUE}]),
                            )
                            .await,
                    )
                    .await;
                let t_inmail: Uuid = p_inmail["touches"][0]["id"]
                    .as_str()
                    .unwrap()
                    .parse()
                    .unwrap();

                with_test_linkedin_inmail(false, Box::pin(async {
                    tick_with(&db, make_provider(), at(DUE)).await;
                    let hold: Option<String> = sqlx::query_scalar(
                        "SELECT reason FROM touch_holds WHERE workspace_id=$1 AND touch_id=$2",
                    )
                    .bind(w)
                    .bind(t_inmail)
                    .fetch_optional(&db)
                    .await
                    .unwrap();
                    assert_eq!(hold.as_deref(), Some("linkedin inmail not authorized"));
                    assert_eq!(mock.state.lock().unwrap().requests.len(), 0);

                    // Direct V2 adapter call ALSO refuses without COMET_LINKEDIN_INMAIL=enabled.
                    let adapter = UnipileOutboundAdapter::new(
                        db.clone(),
                        LiveDeliveryGate::SimulatedLoopbackOnly,
                    )
                    .with_allowlist(allowlist.clone());
                    let denied = adapter
                        .deliver(
                            w,
                            &mock.v2_client(),
                            OutboundRequest {
                                correlation_id: "comet:test:inmail-no-env".into(),
                                sender_id: li_sender,
                                action_id: None,
                                payload: OutboundPayload::LinkedinInmail(LinkedinInmail {
                                    recipient: "ACoFictionalRiley01".into(),
                                    subject: "Blocked".into(),
                                    body: "Must not call credits or send.".into(),
                                    linkedin_api: None,
                                }),
                            },
                        )
                        .await
                        .unwrap();
                    assert!(matches!(denied, DeliveryOutcome::LiveDeliveryDisabled { .. }));
                    assert_eq!(mock.state.lock().unwrap().requests.len(), 0);
                }))
                .await;

                // 2. With COMET_LINKEDIN_INMAIL=enabled and BOTH Sales Nav (12) + Classic (5):
                //    preflight checks /linkedin/inmail-credits and prefers Sales Navigator first!
                mock.set_credits(Some(5), Some(12), None);
                with_test_linkedin_inmail(true, Box::pin(async {
                    tick_with(&db, make_provider(), plus(DUE, 10)).await;
                    let st: String = sqlx::query_scalar(
                        "SELECT status FROM actions WHERE workspace_id=$1 AND touch_id=$2",
                    )
                    .bind(w)
                    .bind(t_inmail)
                    .fetch_one(&db)
                    .await
                    .unwrap();
                    assert_eq!(st, "accepted");
                    {
                        let s = mock.state.lock().unwrap();
                        assert_eq!(s.count_gets("/linkedin/inmail-credits"), 1);
                        let post_req = s.requests.iter().find(|r| r.method == "POST").unwrap();
                        assert_eq!(
                            post_req.path,
                            "/v2/acc_v2_li_inmail/inboxes/SALES_NAVIGATOR_PRIMARY/chats/send"
                        );
                        let body = post_req.body.as_ref().unwrap();
                        assert_eq!(body["users_ids"], "ACwFictionalRiley01,NAME_SEARCH,Tok1");
                        assert_eq!(
                            body["specifics"]["linkedin"]["sales_navigator"]["subject"],
                            "Executive intro"
                        );
                    }

                    // 3. Sales Nav = 0, Classic = 4 -> falls back to Classic InMail cleanly!
                    mock.set_credits(Some(4), Some(0), None);
                    let (_, camp2) = desk.campaign(&[&riley]).await;
                    let t2_at = plus(DUE, 120);
                    let p2 = desk
                        .approve(
                            &desk
                                .plan(
                                    &camp2,
                                    &riley,
                                    json!([{"channel":"linkedin","sender_id":li_sender,"subject":"Classic fallback","body":"Uses Classic credits when Sales Nav is 0.","due_at":t2_at.to_rfc3339()}]),
                                )
                                .await,
                        )
                        .await;
                    let t2: Uuid = p2["touches"][0]["id"].as_str().unwrap().parse().unwrap();
                    tick_with(&db, make_provider(), t2_at).await;
                    {
                        let s = mock.state.lock().unwrap();
                        let post_req = s.requests.iter().rev().find(|r| r.method == "POST").unwrap();
                        assert_eq!(
                            post_req.path,
                            "/v2/acc_v2_li_inmail/inboxes/CLASSIC_PRIMARY/chats/send"
                        );
                        let body = post_req.body.as_ref().unwrap();
                        assert_eq!(body["users_ids"], "ACoFictionalRiley01");
                        assert_eq!(body["name"], "Classic fallback");
                        assert_eq!(body["specifics"]["linkedin"]["classic"]["inmail"], true);
                    }
                    let st2: String = sqlx::query_scalar(
                        "SELECT status FROM actions WHERE workspace_id=$1 AND touch_id=$2",
                    )
                    .bind(w)
                    .bind(t2)
                    .fetch_one(&db)
                    .await
                    .unwrap();
                    assert_eq!(st2, "accepted");

                    // 4. Sales Nav = 0, Classic = 4, but recipient is Sales-Nav-only ACw... -> REFUSED (0 POSTs)!
                    let posts_before = mock.state.lock().unwrap().total_posts();
                    let (_, camp3) = desk.campaign(&[&sales_only]).await;
                    let t3_at = plus(DUE, 240);
                    let p3 = desk
                        .approve(
                            &desk
                                .plan(
                                    &camp3,
                                    &sales_only,
                                    json!([{"channel":"linkedin","sender_id":li_sender,"subject":"SN only","body":"Cannot use Classic for ACw.","due_at":t3_at.to_rfc3339()}]),
                                )
                                .await,
                        )
                        .await;
                    let t3: Uuid = p3["touches"][0]["id"].as_str().unwrap().parse().unwrap();
                    tick_with(&db, make_provider(), t3_at).await;
                    let (st3, reason3): (String, Option<String>) = sqlx::query_as(
                        "SELECT a.status, j.reason FROM actions a JOIN delivery_jobs j ON j.workspace_id=a.workspace_id AND j.action_id=a.id WHERE a.workspace_id=$1 AND a.touch_id=$2",
                    )
                    .bind(w)
                    .bind(t3)
                    .fetch_one(&db)
                    .await
                    .unwrap();
                    assert_eq!(st3, "failed");
                    assert!(
                        reason3
                            .as_deref()
                            .is_some_and(|r| r.contains("linkedin/insufficient_inmail_credits")),
                        "{reason3:?}"
                    );
                    assert_eq!(mock.state.lock().unwrap().total_posts(), posts_before);

                    // 5. Sales Nav = 0, Classic = 0 (even with Recruiter = 15) -> REFUSED with 0 POSTs!
                    mock.set_credits(Some(0), Some(0), Some(15));
                    let adapter = UnipileOutboundAdapter::new(
                        db.clone(),
                        LiveDeliveryGate::SimulatedLoopbackOnly,
                    )
                    .with_allowlist(allowlist.clone());
                    let v2_client = mock.v2_client();
                    let zero_out = adapter
                        .deliver(
                            w,
                            &v2_client,
                            OutboundRequest {
                                correlation_id: "comet:test:zero-credits".into(),
                                sender_id: li_sender,
                                action_id: None,
                                payload: OutboundPayload::LinkedinInmail(LinkedinInmail {
                                    recipient: "ACoFictionalRiley01".into(),
                                    subject: "No credits".into(),
                                    body: "Must refuse before POST.".into(),
                                    linkedin_api: None,
                                }),
                            },
                        )
                        .await
                        .unwrap();
                    assert!(matches!(
                        zero_out,
                        DeliveryOutcome::PermanentFailure {
                            http_status: Some(402),
                            ref code,
                            ..
                        } if code == "linkedin/insufficient_inmail_credits"
                    ));

                    // 6. Explicit SalesNavigator when Sales Nav = 0 and Classic = 10 -> REFUSED (no downgrade)!
                    mock.set_credits(Some(10), Some(0), None);
                    let explicit_sn = adapter
                        .deliver(
                            w,
                            &v2_client,
                            OutboundRequest {
                                correlation_id: "comet:test:explicit-sn-zero".into(),
                                sender_id: li_sender,
                                action_id: None,
                                payload: OutboundPayload::LinkedinInmail(LinkedinInmail {
                                    recipient: "ACoFictionalRiley01".into(),
                                    subject: "Explicit SN".into(),
                                    body: "Must not silently downgrade to Classic.".into(),
                                    linkedin_api: Some(LinkedinApiFlavor::SalesNavigator),
                                }),
                            },
                        )
                        .await
                        .unwrap();
                    assert!(matches!(
                        explicit_sn,
                        DeliveryOutcome::PermanentFailure {
                            http_status: Some(402),
                            ref code,
                            ..
                        } if code == "linkedin/insufficient_inmail_credits"
                    ));

                    // 7. Recruiter InMail fails closed immediately with 0 HTTP calls.
                    let reqs_before_recruiter = mock.state.lock().unwrap().requests.len();
                    let rec_out = adapter
                        .deliver(
                            w,
                            &v2_client,
                            OutboundRequest {
                                correlation_id: "comet:test:recruiter-refuse".into(),
                                sender_id: li_sender,
                                action_id: None,
                                payload: OutboundPayload::LinkedinInmail(LinkedinInmail {
                                    recipient: "AEMFictional01".into(),
                                    subject: "Role".into(),
                                    body: "Recruiter unsupported in V2.".into(),
                                    linkedin_api: Some(LinkedinApiFlavor::Recruiter),
                                }),
                            },
                        )
                        .await
                        .unwrap();
                    assert!(matches!(
                        rec_out,
                        DeliveryOutcome::PermanentFailure { ref code, .. }
                            if code == "v2/linkedin_recruiter_signature_required"
                    ));
                    assert_eq!(mock.state.lock().unwrap().requests.len(), reqs_before_recruiter);

                    // 8. Preflight 429 Throttled returns Throttled (NOT Uncertain, 0 POSTs).
                    mock.state
                        .lock()
                        .unwrap()
                        .credits_replies
                        .push_back(MockReply::Json(
                            StatusCode::TOO_MANY_REQUESTS,
                            json!({"type": "api/too_many_requests", "detail": "Slow down"}),
                            vec![("retry-after".into(), "45".into())],
                        ));
                    let throttled = adapter
                        .deliver(
                            w,
                            &v2_client,
                            OutboundRequest {
                                correlation_id: "comet:test:credits-429".into(),
                                sender_id: li_sender,
                                action_id: None,
                                payload: OutboundPayload::LinkedinInmail(LinkedinInmail {
                                    recipient: "ACoFictionalRiley01".into(),
                                    subject: "Throttled preflight".into(),
                                    body: "Must back off before POST.".into(),
                                    linkedin_api: None,
                                }),
                            },
                        )
                        .await
                        .unwrap();
                    assert!(matches!(throttled, DeliveryOutcome::Throttled { .. }));
                    assert_eq!(mock.state.lock().unwrap().total_posts(), posts_before);
                }))
                .await;
            }))
            .await;
        }))
        .await;
    }))
    .await;
}

#[sqlx::test]
async fn linkedin_requires_comet_linkedin_authorized_and_human_approval_only(db: PgPool) {
    let mock = V2LinkedinMock::start().await;
    mock.add_user("fictional-casey", "ACoFictionalCasey01", None);

    let desk = Desk::new(&db).await;
    let w = desk.owner.workspace_id;
    let li_sender = seed_verified_linkedin_sender(
        &db,
        &desk,
        "ACoFictionalOwner04",
        "acc_v2_li_auth",
        false,
        &[],
    )
    .await;
    let mail_sender =
        seed_verified_email_sender(&db, &desk, "owner@example.invalid", "acc_v2_mail_auth").await;

    let casey = create_contact_with_linkedin(
        &desk,
        "Casey Fictional",
        "casey@example.invalid",
        "https://www.linkedin.com/in/fictional-casey/",
    )
    .await;

    let policy = LivePolicy::parse(
        Some("1"),
        Some("enabled"),
        Some(
            &json!([
                {"workspace_id": w, "sender_id": li_sender, "channel": "linkedin", "recipient": "https://www.linkedin.com/in/fictional-casey/"},
                {"workspace_id": w, "sender_id": mail_sender, "channel": "email", "recipient": "casey@example.invalid"}
            ])
            .to_string(),
        ),
    )
    .unwrap();
    let allowlist = WorkspaceCredentialAllowlist::from_json(
        &json!({ w.to_string(): ["env:UNIPILE_LI_OWN", "env:UNIPILE_MAIL_OWN"] }).to_string(),
    )
    .unwrap();

    with_test_policy(policy, Box::pin(async {
        with_test_allowlist(allowlist.clone(), Box::pin(async {
            // Enable both senders as owner.
            desk.own(
                "sender_save",
                json!({"id": li_sender, "version": 1, "enabled": true}),
            )
            .await;
            desk.own(
                "sender_save",
                json!({"id": mail_sender, "version": 1, "enabled": true}),
            )
            .await;

            // 1. Without COMET_LINKEDIN_AUTHORIZED=enabled:
            //    - LinkedIn readiness reports linkedin_delivery_not_authorized blocker.
            //    - LinkedIn touch is HELD ("linkedin delivery not authorized"), 0 HTTP calls.
            //    - Authorized Email touch in same workspace STILL dispatches cleanly!
            //    - Production AuthorizedLive adapter refuses LinkedIn with 0 HTTP calls.
            let (_, camp) = desk.campaign(&[&casey]).await;
            let plan = desk
                .approve(
                    &desk
                        .plan(
                            &camp,
                            &casey,
                            json!([
                                {"channel":"email","sender_id":mail_sender,"subject":"Email OK","body":"Email still works without LinkedIn auth.","due_at":DUE},
                                {"channel":"linkedin","sender_id":li_sender,"subject":"","body":"Must hold without COMET_LINKEDIN_AUTHORIZED.","due_at":plus(DUE, 120).to_rfc3339()}
                            ]),
                        )
                        .await,
                )
                .await;
            let t_mail: Uuid = plan["touches"][0]["id"].as_str().unwrap().parse().unwrap();
            let t_li: Uuid = plan["touches"][1]["id"].as_str().unwrap().parse().unwrap();

            let prod_v2_client = UnipileClient::new(
                UnipileConfig::new_v2(
                    None,
                    MOCK_LI_KEY.into(),
                    None,
                    None,
                    None,
                    DsnPolicy::ProductionHttpsOnly,
                )
                .unwrap(),
            )
            .unwrap();
            let prod_adapter =
                UnipileOutboundAdapter::new(db.clone(), LiveDeliveryGate::AuthorizedLive)
                    .with_allowlist(allowlist.clone());

            with_test_linkedin_authorized(false, Box::pin(async {
                let readiness = prod_adapter.inspect_readiness(w, li_sender).await.unwrap();
                assert!(!readiness.ready_for_delivery);
                assert!(
                    readiness
                        .blockers
                        .contains(&"linkedin_delivery_not_authorized".into())
                );

                let provider = ProductionProvider::new(
                    db.clone(),
                    UnipileDispatchProvider::live_loopback_for_testing(
                        db.clone(),
                        LiveGate::runtime(),
                        allowlist.clone(),
                        mock.env_lookup(),
                    ),
                );
                tick_with(&db, provider, at(DUE)).await;
                let mail_status: String = sqlx::query_scalar(
                    "SELECT status FROM actions WHERE workspace_id=$1 AND touch_id=$2",
                )
                .bind(w)
                .bind(t_mail)
                .fetch_one(&db)
                .await
                .unwrap();
                assert_eq!(mail_status, "accepted");

                let provider2 = ProductionProvider::new(
                    db.clone(),
                    UnipileDispatchProvider::live_loopback_for_testing(
                        db.clone(),
                        LiveGate::runtime(),
                        allowlist.clone(),
                        mock.env_lookup(),
                    ),
                );
                tick_with(&db, provider2, plus(DUE, 120)).await;
                let li_hold: Option<String> = sqlx::query_scalar(
                    "SELECT reason FROM touch_holds WHERE workspace_id=$1 AND touch_id=$2",
                )
                .bind(w)
                .bind(t_li)
                .fetch_optional(&db)
                .await
                .unwrap();
                assert_eq!(li_hold.as_deref(), Some("linkedin delivery not authorized"));

                // Direct AuthorizedLive adapter call refuses before touching network or DB.
                let direct_off = prod_adapter
                    .deliver(
                        w,
                        &prod_v2_client,
                        OutboundRequest {
                            correlation_id: "comet:test:li-prod-off".into(),
                            sender_id: li_sender,
                            action_id: None,
                            payload: OutboundPayload::LinkedinMessage(LinkedinMessage {
                                recipient: "https://www.linkedin.com/in/fictional-casey/".into(),
                                existing_chat_id: None,
                                body: "Refused without COMET_LINKEDIN_AUTHORIZED.".into(),
                            }),
                        },
                    )
                    .await
                    .unwrap();
                assert!(matches!(
                    direct_off,
                    DeliveryOutcome::LiveDeliveryDisabled { .. }
                ));
            }))
            .await;

            // 2. Revoking COMET_LINKEDIN_AUTHORIZED between claim() and attempt() refuses at final
            //    production dispatch with ZERO env reads or HTTP calls!
            let li_auth_flag = Arc::new(AtomicBool::new(true));
            let li_auth_flag_cb = li_auth_flag.clone();
            let env_touched = Arc::new(AtomicBool::new(false));
            let env_touched_cb = env_touched.clone();
            with_test_linkedin_authorized(true, Box::pin(async {
                let recheck_provider = ProductionProvider::new(
                    db.clone(),
                    UnipileDispatchProvider::authorized_live_v2_with_lookup(
                        db.clone(),
                        LiveGate::runtime()
                            .with_linkedin_authorized(move || li_auth_flag_cb.load(Ordering::SeqCst)),
                        Some(allowlist.clone()),
                        move |_| {
                            env_touched_cb.store(true, Ordering::SeqCst);
                            None
                        },
                    ),
                );
                let plan_id: Uuid = plan["id"].as_str().unwrap().parse().unwrap();
                let worker = Worker::new(db.clone(), recheck_provider).with_clock(plus(DUE, 130));
                let claim = worker.claim(w, plan_id, t_li).await.unwrap().unwrap();
                li_auth_flag.store(false, Ordering::SeqCst);
                worker.attempt(claim).await.unwrap();
                assert!(
                    !env_touched.load(Ordering::SeqCst),
                    "final LinkedIn dispatch must fail closed before reading credentials"
                );
                let (st, reason): (String, Option<String>) = sqlx::query_as(
                    "SELECT a.status, j.reason FROM actions a JOIN delivery_jobs j ON j.workspace_id=a.workspace_id AND j.action_id=a.id WHERE a.workspace_id=$1 AND a.touch_id=$2",
                )
                .bind(w)
                .bind(t_li)
                .fetch_one(&db)
                .await
                .unwrap();
                assert_eq!(st, "failed");
                assert_eq!(reason.as_deref(), Some("linkedin delivery not authorized"));

                // 3. Human-approval-only enforcement:
                //    a) Ad-hoc AuthorizedLive LinkedIn deliver with action_id=None is refused!
                let adhoc = prod_adapter
                    .deliver(
                        w,
                        &prod_v2_client,
                        OutboundRequest {
                            correlation_id: "comet:test:li-adhoc-no-action".into(),
                            sender_id: li_sender,
                            action_id: None,
                            payload: OutboundPayload::LinkedinMessage(LinkedinMessage {
                                recipient: "https://www.linkedin.com/in/fictional-casey/".into(),
                                existing_chat_id: None,
                                body: "Ad-hoc unapproved LinkedIn send.".into(),
                            }),
                        },
                    )
                    .await
                    .unwrap();
                assert!(matches!(
                    adhoc,
                    DeliveryOutcome::LiveDeliveryDisabled { ref reason }
                        if reason.contains("human approval required")
                ));

                //    b) Plan whose latest plan_decisions row was inserted by a non-human agent
                //       (`human = false`) is HELD in worker and REFUSED at final dispatch!
                let (_, camp_nonhuman) = desk.campaign(&[&casey]).await;
                let t_nh_at = plus(DUE, 300);
                let p_nh = desk
                    .plan(
                        &camp_nonhuman,
                        &casey,
                        json!([{"channel":"linkedin","sender_id":li_sender,"subject":"","body":"Non-human approved touch.","due_at":t_nh_at.to_rfc3339()}]),
                    )
                    .await;
                let p_nh_id: Uuid = p_nh["id"].as_str().unwrap().parse().unwrap();
                let t_nh: Uuid = p_nh["touches"][0]["id"].as_str().unwrap().parse().unwrap();
                sqlx::query(
                    "INSERT INTO plan_decisions(workspace_id,plan_id,plan_version,actor_id,approved) VALUES($1,$2,1,$3,true)",
                )
                .bind(w)
                .bind(p_nh_id)
                .bind(desk.agent.id)
                .execute(&db)
                .await
                .unwrap();

                let posts_before_nh = mock.state.lock().unwrap().total_posts();
                let provider_nh = ProductionProvider::new(
                    db.clone(),
                    UnipileDispatchProvider::live_loopback_for_testing(
                        db.clone(),
                        LiveGate::runtime(),
                        allowlist.clone(),
                        mock.env_lookup(),
                    ),
                );
                tick_with(&db, provider_nh, t_nh_at).await;
                let nh_hold: Option<String> = sqlx::query_scalar(
                    "SELECT reason FROM touch_holds WHERE workspace_id=$1 AND touch_id=$2",
                )
                .bind(w)
                .bind(t_nh)
                .fetch_optional(&db)
                .await
                .unwrap();
                assert_eq!(nh_hold.as_deref(), Some("human approval required"));
                assert_eq!(mock.state.lock().unwrap().total_posts(), posts_before_nh);

                // Even if an action row exists for the non-human-approved touch, direct dispatch refuses!
                let fake_action_id: Uuid = sqlx::query_scalar(
                    r#"INSERT INTO actions(workspace_id,actor_id,contact_id,contact_version,recipient,subject,body,status,channel,sender_id,plan_id,plan_version,touch_id)
                       VALUES($1,$2,$3,$4,'https://www.linkedin.com/in/fictional-casey/','','Non-human approved touch.','dispatching','linkedin',$5,$6,1,$7)
                       RETURNING id"#,
                )
                .bind(w)
                .bind(desk.agent.id)
                .bind(casey["id"].as_str().unwrap().parse::<Uuid>().unwrap())
                .bind(casey["version"].as_i64().unwrap())
                .bind(li_sender)
                .bind(p_nh_id)
                .bind(t_nh)
                .fetch_one(&db)
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO delivery_jobs(workspace_id,action_id,provider,last_attempt_at) VALUES($1,$2,'unipile',now())",
                )
                .bind(w)
                .bind(fake_action_id)
                .execute(&db)
                .await
                .unwrap();

                let direct_nh = prod_adapter
                    .deliver(
                        w,
                        &prod_v2_client,
                        OutboundRequest {
                            correlation_id: "comet:test:li-nonhuman-action".into(),
                            sender_id: li_sender,
                            action_id: Some(fake_action_id),
                            payload: OutboundPayload::LinkedinMessage(LinkedinMessage {
                                recipient: "https://www.linkedin.com/in/fictional-casey/".into(),
                                existing_chat_id: None,
                                body: "Non-human approved touch.".into(),
                            }),
                        },
                    )
                    .await
                    .unwrap();
                assert!(matches!(
                    direct_nh,
                    DeliveryOutcome::LiveDeliveryDisabled { ref reason }
                        if reason.contains("human approval required")
                ));
                assert_eq!(mock.state.lock().unwrap().total_posts(), posts_before_nh);
            }))
            .await;
        }))
        .await;
    }))
    .await;
}
