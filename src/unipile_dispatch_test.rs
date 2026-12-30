//! Realistic local loopback mock HTTP + PostgreSQL integration tests bridging the durable
//! delivery worker (`src/delivery.rs`) to the typed `UnipileOutboundAdapter` (`src/unipile.rs`)
//! via `UnipileDispatchProvider` (`src/unipile_dispatch.rs`).
//!
//! All external calls target an ephemeral `127.0.0.1` mock server with fictional data only.
//! Production and default dispatch remain strictly disabled (`live_providers_disabled`,
//! `delivery_jobs.provider = 'simulation'`, simulation-only `actions.status`).

use super::super::{FRESH, Worker, provider::Simulation, work};
use super::*;
use crate::crm::campaigns::tests::Desk;
use crate::unipile::{
    AccountStatusWebhook, CORRELATION_HEADER, ConnectStartOptions, DsnPolicy,
    ReconnectStartOptions, UnipileAccountRecord, UnipileAccountService, UnipileClient,
    UnipileConfig, WorkspaceCredentialAllowlist,
};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

const DUE: &str = "2031-03-04T09:00:00Z"; // Tuesday.
const MOCK_MAIL_KEY: &str = "fictional-unipile-mail-key";
const MOCK_LI_KEY: &str = "fictional-unipile-li-key";
const MOCK_WEBHOOK_SECRET: &str = "fictional-unipile-webhook-secret";

fn at(s: &str) -> DateTime<Utc> {
    s.parse().unwrap()
}

fn plus(s: &str, secs: i64) -> DateTime<Utc> {
    at(s) + ChronoDuration::seconds(secs)
}

#[derive(Clone, Debug)]
enum MockFault {
    None,
    Throttle429 { retry_after_secs: u64 },
    Disconnected401,
    PreDispatch503,
    Ambiguous504AfterWrite,
    TimeoutAfterWrite { delay_ms: u64 },
    Ambiguous500WithoutWrite,
    Permanent422,
}

#[derive(Clone, Debug)]
struct RecordedEmail {
    id: String,
    provider_id: String,
    tracking_id: String,
    provider_immutable_id: String,
    api_key: String,
    account_id: String,
    to_email: String,
    subject: String,
    body: String,
    headers: Vec<(String, String)>,
}

#[derive(Clone, Debug)]
struct RecordedChatMessage {
    id: String,
    text: String,
    is_sender: bool,
    timestamp: DateTime<Utc>,
}

#[derive(Clone, Debug)]
struct RecordedChat {
    id: String,
    api_key: String,
    account_id: String,
    attendee_provider_id: String,
    subject: Option<String>,
    inmail: bool,
    messages: Vec<RecordedChatMessage>,
}

#[derive(Default)]
struct MockState {
    accounts: HashMap<String, Value>,
    users: HashMap<String, String>,
    emails: Vec<RecordedEmail>,
    chats: Vec<RecordedChat>,
    requests: Vec<(String, String)>,
    hosted_tokens: Vec<String>,
    email_fault: Option<MockFault>,
    chat_fault: Option<MockFault>,
    next_id: u64,
}

impl MockState {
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

    fn total_send_posts(&self) -> usize {
        self.requests
            .iter()
            .filter(|(m, p)| {
                m == "POST" && (p == "/api/v1/emails" || p.starts_with("/api/v1/chats"))
            })
            .count()
    }
}

struct MockUnipileServer {
    base_url: String,
    state: Arc<Mutex<MockState>>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for MockUnipileServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl MockUnipileServer {
    async fn start() -> Self {
        let state = Arc::new(Mutex::new(MockState::default()));
        let app = Router::new()
            .route("/api/v1/hosted/accounts/link", post(handle_hosted_link))
            .route("/api/v1/accounts/{id}", get(handle_get_account))
            .route("/api/v1/accounts/{id}", delete(handle_delete_account))
            .route(
                "/api/v1/emails",
                post(handle_send_email).get(handle_list_emails),
            )
            .route("/api/v1/users/{identifier}", get(handle_get_user))
            .route(
                "/api/v1/chats",
                post(handle_start_chat).get(handle_list_chats),
            )
            .route(
                "/api/v1/chats/{chat_id}/messages",
                get(handle_list_chat_messages),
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

    fn client(&self, api_key: &str) -> UnipileClient {
        let cfg = UnipileConfig::loopback_for_testing(
            &self.base_url,
            api_key,
            Some(MOCK_WEBHOOK_SECRET.to_owned()),
        )
        .unwrap();
        UnipileClient::new(cfg).unwrap()
    }

    fn client_with_timeout(&self, api_key: &str, timeout: Duration) -> UnipileClient {
        let cfg = UnipileConfig::loopback_for_testing(
            &self.base_url,
            api_key,
            Some(MOCK_WEBHOOK_SECRET.to_owned()),
        )
        .unwrap()
        .with_timeouts(Duration::from_secs(2), timeout);
        UnipileClient::new(cfg).unwrap()
    }

    fn env_lookup(&self) -> impl Fn(&str) -> Option<String> + Send + Sync + 'static {
        let base = self.base_url.clone();
        move |key: &str| match key {
            "UNIPILE_MAIL_API_KEY" => Some(MOCK_MAIL_KEY.to_owned()),
            "UNIPILE_MAIL_DSN" => Some(base.clone()),
            "UNIPILE_MAIL_WEBHOOK_SECRET" => Some(MOCK_WEBHOOK_SECRET.to_owned()),
            "UNIPILE_LI_API_KEY" => Some(MOCK_LI_KEY.to_owned()),
            "UNIPILE_LI_DSN" => Some(base.clone()),
            "UNIPILE_LI_WEBHOOK_SECRET" => Some(MOCK_WEBHOOK_SECRET.to_owned()),
            _ => None,
        }
    }

    fn add_email_account(&self, id: &str, status: &str) {
        self.add_email_account_with_mailbox(id, "desk@example.invalid", status);
    }

    fn add_email_account_with_mailbox(&self, id: &str, mailbox: &str, status: &str) {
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

    fn add_linkedin_account(&self, id: &str, status: &str, premium_features: &[&str]) {
        self.add_linkedin_account_with_identity(id, "fictional-desk", status, premium_features);
    }

    fn add_linkedin_account_with_identity(
        &self,
        id: &str,
        public_identifier: &str,
        status: &str,
        premium_features: &[&str],
    ) {
        self.state.lock().unwrap().accounts.insert(
            id.to_owned(),
            json!({
                "object": "Account",
                "id": id,
                "type": "LINKEDIN",
                "name": "Fictional Sender",
                "sources": [{"id": format!("{id}_src"), "status": status}],
                "connection_params": {
                    "im": {
                        "id": format!("ACo{id}"),
                        "publicIdentifier": public_identifier,
                        "premiumFeatures": premium_features
                    }
                }
            }),
        );
    }

    fn last_hosted_link_state_token(&self) -> String {
        self.state
            .lock()
            .unwrap()
            .hosted_tokens
            .last()
            .cloned()
            .expect("expected a POST /api/v1/hosted/accounts/link request")
    }

    fn signed_notify_envelope(
        status: &str,
        account_id: &str,
        state_token: &str,
    ) -> (Vec<u8>, String, DateTime<Utc>) {
        let now = Utc::now();
        let body = serde_json::to_vec(&json!({
            "status": status,
            "account_id": account_id,
            "name": state_token
        }))
        .unwrap();
        let ts = now.timestamp();
        let mut mac = Hmac::<Sha256>::new_from_slice(MOCK_WEBHOOK_SECRET.as_bytes()).unwrap();
        mac.update(ts.to_string().as_bytes());
        mac.update(b".");
        mac.update(&body);
        let sig = format!("t={ts},v0={}", hex::encode(mac.finalize().into_bytes()));
        (body, sig, now)
    }

    fn add_linkedin_user(&self, slug: &str, provider_id: &str) {
        self.state
            .lock()
            .unwrap()
            .users
            .insert(slug.to_owned(), provider_id.to_owned());
    }
}

fn require_api_key(headers: &HeaderMap) -> std::result::Result<String, Response> {
    let key = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if matches!(key, MOCK_MAIL_KEY | MOCK_LI_KEY) {
        Ok(key.to_owned())
    } else {
        Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "object": "Error",
                "status": 401,
                "type": "errors/invalid_api_key",
                "detail": "Missing or invalid X-API-KEY"
            })),
        )
            .into_response())
    }
}

fn parse_multipart(headers: &HeaderMap, body: &Bytes) -> BTreeMap<String, String> {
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
    let delimiter = format!("--{boundary}");
    for chunk in raw.split(&delimiter).skip(1) {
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

async fn apply_fault(fault: MockFault) -> Option<Response> {
    match fault {
        MockFault::None => None,
        MockFault::Throttle429 { retry_after_secs } => Some(
            (
                StatusCode::TOO_MANY_REQUESTS,
                [("retry-after", retry_after_secs.to_string())],
                Json(json!({
                    "object": "Error",
                    "status": 429,
                    "type": "errors/too_many_requests",
                    "detail": "Rate limit exceeded"
                })),
            )
                .into_response(),
        ),
        MockFault::Disconnected401 => Some(
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({
                    "object": "Error",
                    "status": 401,
                    "type": "errors/disconnected_account",
                    "detail": "Account session revoked"
                })),
            )
                .into_response(),
        ),
        MockFault::PreDispatch503 => Some(
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "object": "Error",
                    "status": 503,
                    "type": "errors/service_unavailable",
                    "detail": "Upstream temporarily unavailable"
                })),
            )
                .into_response(),
        ),
        MockFault::Ambiguous504AfterWrite => Some(
            (
                StatusCode::GATEWAY_TIMEOUT,
                Json(json!({
                    "object": "Error",
                    "status": 504,
                    "type": "errors/gateway_timeout",
                    "detail": "Gateway timed out after accepting write"
                })),
            )
                .into_response(),
        ),
        MockFault::TimeoutAfterWrite { delay_ms } => {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            None
        }
        MockFault::Ambiguous500WithoutWrite => Some(
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "object": "Error",
                    "status": 500,
                    "type": "errors/internal_error",
                    "detail": "Ambiguous server error"
                })),
            )
                .into_response(),
        ),
        MockFault::Permanent422 => Some(
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({
                    "object": "Error",
                    "status": 422,
                    "type": "errors/invalid_recipient",
                    "detail": "Recipient rejected by provider"
                })),
            )
                .into_response(),
        ),
    }
}

async fn handle_hosted_link(
    State(state): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(r) = require_api_key(&headers) {
        return r;
    }
    let mut s = state.lock().unwrap();
    s.requests
        .push(("POST".into(), "/api/v1/hosted/accounts/link".into()));
    let id = s.alloc("hosted");
    let token = body["name"].as_str().unwrap_or("").to_owned();
    s.hosted_tokens.push(token.clone());
    (
        StatusCode::CREATED,
        Json(json!({
            "object": "AccountHostedLink",
            "url": format!("http://127.0.0.1/hosted/{id}?state={token}")
        })),
    )
        .into_response()
}

async fn handle_get_account(
    State(state): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = require_api_key(&headers) {
        return r;
    }
    let mut s = state.lock().unwrap();
    s.requests
        .push(("GET".into(), format!("/api/v1/accounts/{id}")));
    match s.accounts.get(&id).cloned() {
        Some(acc) => (StatusCode::OK, Json(acc)).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"type": "errors/resource_not_found", "detail": "Not found"})),
        )
            .into_response(),
    }
}

async fn handle_delete_account(
    State(state): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = require_api_key(&headers) {
        return r;
    }
    let mut s = state.lock().unwrap();
    s.requests
        .push(("DELETE".into(), format!("/api/v1/accounts/{id}")));
    s.accounts.remove(&id);
    (StatusCode::OK, Json(json!({"object": "AccountDeleted"}))).into_response()
}

async fn handle_send_email(
    State(state): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let api_key = match require_api_key(&headers) {
        Ok(k) => k,
        Err(r) => return r,
    };
    let fields = parse_multipart(&headers, &body);
    let fault = {
        let mut s = state.lock().unwrap();
        s.requests.push(("POST".into(), "/api/v1/emails".into()));
        s.email_fault.take().unwrap_or(MockFault::None)
    };
    let persist = matches!(
        fault,
        MockFault::None | MockFault::Ambiguous504AfterWrite | MockFault::TimeoutAfterWrite { .. }
    );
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
        let id = s.alloc("email");
        let provider_id = s.alloc("msg");
        let tracking_id = s.alloc("trk");
        let immutable_id = s.alloc("imm");
        let rec = RecordedEmail {
            id,
            provider_id,
            tracking_id,
            provider_immutable_id: immutable_id,
            api_key,
            account_id: fields.get("account_id").cloned().unwrap_or_default(),
            to_email,
            subject: fields.get("subject").cloned().unwrap_or_default(),
            body: fields.get("body").cloned().unwrap_or_default(),
            headers: custom_headers,
        };
        s.emails.push(rec.clone());
        Some(rec)
    } else {
        None
    };

    if let Some(resp) = apply_fault(fault).await {
        return resp;
    }
    let rec = created.unwrap();
    (
        StatusCode::CREATED,
        Json(json!({
            "object": "EmailSent",
            "id": rec.id,
            "provider_id": rec.provider_id,
            "tracking_id": rec.tracking_id,
            "provider_immutable_id": rec.provider_immutable_id
        })),
    )
        .into_response()
}

async fn handle_list_emails(
    State(state): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = require_api_key(&headers) {
        return r;
    }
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
                "provider_immutable_id": e.provider_immutable_id,
                "to_attendees": [{"identifier": e.to_email}],
                "headers": e.headers.iter().map(|(n, v)| json!({"name": n, "value": v})).collect::<Vec<_>>()
            })
        })
        .collect();
    (StatusCode::OK, Json(json!({"items": items}))).into_response()
}

async fn handle_get_user(
    State(state): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Path(identifier): Path<String>,
) -> Response {
    if let Err(r) = require_api_key(&headers) {
        return r;
    }
    let mut s = state.lock().unwrap();
    s.requests
        .push(("GET".into(), format!("/api/v1/users/{identifier}")));
    match s.users.get(&identifier).cloned() {
        Some(pid) => (
            StatusCode::OK,
            Json(json!({"provider_id": pid, "public_identifier": identifier})),
        )
            .into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"type": "errors/user_not_found", "detail": "Not found"})),
        )
            .into_response(),
    }
}

async fn handle_start_chat(
    State(state): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let api_key = match require_api_key(&headers) {
        Ok(k) => k,
        Err(r) => return r,
    };
    let fields = parse_multipart(&headers, &body);
    let fault = {
        let mut s = state.lock().unwrap();
        s.requests.push(("POST".into(), "/api/v1/chats".into()));
        s.chat_fault.take().unwrap_or(MockFault::None)
    };
    let persist = matches!(
        fault,
        MockFault::None | MockFault::Ambiguous504AfterWrite | MockFault::TimeoutAfterWrite { .. }
    );
    let created = if persist {
        let mut s = state.lock().unwrap();
        let chat_id = s.alloc("chat");
        let msg_id = s.alloc("li_msg");
        let msg = RecordedChatMessage {
            id: msg_id.clone(),
            text: fields.get("text").cloned().unwrap_or_default(),
            is_sender: true,
            timestamp: Utc::now(),
        };
        s.chats.push(RecordedChat {
            id: chat_id.clone(),
            api_key,
            account_id: fields.get("account_id").cloned().unwrap_or_default(),
            attendee_provider_id: fields.get("attendees_ids").cloned().unwrap_or_default(),
            subject: fields.get("subject").cloned(),
            inmail: fields.get("linkedin[inmail]").map(String::as_str) == Some("true"),
            messages: vec![msg],
        });
        Some((chat_id, msg_id))
    } else {
        None
    };

    if let Some(resp) = apply_fault(fault).await {
        return resp;
    }
    let (chat_id, msg_id) = created.unwrap();
    (
        StatusCode::CREATED,
        Json(json!({"object": "ChatStarted", "chat_id": chat_id, "message_id": msg_id})),
    )
        .into_response()
}

async fn handle_list_chats(
    State(state): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = require_api_key(&headers) {
        return r;
    }
    let mut s = state.lock().unwrap();
    s.requests.push(("GET".into(), "/api/v1/chats".into()));
    let account_id = query.get("account_id").map(String::as_str);
    let items: Vec<Value> = s
        .chats
        .iter()
        .filter(|c| account_id.is_none_or(|a| c.account_id == a))
        .map(|c| {
            json!({
                "id": c.id,
                "attendee_provider_id": c.attendee_provider_id,
                "attendees": [{"provider_id": c.attendee_provider_id}]
            })
        })
        .collect();
    (StatusCode::OK, Json(json!({"items": items}))).into_response()
}

async fn handle_list_chat_messages(
    State(state): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Path(chat_id): Path<String>,
) -> Response {
    if let Err(r) = require_api_key(&headers) {
        return r;
    }
    let mut s = state.lock().unwrap();
    s.requests
        .push(("GET".into(), format!("/api/v1/chats/{chat_id}/messages")));
    let items: Vec<Value> = s
        .chats
        .iter()
        .find(|c| c.id == chat_id)
        .map(|c| {
            c.messages
                .iter()
                .map(|m| {
                    json!({
                        "id": m.id,
                        "text": m.text,
                        "is_sender": if m.is_sender { 1 } else { 0 },
                        "timestamp": m.timestamp
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    (StatusCode::OK, Json(json!({"items": items}))).into_response()
}

struct TouchSpec<'a> {
    channel: &'a str,
    sender_id: Uuid,
    recipient: &'a str,
    subject: &'a str,
    body: &'a str,
    due_at: &'a str,
}

struct UnipilePlanFixture {
    desk: Desk,
    workspace_id: Uuid,
    contact: Value,
    audience: Value,
    campaign: Value,
}

impl UnipilePlanFixture {
    async fn new(db: &PgPool) -> Self {
        let desk = Desk::new(db).await;
        let workspace_id = desk.owner.workspace_id;
        let contact = desk
            .ask(
                "contact_create",
                json!({"name": "Robin Patel", "email": "robin@example.invalid"}),
            )
            .await;
        let (audience, campaign) = desk.campaign(&[&contact]).await;
        Self {
            desk,
            workspace_id,
            contact,
            audience,
            campaign,
        }
    }

    fn contact_id(&self) -> Uuid {
        self.contact["id"].as_str().unwrap().parse().unwrap()
    }

    async fn set_linkedin_address(&mut self, address: &str) {
        let ver = self.contact["version"].as_i64().unwrap();
        let updated = self
            .desk
            .own(
                "contact_address_set",
                json!({
                    "contact_id": self.contact["id"],
                    "version": ver,
                    "channel": "linkedin",
                    "address": address
                }),
            )
            .await;
        self.contact["version"] = updated["version"].clone();
    }

    async fn next_campaign(&mut self) {
        let (aud, camp) = self.desk.campaign(&[&self.contact]).await;
        self.audience = aud;
        self.campaign = camp;
    }

    async fn create_unipile_sender(
        &self,
        channel: &str,
        address: &str,
        credential_ref: Option<&str>,
    ) -> Value {
        let mut args = json!({
            "name": format!("Unipile {channel}"),
            "channel": channel,
            "address": address,
            "provider": "unipile",
            "enabled": false
        });
        if let Some(c) = credential_ref {
            args["credential_ref"] = json!(c);
        }
        self.desk.own("sender_save", args).await
    }

    fn allowlist(&self) -> WorkspaceCredentialAllowlist {
        WorkspaceCredentialAllowlist::from_json(
            &json!({
                self.workspace_id.to_string(): ["env:UNIPILE_MAIL", "env:UNIPILE_LI"]
            })
            .to_string(),
        )
        .unwrap()
    }

    async fn connect_sender(
        &self,
        mock: &MockUnipileServer,
        client: &UnipileClient,
        sender_id: Uuid,
        provider_account_id: &str,
    ) -> UnipileAccountRecord {
        UnipileAccountService::start_connect(
            &self.desk.db,
            client,
            self.workspace_id,
            self.desk.owner.id,
            sender_id,
            ConnectStartOptions::default(),
        )
        .await
        .unwrap();
        let state_token = mock.last_hosted_link_state_token();
        let (body, sig, now) = MockUnipileServer::signed_notify_envelope(
            "CREATION_SUCCESS",
            provider_account_id,
            &state_token,
        );
        UnipileAccountService::handle_signed_hosted_auth_notify(
            &self.desk.db,
            client,
            Some(self.workspace_id),
            Some(sender_id),
            Some(self.desk.owner.id),
            Some(provider_account_id),
            &sig,
            &body,
            now,
            300,
        )
        .await
        .unwrap()
    }

    /// Creates an owner-approved outreach plan referencing `provider = 'unipile'` touches while
    /// keeping `sender_accounts.live_providers_disabled` (`enabled = false`) strictly enforced.
    async fn create_approved_plan(&self, touches: &[TouchSpec<'_>]) -> (Uuid, Vec<Uuid>) {
        let plan_id = Uuid::new_v4();
        let campaign_id: Uuid = self.campaign["id"].as_str().unwrap().parse().unwrap();
        let audience_id: Uuid = self.audience["id"].as_str().unwrap().parse().unwrap();
        let contact_id = self.contact_id();
        let contact_version = self.contact["version"].as_i64().unwrap();

        sqlx::query(
            r#"INSERT INTO outreach_plans(
                workspace_id, id, campaign_id, audience_id, contact_id, actor_id, contact_version, status
            ) VALUES($1,$2,$3,$4,$5,$6,$7,'active')"#,
        )
        .bind(self.workspace_id)
        .bind(plan_id)
        .bind(campaign_id)
        .bind(audience_id)
        .bind(contact_id)
        .bind(self.desk.agent.id)
        .bind(contact_version)
        .execute(&self.desk.db)
        .await
        .unwrap();

        let mut touch_ids = Vec::with_capacity(touches.len());
        for spec in touches {
            let tid = Uuid::new_v4();
            sqlx::query(
                r#"INSERT INTO plan_touches(
                    workspace_id, id, plan_id, contact_id, channel, sender_id, recipient, subject, body, due_at
                ) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)"#,
            )
            .bind(self.workspace_id)
            .bind(tid)
            .bind(plan_id)
            .bind(contact_id)
            .bind(spec.channel)
            .bind(spec.sender_id)
            .bind(spec.recipient)
            .bind(spec.subject)
            .bind(spec.body)
            .bind(at(spec.due_at))
            .execute(&self.desk.db)
            .await
            .unwrap();
            touch_ids.push(tid);
        }

        sqlx::query(
            "INSERT INTO plan_versions(workspace_id,id,version,actor_id,snapshot) VALUES($1,$2,1,$3,$4)",
        )
        .bind(self.workspace_id)
        .bind(plan_id)
        .bind(self.desk.agent.id)
        .bind(json!({"id": plan_id, "version": 1, "status": "active", "requested_status": "active"}))
        .execute(&self.desk.db)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO plan_decisions(workspace_id,plan_id,plan_version,actor_id,approved) VALUES($1,$2,1,$3,true)",
        )
        .bind(self.workspace_id)
        .bind(plan_id)
        .bind(self.desk.owner.id)
        .execute(&self.desk.db)
        .await
        .unwrap();

        (plan_id, touch_ids)
    }

    async fn action_status(&self, touch_id: Uuid) -> Option<String> {
        sqlx::query_scalar("SELECT status FROM actions WHERE workspace_id=$1 AND touch_id=$2")
            .bind(self.workspace_id)
            .bind(touch_id)
            .fetch_optional(&self.desk.db)
            .await
            .unwrap()
    }

    async fn hold_reason(&self, touch_id: Uuid) -> Option<String> {
        sqlx::query_scalar("SELECT reason FROM touch_holds WHERE workspace_id=$1 AND touch_id=$2")
            .bind(self.workspace_id)
            .bind(touch_id)
            .fetch_optional(&self.desk.db)
            .await
            .unwrap()
    }

    async fn plan_status(&self, plan_id: Uuid) -> String {
        sqlx::query_scalar("SELECT status FROM outreach_plans WHERE workspace_id=$1 AND id=$2")
            .bind(self.workspace_id)
            .bind(plan_id)
            .fetch_one(&self.desk.db)
            .await
            .unwrap()
    }
}

async fn run_tick<P: Provider>(db: &PgPool, provider: P, now: DateTime<Utc>) {
    let (_stop, flag) = watch::channel(false);
    Worker::new(db.clone(), provider)
        .with_clock(now)
        .with_send_timeout(Duration::from_secs(5))
        .tick(&flag)
        .await
        .unwrap();
}

#[sqlx::test]
async fn default_and_production_dispatch_stay_strictly_disabled(db: PgPool) {
    let mock = MockUnipileServer::start().await;
    mock.add_email_account("acc_mail_disabled", "OK");
    let mail_client = mock.client(MOCK_MAIL_KEY);

    let fx = UnipilePlanFixture::new(&db).await;
    let sender = fx
        .create_unipile_sender("email", "desk@example.invalid", Some("env:UNIPILE_MAIL"))
        .await;
    let sender_id: Uuid = sender["id"].as_str().unwrap().parse().unwrap();
    fx.connect_sender(&mock, &mail_client, sender_id, "acc_mail_disabled")
        .await;

    // 1. PostgreSQL `live_providers_disabled` constraint remains enforced.
    let err = sqlx::query("UPDATE sender_accounts SET enabled=true WHERE id=$1")
        .bind(sender_id)
        .execute(&db)
        .await
        .unwrap_err();
    assert_eq!(
        err.as_database_error().unwrap().constraint(),
        Some("live_providers_disabled")
    );

    // 2. MCP `sender_list` and `identity` still report disabled / simulation-only.
    let listed = fx.desk.ask("sender_list", json!({})).await;
    assert_eq!(listed["live_senders"], 0);
    assert_eq!(listed["external_delivery"], false);
    assert_eq!(listed["senders"][0]["availability"], "disabled");
    assert_eq!(listed["senders"][0]["ready_for_delivery"], false);
    assert_eq!(
        fx.desk.ask("identity", json!({})).await["external_delivery"],
        false
    );

    let (plan_id, touches) = fx
        .create_approved_plan(&[TouchSpec {
            channel: "email",
            sender_id,
            recipient: "robin@example.invalid",
            subject: "Disabled check",
            body: "Must never leave while disabled.",
            due_at: DUE,
        }])
        .await;
    let touch_id = touches[0];

    // 3. Default production Simulation worker refuses to claim Unipile touches.
    run_tick(&db, Simulation(db.clone()), at(DUE)).await;
    assert_eq!(fx.action_status(touch_id).await, None);
    assert!(fx.hold_reason(touch_id).await.is_some());
    assert_eq!(mock.state.lock().unwrap().total_send_posts(), 0);

    // 4. Default UnipileDispatchProvider::disabled keeps DispatchMode::SimulationOnly and refuses
    //    both worker ticks and direct send/lookup calls with zero HTTP calls and zero silent simulation.
    let disabled = UnipileDispatchProvider::disabled(db.clone());
    assert_eq!(disabled.dispatch_mode(), DispatchMode::SimulationOnly);
    let direct_msg = Message {
        workspace_id: fx.workspace_id,
        action_id: Uuid::new_v4(),
        key: touch_id,
        sender_id,
        channel: "email".into(),
        recipient: "robin@example.invalid".into(),
        subject: "Disabled check".into(),
        body: "Must never send.".into(),
    };
    let send_ans = disabled.send(&direct_msg).await;
    assert!(matches!(send_ans, Answer::Refused(ref r) if r.contains("live_providers_disabled")));
    let lookup_ans = disabled
        .lookup_in(&Lookup {
            workspace_id: fx.workspace_id,
            action_id: direct_msg.action_id,
            key: touch_id,
            sender_id,
        })
        .await;
    assert!(matches!(lookup_ans, Answer::Refused(ref r) if r.contains("live_providers_disabled")));
    run_tick(&db, disabled, at(DUE)).await;
    assert_eq!(fx.action_status(touch_id).await, None);
    assert_eq!(mock.state.lock().unwrap().total_send_posts(), 0);

    // 5. Production HTTPS or external non-loopback Unipile clients are refused by the loopback seam.
    let prod_cfg = UnipileConfig::new(
        "https://api12.unipile.com:13421",
        "fictional-prod-key".into(),
        None,
        None,
        DsnPolicy::ProductionHttpsOnly,
    )
    .unwrap();
    let prod_client = UnipileClient::new(prod_cfg).unwrap();
    assert!(UnipileDispatchProvider::loopback_with_client(db.clone(), prod_client).is_err());

    let bad_env_provider = UnipileDispatchProvider::loopback_with_env_lookup(
        db.clone(),
        fx.allowlist(),
        |k| match k {
            "UNIPILE_MAIL_API_KEY" => Some(MOCK_MAIL_KEY.into()),
            "UNIPILE_MAIL_DSN" => Some("https://api12.unipile.com:13421".into()),
            _ => None,
        },
    );
    let refused_non_loopback = bad_env_provider.send(&direct_msg).await;
    assert!(
        matches!(refused_non_loopback, Answer::Refused(ref r) if r.contains("loopback")),
        "{refused_non_loopback:?}"
    );

    // 5b. Unallowlisted or cross-workspace credential aliases fail closed with zero HTTP calls.
    let foreign_allowlist = WorkspaceCredentialAllowlist::from_json(
        &json!({Uuid::new_v4().to_string(): ["env:UNIPILE_MAIL"]}).to_string(),
    )
    .unwrap();
    let unallowlisted_provider = UnipileDispatchProvider::loopback_with_env_lookup(
        db.clone(),
        foreign_allowlist,
        mock.env_lookup(),
    );
    let refused_allowlist = unallowlisted_provider.send(&direct_msg).await;
    assert!(
        matches!(refused_allowlist, Answer::Refused(ref r) if r.contains("authorized")),
        "{refused_allowlist:?}"
    );
    assert_eq!(mock.state.lock().unwrap().total_send_posts(), 0);

    // 6. A loopback Unipile worker never silently simulates a `provider = 'simulation'` sender.
    let sim_sender = fx.desk.sender("email", "sim@example.invalid").await;
    let sim_sender_id: Uuid = sim_sender["id"].as_str().unwrap().parse().unwrap();
    let (_, sim_campaign) = fx.desk.campaign(&[&fx.contact]).await;
    let sim_plan = fx
        .desk
        .plan(
            &sim_campaign,
            &fx.contact,
            json!([{
                "channel": "email",
                "sender_id": sim_sender_id,
                "subject": "Sim touch",
                "body": "Must not be simulated by Unipile provider",
                "due_at": DUE
            }]),
        )
        .await;
    fx.desk.approve(&sim_plan).await;
    let sim_plan_id: Uuid = sim_plan["id"].as_str().unwrap().parse().unwrap();
    let sim_touch_id: Uuid = sim_plan["touches"][0]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let loopback = UnipileDispatchProvider::loopback_with_env_lookup(
        db.clone(),
        fx.allowlist(),
        mock.env_lookup(),
    );
    // Worker claim with loopback Unipile provider holds simulation touch (never claims or simulates it).
    let sim_claim = Worker::new(
        db.clone(),
        UnipileDispatchProvider::loopback_with_env_lookup(
            db.clone(),
            fx.allowlist(),
            mock.env_lookup(),
        ),
    )
    .with_clock(at(DUE))
    .claim(fx.workspace_id, sim_plan_id, sim_touch_id)
    .await
    .unwrap();
    assert!(sim_claim.is_none());
    assert_eq!(fx.action_status(sim_touch_id).await, None);
    assert_eq!(
        fx.hold_reason(sim_touch_id).await.as_deref(),
        Some("sender provider is simulation")
    );
    // Direct send with a simulation sender is explicitly refused.
    let sim_direct = loopback
        .send(&Message {
            workspace_id: fx.workspace_id,
            action_id: Uuid::new_v4(),
            key: sim_touch_id,
            sender_id: sim_sender_id,
            channel: "email".into(),
            recipient: "robin@example.invalid".into(),
            subject: "Sim touch".into(),
            body: "Must not simulate".into(),
        })
        .await;
    assert!(matches!(sim_direct, Answer::Refused(_)));

    // 7. Production `delivery::work` loop still starts and stops cleanly without dispatching Unipile.
    let (stop, flag) = watch::channel(false);
    let handle = tokio::spawn(work(db.clone(), flag, super::super::WorkerHealth::new()));
    tokio::time::sleep(Duration::from_millis(100)).await;
    stop.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .unwrap()
        .unwrap();

    // Still zero Unipile deliveries, zero simulated_messages, plan untouched.
    let uni_count: i64 = sqlx::query_scalar("SELECT count(*) FROM unipile_deliveries")
        .fetch_one(&db)
        .await
        .unwrap();
    let sim_count: i64 = sqlx::query_scalar("SELECT count(*) FROM simulated_messages")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!((uni_count, sim_count), (0, 0));
    assert_eq!(fx.plan_status(plan_id).await, "active");
}

#[sqlx::test]
async fn worker_dispatches_email_and_linkedin_plan_touches_and_persists_linked_outcomes(
    db: PgPool,
) {
    let mock = MockUnipileServer::start().await;
    mock.add_email_account("acc_mail_live_loop", "OK");
    mock.add_linkedin_account("acc_li_live_loop", "OK", &["sales_navigator"]);
    mock.add_linkedin_user("robin-patel", "ACoFictionalRobin01");

    let mut fx = UnipilePlanFixture::new(&db).await;
    fx.set_linkedin_address("https://www.linkedin.com/in/robin-patel/")
        .await;

    let mail_sender = fx
        .create_unipile_sender("email", "desk@example.invalid", Some("env:UNIPILE_MAIL"))
        .await;
    let mail_sender_id: Uuid = mail_sender["id"].as_str().unwrap().parse().unwrap();
    let mail_acc = fx
        .connect_sender(
            &mock,
            &mock.client(MOCK_MAIL_KEY),
            mail_sender_id,
            "acc_mail_live_loop",
        )
        .await;

    let li_sender = fx
        .create_unipile_sender("linkedin", "fictional-desk", Some("env:UNIPILE_LI"))
        .await;
    let li_sender_id: Uuid = li_sender["id"].as_str().unwrap().parse().unwrap();
    let li_acc = fx
        .connect_sender(
            &mock,
            &mock.client(MOCK_LI_KEY),
            li_sender_id,
            "acc_li_live_loop",
        )
        .await;

    let due2 = "2031-03-04T10:00:00Z";
    let due3 = "2031-03-04T11:00:00Z";
    let (plan_id, touches) = fx
        .create_approved_plan(&[
            TouchSpec {
                channel: "email",
                sender_id: mail_sender_id,
                recipient: "robin@example.invalid",
                subject: "Welcome Robin",
                body: "Fictional email touch body.",
                due_at: DUE,
            },
            TouchSpec {
                channel: "linkedin",
                sender_id: li_sender_id,
                recipient: "https://www.linkedin.com/in/robin-patel/",
                subject: "",
                body: "Fictional LinkedIn DM body.",
                due_at: due2,
            },
            TouchSpec {
                channel: "linkedin",
                sender_id: li_sender_id,
                recipient: "https://www.linkedin.com/in/robin-patel/",
                subject: "InMail subject",
                body: "Fictional LinkedIn InMail body.",
                due_at: due3,
            },
        ])
        .await;

    let allowlist = fx.allowlist();
    let provider = || {
        UnipileDispatchProvider::loopback_with_env_lookup(
            db.clone(),
            allowlist.clone(),
            mock.env_lookup(),
        )
    };

    // Touch 1 (Email) dispatches at DUE.
    run_tick(&db, provider(), at(DUE)).await;
    assert_eq!(
        fx.action_status(touches[0]).await.as_deref(),
        Some("simulated")
    );
    assert_eq!(fx.action_status(touches[1]).await, None);

    // Touch 2 (LinkedIn DM) dispatches at due2.
    run_tick(&db, provider(), at(due2)).await;
    assert_eq!(
        fx.action_status(touches[1]).await.as_deref(),
        Some("simulated")
    );
    assert_eq!(fx.action_status(touches[2]).await, None);

    // Touch 3 (LinkedIn InMail with subject) dispatches at due3.
    run_tick(&db, provider(), at(due3)).await;
    assert_eq!(
        fx.action_status(touches[2]).await.as_deref(),
        Some("simulated")
    );

    // Next tick completes the plan via OVER.
    run_tick(&db, provider(), plus(due3, 60)).await;
    assert_eq!(fx.plan_status(plan_id).await, "completed");

    // Verify exact mock HTTP payloads handed off by the worker.
    {
        let s = mock.state.lock().unwrap();
        assert_eq!(s.emails.len(), 1);
        let e = &s.emails[0];
        assert_eq!(e.api_key, MOCK_MAIL_KEY);
        assert_eq!(e.account_id, "acc_mail_live_loop");
        assert_eq!(e.to_email, "robin@example.invalid");
        assert_eq!(e.subject, "Welcome Robin");
        assert_eq!(e.body, "Fictional email touch body.");
        assert!(
            e.headers.iter().any(|(n, v)| {
                n == CORRELATION_HEADER && v == &touch_correlation_id(touches[0])
            })
        );

        assert_eq!(s.chats.len(), 2);
        assert_eq!(s.chats[0].api_key, MOCK_LI_KEY);
        assert_eq!(s.chats[0].account_id, "acc_li_live_loop");
        assert_eq!(s.chats[0].attendee_provider_id, "ACoFictionalRobin01");
        assert!(!s.chats[0].inmail);
        assert_eq!(s.chats[0].messages[0].text, "Fictional LinkedIn DM body.");

        assert_eq!(s.chats[1].account_id, "acc_li_live_loop");
        assert_eq!(s.chats[1].attendee_provider_id, "ACoFictionalRobin01");
        assert!(s.chats[1].inmail);
        assert_eq!(s.chats[1].subject.as_deref(), Some("InMail subject"));
        assert_eq!(
            s.chats[1].messages[0].text,
            "Fictional LinkedIn InMail body."
        );
    }

    // Verify PostgreSQL linked outcomes across actions, delivery_jobs, and unipile_deliveries.
    #[derive(sqlx::FromRow)]
    struct LinkedOutcome {
        action_id: Uuid,
        touch_id: Uuid,
        sender_id: Uuid,
        unipile_account_id: Option<Uuid>,
        provider_account_id: String,
        correlation_id: String,
        status: String,
        provider_message_id: Option<String>,
        provider_chat_id: Option<String>,
    }
    let linked: Vec<LinkedOutcome> = sqlx::query_as(
        r#"SELECT a.id AS action_id, a.touch_id, d.sender_id, d.unipile_account_id,
                  d.provider_account_id, d.correlation_id, d.status,
                  d.provider_message_id, d.provider_chat_id
           FROM actions a
           JOIN delivery_jobs j ON j.workspace_id = a.workspace_id AND j.action_id = a.id
           JOIN unipile_deliveries d ON d.workspace_id = a.workspace_id AND d.action_id = a.id
           WHERE a.workspace_id = $1 AND a.plan_id = $2
           ORDER BY a.created_at"#,
    )
    .bind(fx.workspace_id)
    .bind(plan_id)
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(linked.len(), 3);
    assert_eq!(linked[0].touch_id, touches[0]);
    assert_eq!(linked[0].sender_id, mail_sender_id);
    assert_eq!(linked[0].unipile_account_id, Some(mail_acc.id));
    assert_eq!(linked[0].provider_account_id, "acc_mail_live_loop");
    assert_eq!(linked[0].correlation_id, touch_correlation_id(touches[0]));
    assert_eq!(linked[0].status, "sent");
    assert!(linked[0].provider_message_id.is_some());

    assert_eq!(linked[1].touch_id, touches[1]);
    assert_eq!(linked[1].sender_id, li_sender_id);
    assert_eq!(linked[1].unipile_account_id, Some(li_acc.id));
    assert_eq!(linked[1].status, "sent");
    assert!(linked[1].provider_message_id.is_some());
    assert!(linked[1].provider_chat_id.is_some());

    assert_eq!(linked[2].touch_id, touches[2]);
    assert_eq!(linked[2].status, "sent");
    assert!(linked[2].provider_message_id.is_some());
    assert!(linked[2].provider_chat_id.is_some());

    // Owner command `unipile_delivery_list` exposes linked records; `simulated_messages` stays empty.
    let uni_list = fx
        .desk
        .own(
            "unipile_delivery_list",
            json!({"action_id": linked[0].action_id}),
        )
        .await;
    assert_eq!(uni_list["deliveries"].as_array().unwrap().len(), 1);
    assert_eq!(
        uni_list["deliveries"][0]["action_id"],
        json!(linked[0].action_id)
    );
    assert_eq!(uni_list["deliveries"][0]["status"], "sent");

    // Simulation-only constraints remain intact on delivery_jobs and actions.
    let job_providers: Vec<String> = sqlx::query_scalar("SELECT provider FROM delivery_jobs")
        .fetch_all(&db)
        .await
        .unwrap();
    assert!(job_providers.iter().all(|p| p == "simulation"));
    let sim_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM simulated_messages")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(sim_rows, 0);
}

#[sqlx::test]
async fn uncertain_outcomes_reconcile_without_blind_resend_across_email_linkedin_and_crashes(
    db: PgPool,
) {
    let mock = MockUnipileServer::start().await;
    mock.add_email_account("acc_mail_unc", "OK");
    mock.add_linkedin_account("acc_li_unc", "OK", &[]);
    mock.add_linkedin_user("robin-unc", "ACoFictionalUnc01");

    let mut fx = UnipilePlanFixture::new(&db).await;
    fx.set_linkedin_address("robin-unc").await;

    let mail_sender_id: Uuid = fx
        .create_unipile_sender("email", "desk@example.invalid", Some("env:UNIPILE_MAIL"))
        .await["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    fx.connect_sender(
        &mock,
        &mock.client(MOCK_MAIL_KEY),
        mail_sender_id,
        "acc_mail_unc",
    )
    .await;

    let li_sender_id: Uuid = fx
        .create_unipile_sender("linkedin", "fictional-desk", Some("env:UNIPILE_LI"))
        .await["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    fx.connect_sender(&mock, &mock.client(MOCK_LI_KEY), li_sender_id, "acc_li_unc")
        .await;

    // --- Subcase A: Email 504 after write -> uncertain -> reconciled via X-Comet-Correlation-Id ---
    mock.state.lock().unwrap().email_fault = Some(MockFault::Ambiguous504AfterWrite);
    let (plan_a, touches_a) = fx
        .create_approved_plan(&[TouchSpec {
            channel: "email",
            sender_id: mail_sender_id,
            recipient: "robin@example.invalid",
            subject: "Ambiguous 504",
            body: "Fictional 504 body.",
            due_at: DUE,
        }])
        .await;
    let allowlist = fx.allowlist();
    let provider = || {
        UnipileDispatchProvider::loopback_with_env_lookup(
            db.clone(),
            allowlist.clone(),
            mock.env_lookup(),
        )
    };

    run_tick(&db, provider(), at(DUE)).await;
    assert_eq!(
        fx.action_status(touches_a[0]).await.as_deref(),
        Some("dispatching")
    );
    let st_before: String = sqlx::query_scalar(
        "SELECT status FROM unipile_deliveries WHERE workspace_id=$1 AND correlation_id=$2",
    )
    .bind(fx.workspace_id)
    .bind(touch_correlation_id(touches_a[0]))
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(st_before, "uncertain");

    // Worker check reconciles from SENT folder without sending a second POST!
    run_tick(&db, provider(), plus(DUE, 20)).await;
    assert_eq!(
        fx.action_status(touches_a[0]).await.as_deref(),
        Some("simulated")
    );
    let (st_after, reconciled_at, msg_id): (String, Option<DateTime<Utc>>, Option<String>) =
        sqlx::query_as(
            "SELECT status, reconciled_at, provider_message_id FROM unipile_deliveries WHERE workspace_id=$1 AND correlation_id=$2",
        )
        .bind(fx.workspace_id)
        .bind(touch_correlation_id(touches_a[0]))
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(st_after, "sent");
    assert!(reconciled_at.is_some());
    assert!(msg_id.is_some());
    assert_eq!(
        mock.state.lock().unwrap().count("POST", "/api/v1/emails"),
        1
    );
    run_tick(&db, provider(), plus(DUE, 60)).await;
    assert_eq!(fx.plan_status(plan_a).await, "completed");

    // --- Subcase B: LinkedIn client timeout after write -> uncertain -> reconciled via chat messages ---
    fx.next_campaign().await;
    mock.state.lock().unwrap().chat_fault = Some(MockFault::TimeoutAfterWrite { delay_ms: 350 });
    let (_, touches_b) = fx
        .create_approved_plan(&[TouchSpec {
            channel: "linkedin",
            sender_id: li_sender_id,
            recipient: "robin-unc",
            subject: "",
            body: "Fictional LinkedIn timeout body.",
            due_at: plus(DUE, 600).to_rfc3339().as_str(),
        }])
        .await;
    let short_provider = UnipileDispatchProvider::loopback_with_client(
        db.clone(),
        mock.client_with_timeout(MOCK_LI_KEY, Duration::from_millis(80)),
    )
    .unwrap()
    .with_allowlist(allowlist.clone());
    run_tick(&db, short_provider, plus(DUE, 600)).await;
    assert_eq!(
        fx.action_status(touches_b[0]).await.as_deref(),
        Some("dispatching")
    );
    // Wait for mock handler's sleep to complete writing the chat before reconciling.
    tokio::time::sleep(Duration::from_millis(350)).await;
    run_tick(&db, provider(), plus(DUE, 620)).await;
    assert_eq!(
        fx.action_status(touches_b[0]).await.as_deref(),
        Some("simulated")
    );
    assert_eq!(mock.state.lock().unwrap().count("POST", "/api/v1/chats"), 1);

    // --- Subcase C: Ambiguous 500 without write -> stays uncertain -> parks at `unknown`, NEVER resends ---
    fx.next_campaign().await;
    mock.state.lock().unwrap().email_fault = Some(MockFault::Ambiguous500WithoutWrite);
    let t_c = plus(DUE, 1200);
    let (_, touches_c) = fx
        .create_approved_plan(&[TouchSpec {
            channel: "email",
            sender_id: mail_sender_id,
            recipient: "robin@example.invalid",
            subject: "Ambiguous 500",
            body: "Must never blind resend.",
            due_at: &t_c.to_rfc3339(),
        }])
        .await;
    let posts_before_c = mock.state.lock().unwrap().count("POST", "/api/v1/emails");
    let mut now = t_c;
    for _ in 0..20 {
        run_tick(&db, provider(), now).await;
        now += ChronoDuration::seconds(120);
    }
    assert_eq!(
        fx.action_status(touches_c[0]).await.as_deref(),
        Some("unknown")
    );
    assert_eq!(
        mock.state.lock().unwrap().count("POST", "/api/v1/emails"),
        posts_before_c + 1
    );
    let action_c: Uuid =
        sqlx::query_scalar("SELECT id FROM actions WHERE workspace_id=$1 AND touch_id=$2")
            .bind(fx.workspace_id)
            .bind(touches_c[0])
            .fetch_one(&db)
            .await
            .unwrap();
    // Agent asks delivery_check -> reconciles again without sending!
    fx.desk.ask("delivery_check", json!({"id": action_c})).await;
    sqlx::query("UPDATE delivery_jobs SET check_at=$1 WHERE workspace_id=$2 AND action_id=$3")
        .bind(now)
        .bind(fx.workspace_id)
        .bind(action_c)
        .execute(&db)
        .await
        .unwrap();
    run_tick(&db, provider(), now).await;
    assert_eq!(
        fx.action_status(touches_c[0]).await.as_deref(),
        Some("unknown")
    );
    assert_eq!(
        mock.state.lock().unwrap().count("POST", "/api/v1/emails"),
        posts_before_c + 1
    );

    // --- Subcase D: Worker crash leaves stale `in_flight` after provider already persisted email ---
    fx.next_campaign().await;
    let t_d = plus(DUE, 7200);
    let (plan_d, touches_d) = fx
        .create_approved_plan(&[TouchSpec {
            channel: "email",
            sender_id: mail_sender_id,
            recipient: "robin@example.invalid",
            subject: "Crash in flight",
            body: "Fictional stale in-flight body.",
            due_at: &t_d.to_rfc3339(),
        }])
        .await;
    let w1 = Worker::new(db.clone(), provider()).with_clock(t_d);
    let claim = w1
        .claim(fx.workspace_id, plan_d, touches_d[0])
        .await
        .unwrap()
        .unwrap();
    // Simulate: adapter wrote `in_flight`, HTTP succeeded on mock, worker died before tx #2!
    let acc_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM unipile_accounts WHERE workspace_id=$1 AND sender_id=$2",
    )
    .bind(fx.workspace_id)
    .bind(mail_sender_id)
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO unipile_deliveries(
            workspace_id, correlation_id, sender_id, unipile_account_id, provider_account_id,
            action_id, channel, operation, recipient, subject, body_sha256, status, attempt_count,
            updated_at
        ) VALUES($1,$2,$3,$4,'acc_mail_unc',$5,'email','email_send','robin@example.invalid','Crash in flight',$6,'in_flight',1, now())"#,
    )
    .bind(fx.workspace_id)
    .bind(touch_correlation_id(touches_d[0]))
    .bind(mail_sender_id)
    .bind(acc_id)
    .bind(claim.action)
    .bind(sha2::Sha256::digest(b"Fictional stale in-flight body.").to_vec())
    .execute(&db)
    .await
    .unwrap();
    let fresh_lookup = provider()
        .lookup_in(&Lookup {
            workspace_id: fx.workspace_id,
            action_id: claim.action,
            key: touches_d[0],
            sender_id: mail_sender_id,
        })
        .await;
    // Fresh in_flight rows are never prematurely marked uncertain or resent.
    assert_eq!(fresh_lookup, Answer::Unknown);
    let still_in_flight: String = sqlx::query_scalar(
        "SELECT status FROM unipile_deliveries WHERE workspace_id=$1 AND action_id=$2",
    )
    .bind(fx.workspace_id)
    .bind(claim.action)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(still_in_flight, "in_flight");

    // Once stale (>30s), lease expiry marks it uncertain and reconciles against SENT folder.
    sqlx::query(
        "UPDATE unipile_deliveries SET updated_at = now() - interval '120 seconds' WHERE workspace_id=$1 AND action_id=$2",
    )
    .bind(fx.workspace_id)
    .bind(claim.action)
    .execute(&db)
    .await
    .unwrap();
    {
        let mut s = mock.state.lock().unwrap();
        let eid = s.alloc("email");
        let pid = s.alloc("msg");
        let trk = s.alloc("trk");
        let imm = s.alloc("imm");
        s.emails.push(RecordedEmail {
            id: eid,
            provider_id: pid,
            tracking_id: trk,
            provider_immutable_id: imm,
            api_key: MOCK_MAIL_KEY.into(),
            account_id: "acc_mail_unc".into(),
            to_email: "robin@example.invalid".into(),
            subject: "Crash in flight".into(),
            body: "Fictional stale in-flight body.".into(),
            headers: vec![(
                CORRELATION_HEADER.into(),
                touch_correlation_id(touches_d[0]),
            )],
        });
    }
    let posts_before_d = mock.state.lock().unwrap().count("POST", "/api/v1/emails");
    // Lease expires after 60s -> recovery worker marks stale in_flight uncertain and reconciles!
    run_tick(&db, provider(), t_d + ChronoDuration::seconds(65)).await;
    assert_eq!(
        fx.action_status(touches_d[0]).await.as_deref(),
        Some("simulated")
    );
    assert_eq!(
        mock.state.lock().unwrap().count("POST", "/api/v1/emails"),
        posts_before_d
    );
    let rec_status: String = sqlx::query_scalar(
        "SELECT status FROM unipile_deliveries WHERE workspace_id=$1 AND action_id=$2",
    )
    .bind(fx.workspace_id)
    .bind(claim.action)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(rec_status, "sent");
}

#[sqlx::test]
async fn duplicate_retries_concurrent_workers_and_backoff_prevent_double_sends(db: PgPool) {
    let mock = MockUnipileServer::start().await;
    mock.add_email_account("acc_mail_dup", "OK");

    let mut fx = UnipilePlanFixture::new(&db).await;
    let mail_sender_id: Uuid = fx
        .create_unipile_sender("email", "desk@example.invalid", Some("env:UNIPILE_MAIL"))
        .await["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    fx.connect_sender(
        &mock,
        &mock.client(MOCK_MAIL_KEY),
        mail_sender_id,
        "acc_mail_dup",
    )
    .await;

    let allowlist = fx.allowlist();
    let provider = || {
        UnipileDispatchProvider::loopback_with_env_lookup(
            db.clone(),
            allowlist.clone(),
            mock.env_lookup(),
        )
    };

    // --- Subcase A: 6 concurrent workers racing on the same due touch send exactly once ---
    let (_, touches_a) = fx
        .create_approved_plan(&[TouchSpec {
            channel: "email",
            sender_id: mail_sender_id,
            recipient: "robin@example.invalid",
            subject: "Concurrent race",
            body: "Must go out once.",
            due_at: DUE,
        }])
        .await;
    let tasks: Vec<_> = (0..6)
        .map(|_| {
            let db = db.clone();
            let p = provider();
            tokio::spawn(async move { run_tick(&db, p, at(DUE)).await })
        })
        .collect();
    for t in tasks {
        t.await.unwrap();
    }
    assert_eq!(
        fx.action_status(touches_a[0]).await.as_deref(),
        Some("simulated")
    );
    assert_eq!(
        mock.state.lock().unwrap().count("POST", "/api/v1/emails"),
        1
    );

    // Direct duplicate replay returns Delivered with zero extra HTTP calls; tampered payload is refused.
    let action_a: Uuid =
        sqlx::query_scalar("SELECT id FROM actions WHERE workspace_id=$1 AND touch_id=$2")
            .bind(fx.workspace_id)
            .bind(touches_a[0])
            .fetch_one(&db)
            .await
            .unwrap();
    let replay_ans = provider()
        .send(&Message {
            workspace_id: fx.workspace_id,
            action_id: action_a,
            key: touches_a[0],
            sender_id: mail_sender_id,
            channel: "email".into(),
            recipient: "robin@example.invalid".into(),
            subject: "Concurrent race".into(),
            body: "Must go out once.".into(),
        })
        .await;
    assert_eq!(replay_ans, Answer::Delivered);
    let tampered_ans = provider()
        .send(&Message {
            workspace_id: fx.workspace_id,
            action_id: action_a,
            key: touches_a[0],
            sender_id: mail_sender_id,
            channel: "email".into(),
            recipient: "robin@example.invalid".into(),
            subject: "Concurrent race".into(),
            body: "Tampered body!".into(),
        })
        .await;
    assert!(
        matches!(tampered_ans, Answer::Refused(ref r) if r.contains("correlation_id_payload_mismatch")),
        "{tampered_ans:?}"
    );
    assert_eq!(
        mock.state.lock().unwrap().count("POST", "/api/v1/emails"),
        1
    );

    // --- Subcase B: Worker crashes after adapter persisted `sent` before Worker::record ran ---
    fx.next_campaign().await;
    let t_b = plus(DUE, 300);
    let (plan_b, touches_b) = fx
        .create_approved_plan(&[TouchSpec {
            channel: "email",
            sender_id: mail_sender_id,
            recipient: "robin@example.invalid",
            subject: "Crash after sent",
            body: "Sent before worker recorded.",
            due_at: &t_b.to_rfc3339(),
        }])
        .await;
    let w1 = Worker::new(db.clone(), provider()).with_clock(t_b);
    let claim = w1
        .claim(fx.workspace_id, plan_b, touches_b[0])
        .await
        .unwrap()
        .unwrap();
    let ans = provider().send(&claim.message).await;
    assert_eq!(ans, Answer::Delivered);
    // Worker #1 crashes here (never calls record). Action is still `dispatching`.
    assert_eq!(
        fx.action_status(touches_b[0]).await.as_deref(),
        Some("dispatching")
    );
    assert_eq!(
        mock.state.lock().unwrap().count("POST", "/api/v1/emails"),
        2
    );
    // Worker #2 takes over after lease expiry -> lookup sees persisted `sent` -> zero extra POSTs!
    run_tick(&db, provider(), t_b + ChronoDuration::seconds(65)).await;
    assert_eq!(
        fx.action_status(touches_b[0]).await.as_deref(),
        Some("simulated")
    );
    assert_eq!(
        mock.state.lock().unwrap().count("POST", "/api/v1/emails"),
        2
    );

    // --- Subcase C: Stale claim skipped before provider call is cleanly retried once ---
    fx.next_campaign().await;
    let t_c = plus(DUE, 600);
    let (plan_c, touches_c) = fx
        .create_approved_plan(&[TouchSpec {
            channel: "email",
            sender_id: mail_sender_id,
            recipient: "robin@example.invalid",
            subject: "Stale claim",
            body: "Fictional stale claim.",
            due_at: &t_c.to_rfc3339(),
        }])
        .await;
    let w_stale = Worker::new(db.clone(), provider()).with_clock(t_c);
    let mut stale_claim = w_stale
        .claim(fx.workspace_id, plan_c, touches_c[0])
        .await
        .unwrap()
        .unwrap();
    stale_claim.since = tokio::time::Instant::now() - FRESH - Duration::from_secs(1);
    w_stale.attempt(stale_claim).await.unwrap();
    assert_eq!(
        mock.state.lock().unwrap().count("POST", "/api/v1/emails"),
        2
    );
    run_tick(&db, provider(), t_c + ChronoDuration::seconds(65)).await;
    assert_eq!(
        fx.action_status(touches_c[0]).await.as_deref(),
        Some("simulated")
    );
    assert_eq!(
        mock.state.lock().unwrap().count("POST", "/api/v1/emails"),
        3
    );

    // --- Subcase D: Provably pre-dispatch transient 503 retries once and succeeds ---
    fx.next_campaign().await;
    mock.state.lock().unwrap().email_fault = Some(MockFault::PreDispatch503);
    let t_d = plus(DUE, 900);
    let (_, touches_d) = fx
        .create_approved_plan(&[TouchSpec {
            channel: "email",
            sender_id: mail_sender_id,
            recipient: "robin@example.invalid",
            subject: "Transient 503",
            body: "Should retry cleanly once.",
            due_at: &t_d.to_rfc3339(),
        }])
        .await;
    run_tick(&db, provider(), t_d).await;
    assert_eq!(
        fx.action_status(touches_d[0]).await.as_deref(),
        Some("dispatching")
    );
    assert_eq!(
        mock.state.lock().unwrap().count("POST", "/api/v1/emails"),
        4
    );
    // Advance past 1-minute per-sender pacing -> check sees transient_failure -> retries and succeeds!
    run_tick(&db, provider(), t_d + ChronoDuration::seconds(70)).await;
    assert_eq!(
        fx.action_status(touches_d[0]).await.as_deref(),
        Some("simulated")
    );
    assert_eq!(
        mock.state.lock().unwrap().count("POST", "/api/v1/emails"),
        5
    );
    let attempts_d: i32 = sqlx::query_scalar(
        "SELECT attempt_count FROM unipile_deliveries WHERE workspace_id=$1 AND correlation_id=$2",
    )
    .bind(fx.workspace_id)
    .bind(touch_correlation_id(touches_d[0]))
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(attempts_d, 2);

    // --- Subcase E: HTTP 429 blocks early retry until retry_after_at passes, then succeeds ---
    fx.next_campaign().await;
    mock.state.lock().unwrap().email_fault = Some(MockFault::Throttle429 {
        retry_after_secs: 120,
    });
    let t_e = plus(DUE, 1500);
    let (_, touches_e) = fx
        .create_approved_plan(&[TouchSpec {
            channel: "email",
            sender_id: mail_sender_id,
            recipient: "robin@example.invalid",
            subject: "Throttled 429",
            body: "Must respect Retry-After.",
            due_at: &t_e.to_rfc3339(),
        }])
        .await;
    run_tick(&db, provider(), t_e).await;
    assert_eq!(
        fx.action_status(touches_e[0]).await.as_deref(),
        Some("dispatching")
    );
    assert_eq!(
        mock.state.lock().unwrap().count("POST", "/api/v1/emails"),
        6
    );
    // Early check BEFORE retry_after_at makes ZERO extra HTTP calls and does not bump attempts.
    run_tick(&db, provider(), t_e + ChronoDuration::seconds(70)).await;
    assert_eq!(
        fx.action_status(touches_e[0]).await.as_deref(),
        Some("dispatching")
    );
    assert_eq!(
        mock.state.lock().unwrap().count("POST", "/api/v1/emails"),
        6
    );
    // Once retry_after_at elapses, next check retries and succeeds!
    sqlx::query(
        "UPDATE unipile_deliveries SET retry_after_at = now() - interval '1 second' WHERE workspace_id=$1 AND correlation_id=$2",
    )
    .bind(fx.workspace_id)
    .bind(touch_correlation_id(touches_e[0]))
    .execute(&db)
    .await
    .unwrap();
    run_tick(&db, provider(), t_e + ChronoDuration::seconds(130)).await;
    assert_eq!(
        fx.action_status(touches_e[0]).await.as_deref(),
        Some("simulated")
    );
    assert_eq!(
        mock.state.lock().unwrap().count("POST", "/api/v1/emails"),
        7
    );

    // --- Subcase F: Permanent 422 never auto-retries and blocks duplicate send ---
    fx.next_campaign().await;
    mock.state.lock().unwrap().email_fault = Some(MockFault::Permanent422);
    let t_f = plus(DUE, 2100);
    let (_, touches_f) = fx
        .create_approved_plan(&[TouchSpec {
            channel: "email",
            sender_id: mail_sender_id,
            recipient: "robin@example.invalid",
            subject: "Permanent 422",
            body: "Rejected permanently.",
            due_at: &t_f.to_rfc3339(),
        }])
        .await;
    run_tick(&db, provider(), t_f).await;
    assert_eq!(
        fx.action_status(touches_f[0]).await.as_deref(),
        Some("failed")
    );
    assert_eq!(
        mock.state.lock().unwrap().count("POST", "/api/v1/emails"),
        8
    );
    run_tick(&db, provider(), t_f + ChronoDuration::hours(2)).await;
    assert_eq!(
        mock.state.lock().unwrap().count("POST", "/api/v1/emails"),
        8
    );
}

#[sqlx::test]
async fn revoked_and_ineligible_senders_and_invalidated_plans_are_blocked(db: PgPool) {
    let mock = MockUnipileServer::start().await;
    mock.add_email_account("acc_mail_rev", "OK");
    mock.add_linkedin_account_with_identity("acc_li_basic", "basic-li", "OK", &[]);
    mock.add_linkedin_user("robin-rev", "ACoFictionalRev01");

    let mut fx = UnipilePlanFixture::new(&db).await;
    fx.set_linkedin_address("robin-rev").await;

    let allowlist = fx.allowlist();
    let provider = || {
        UnipileDispatchProvider::loopback_with_env_lookup(
            db.clone(),
            allowlist.clone(),
            mock.env_lookup(),
        )
    };

    // 1. Unconnected Unipile sender -> held `sender not connected`, zero HTTP calls.
    let unconnected_id: Uuid = fx
        .create_unipile_sender(
            "email",
            "unconnected@example.invalid",
            Some("env:UNIPILE_MAIL"),
        )
        .await["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let (_, t_unconn) = fx
        .create_approved_plan(&[TouchSpec {
            channel: "email",
            sender_id: unconnected_id,
            recipient: "robin@example.invalid",
            subject: "Unconnected",
            body: "Must hold.",
            due_at: DUE,
        }])
        .await;
    run_tick(&db, provider(), at(DUE)).await;
    assert_eq!(fx.action_status(t_unconn[0]).await, None);
    assert_eq!(
        fx.hold_reason(t_unconn[0]).await.as_deref(),
        Some("sender not connected")
    );
    // Repeated ticks on an unchanged hold do not emit duplicate `delivery.held` events.
    run_tick(&db, provider(), plus(DUE, 30)).await;
    let held_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE workspace_id=$1 AND kind='delivery.held' AND detail->>'touch_id'=$2",
    )
    .bind(fx.workspace_id)
    .bind(t_unconn[0].to_string())
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(held_events, 1);

    // 1b. Unsupported channel (`whatsapp`) on a Unipile sender is held before HTTP and refused directly.
    fx.next_campaign().await;
    let ver = fx.contact["version"].as_i64().unwrap();
    let wa_addr = fx
        .desk
        .own(
            "contact_address_set",
            json!({
                "contact_id": fx.contact["id"],
                "version": ver,
                "channel": "whatsapp",
                "address": "+15550100100"
            }),
        )
        .await;
    fx.contact["version"] = wa_addr["version"].clone();
    let wa_sender_id: Uuid = fx
        .create_unipile_sender("whatsapp", "+15550100999", Some("env:UNIPILE_MAIL"))
        .await["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let (_, t_wa) = fx
        .create_approved_plan(&[TouchSpec {
            channel: "whatsapp",
            sender_id: wa_sender_id,
            recipient: "+15550100100",
            subject: "",
            body: "Must hold unsupported whatsapp.",
            due_at: DUE,
        }])
        .await;
    run_tick(&db, provider(), at(DUE)).await;
    assert_eq!(fx.action_status(t_wa[0]).await, None);
    assert_eq!(
        fx.hold_reason(t_wa[0]).await.as_deref(),
        Some("sender channel unsupported")
    );
    let wa_direct = provider()
        .send(&Message {
            workspace_id: fx.workspace_id,
            action_id: Uuid::new_v4(),
            key: t_wa[0],
            sender_id: wa_sender_id,
            channel: "whatsapp".into(),
            recipient: "+15550100100".into(),
            subject: String::new(),
            body: "Must refuse unsupported whatsapp.".into(),
        })
        .await;
    assert!(
        matches!(wa_direct, Answer::Refused(ref r) if r.contains("whatsapp_outbound_delivery"))
    );

    // 2. Missing credential_ref -> held `sender credential_ref missing`, zero HTTP calls.
    fx.next_campaign().await;
    let nocred_id: Uuid = fx
        .create_unipile_sender("email", "nocred@example.invalid", None)
        .await["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let (_, t_nocred) = fx
        .create_approved_plan(&[TouchSpec {
            channel: "email",
            sender_id: nocred_id,
            recipient: "robin@example.invalid",
            subject: "No cred",
            body: "Must hold.",
            due_at: DUE,
        }])
        .await;
    run_tick(&db, provider(), at(DUE)).await;
    assert_eq!(fx.action_status(t_nocred[0]).await, None);
    assert_eq!(
        fx.hold_reason(t_nocred[0]).await.as_deref(),
        Some("sender credential_ref missing")
    );

    // 3. Connected sender degraded via webhook (`CREDENTIALS`, `RESTRICTED`) -> held, zero HTTP calls.
    fx.next_campaign().await;
    let rev_sender = fx
        .create_unipile_sender("email", "desk@example.invalid", Some("env:UNIPILE_MAIL"))
        .await;
    let rev_sender_id: Uuid = rev_sender["id"].as_str().unwrap().parse().unwrap();
    fx.connect_sender(
        &mock,
        &mock.client(MOCK_MAIL_KEY),
        rev_sender_id,
        "acc_mail_rev",
    )
    .await;
    let (_, t_rev) = fx
        .create_approved_plan(&[TouchSpec {
            channel: "email",
            sender_id: rev_sender_id,
            recipient: "robin@example.invalid",
            subject: "Degraded account",
            body: "Must hold when credentials_required or restricted.",
            due_at: DUE,
        }])
        .await;

    UnipileAccountService::apply_account_status_webhook(
        &db,
        &AccountStatusWebhook {
            account_id: "acc_mail_rev".into(),
            status: "CREDENTIALS".into(),
            account_type: None,
            name: None,
        },
    )
    .await
    .unwrap();
    run_tick(&db, provider(), at(DUE)).await;
    assert_eq!(fx.action_status(t_rev[0]).await, None);
    assert_eq!(
        fx.hold_reason(t_rev[0]).await.as_deref(),
        Some("sender credentials_required")
    );

    UnipileAccountService::apply_account_status_webhook(
        &db,
        &AccountStatusWebhook {
            account_id: "acc_mail_rev".into(),
            status: "RESTRICTED".into(),
            account_type: None,
            name: None,
        },
    )
    .await
    .unwrap();
    run_tick(&db, provider(), at(DUE)).await;
    assert_eq!(
        fx.hold_reason(t_rev[0]).await.as_deref(),
        Some("sender restricted")
    );

    // 4. Owner disconnects/revokes the Unipile account -> invalidates approval & blocks send.
    UnipileAccountService::disconnect_account(
        &db,
        Some(&mock.client(MOCK_MAIL_KEY)),
        fx.workspace_id,
        fx.desk.owner.id,
        rev_sender_id,
        true,
        true,
    )
    .await
    .unwrap();
    run_tick(&db, provider(), at(DUE)).await;
    assert_eq!(fx.action_status(t_rev[0]).await, None);
    assert_eq!(
        fx.hold_reason(t_rev[0]).await.as_deref(),
        Some("approval invalidated")
    );

    // 5. Daily limit = 0 -> held `daily limit`, zero HTTP calls.
    mock.add_email_account_with_mailbox("acc_mail_lim", "limited@example.invalid", "OK");
    fx.next_campaign().await;
    let lim_sender = fx
        .desk
        .own(
            "sender_save",
            json!({
                "name": "Limited Unipile",
                "channel": "email",
                "address": "limited@example.invalid",
                "provider": "unipile",
                "credential_ref": "env:UNIPILE_MAIL",
                "enabled": false,
                "daily_limit": 0
            }),
        )
        .await;
    let lim_sender_id: Uuid = lim_sender["id"].as_str().unwrap().parse().unwrap();
    fx.connect_sender(
        &mock,
        &mock.client(MOCK_MAIL_KEY),
        lim_sender_id,
        "acc_mail_lim",
    )
    .await;
    let (_, t_lim) = fx
        .create_approved_plan(&[TouchSpec {
            channel: "email",
            sender_id: lim_sender_id,
            recipient: "robin@example.invalid",
            subject: "Daily limit 0",
            body: "Must hold.",
            due_at: DUE,
        }])
        .await;
    run_tick(&db, provider(), at(DUE)).await;
    assert_eq!(fx.action_status(t_lim[0]).await, None);
    assert_eq!(
        fx.hold_reason(t_lim[0]).await.as_deref(),
        Some("daily limit")
    );

    // 6. Contact email changed after approval -> held `approval invalidated`, zero HTTP calls.
    mock.add_email_account_with_mailbox("acc_mail_guard", "guard@example.invalid", "OK");
    fx.next_campaign().await;
    let guard_sender_id: Uuid = fx
        .create_unipile_sender("email", "guard@example.invalid", Some("env:UNIPILE_MAIL"))
        .await["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    fx.connect_sender(
        &mock,
        &mock.client(MOCK_MAIL_KEY),
        guard_sender_id,
        "acc_mail_guard",
    )
    .await;
    let (_, t_changed) = fx
        .create_approved_plan(&[TouchSpec {
            channel: "email",
            sender_id: guard_sender_id,
            recipient: "robin@example.invalid",
            subject: "Recipient changed",
            body: "Must hold.",
            due_at: DUE,
        }])
        .await;
    let updated_contact = fx
        .desk
        .own(
            "contact_update",
            json!({
                "id": fx.contact["id"],
                "version": fx.contact["version"],
                "email": "robin-new@example.invalid"
            }),
        )
        .await;
    fx.contact = updated_contact;
    run_tick(&db, provider(), at(DUE)).await;
    assert_eq!(fx.action_status(t_changed[0]).await, None);
    assert_eq!(
        fx.hold_reason(t_changed[0]).await.as_deref(),
        Some("approval invalidated")
    );

    // 7. Non-InMail LinkedIn account attempting InMail (non-empty subject) -> refused locally, 0 POSTs.
    fx.next_campaign().await;
    let li_basic_id: Uuid = fx
        .create_unipile_sender("linkedin", "basic-li", Some("env:UNIPILE_LI"))
        .await["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    fx.connect_sender(
        &mock,
        &mock.client(MOCK_LI_KEY),
        li_basic_id,
        "acc_li_basic",
    )
    .await;
    let (_, t_inmail) = fx
        .create_approved_plan(&[TouchSpec {
            channel: "linkedin",
            sender_id: li_basic_id,
            recipient: "robin-rev",
            subject: "Requires Premium",
            body: "Must be refused locally.",
            due_at: DUE,
        }])
        .await;
    run_tick(&db, provider(), at(DUE)).await;
    assert_eq!(
        fx.action_status(t_inmail[0]).await.as_deref(),
        Some("failed")
    );
    assert_eq!(mock.state.lock().unwrap().total_send_posts(), 0);

    // 8. Mid-flight revocation (provider returns 401 disconnected_account) fails action, marks
    //    unipile_accounts `credentials_required`, and holds the next touch with zero HTTP calls.
    fx.next_campaign().await;
    mock.state.lock().unwrap().email_fault = Some(MockFault::Disconnected401);
    let (_, t_mid) = fx
        .create_approved_plan(&[TouchSpec {
            channel: "email",
            sender_id: guard_sender_id,
            recipient: "robin-new@example.invalid",
            subject: "Mid-flight revoke",
            body: "Provider rejects 401.",
            due_at: DUE,
        }])
        .await;
    run_tick(&db, provider(), at(DUE)).await;
    assert_eq!(fx.action_status(t_mid[0]).await.as_deref(), Some("failed"));
    let acc_status: String = sqlx::query_scalar(
        "SELECT status FROM unipile_accounts WHERE workspace_id=$1 AND sender_id=$2",
    )
    .bind(fx.workspace_id)
    .bind(guard_sender_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(acc_status, "credentials_required");
    assert_eq!(
        mock.state.lock().unwrap().count("POST", "/api/v1/emails"),
        1
    );

    // A second plan on the now-revoked sender is held before any HTTP call!
    fx.next_campaign().await;
    let (_, t_after_revoke) = fx
        .create_approved_plan(&[TouchSpec {
            channel: "email",
            sender_id: guard_sender_id,
            recipient: "robin-new@example.invalid",
            subject: "After revoke",
            body: "Must hold before HTTP.",
            due_at: plus(DUE, 120).to_rfc3339().as_str(),
        }])
        .await;
    run_tick(&db, provider(), plus(DUE, 120)).await;
    assert_eq!(fx.action_status(t_after_revoke[0]).await, None);
    assert_eq!(
        fx.hold_reason(t_after_revoke[0]).await.as_deref(),
        Some("sender credentials_required")
    );
    assert_eq!(
        mock.state.lock().unwrap().count("POST", "/api/v1/emails"),
        1
    );

    // 9. Production `delivery_resolve(outcome="retry")` on a failed Unipile action stays refused!
    let failed_action: Uuid =
        sqlx::query_scalar("SELECT id FROM actions WHERE workspace_id=$1 AND touch_id=$2")
            .bind(fx.workspace_id)
            .bind(t_mid[0])
            .fetch_one(&db)
            .await
            .unwrap();
    let retry_err = fx
        .desk
        .refused(
            &fx.desk.owner,
            "delivery_resolve",
            json!({"id": failed_action, "outcome": "retry"}),
        )
        .await;
    assert!(
        retry_err.contains("cannot be sent again"),
        "unexpected error: {retry_err}"
    );

    // 10. Reconnect-and-retry after mid-flight disconnect: retrying BEFORE reconnect makes zero HTTP calls;
    //     after owner reconnects the account (`status = 'ok'`), retry succeeds once with same correlation_id.
    sqlx::query("UPDATE actions SET status='dispatching' WHERE workspace_id=$1 AND id=$2")
        .bind(fx.workspace_id)
        .bind(failed_action)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE delivery_jobs SET lease_id=NULL, checks=0, resend=true, retry_at=$3, check_at=$3 WHERE workspace_id=$1 AND action_id=$2",
    )
    .bind(fx.workspace_id)
    .bind(failed_action)
    .bind(plus(DUE, 240))
    .execute(&db)
    .await
    .unwrap();
    // Still disconnected -> blocked with zero extra HTTP calls!
    run_tick(&db, provider(), plus(DUE, 240)).await;
    assert_eq!(
        mock.state.lock().unwrap().count("POST", "/api/v1/emails"),
        1
    );

    // Owner reconnects the account via signed Hosted Auth callback -> account returns to `ok`.
    mock.add_email_account_with_mailbox("acc_mail_guard", "guard@example.invalid", "OK");
    let mail_client = mock.client(MOCK_MAIL_KEY);
    UnipileAccountService::start_reconnect(
        &db,
        &mail_client,
        fx.workspace_id,
        fx.desk.owner.id,
        guard_sender_id,
        ReconnectStartOptions::default(),
    )
    .await
    .unwrap();
    let reconn_token = mock.last_hosted_link_state_token();
    let (reconn_body, reconn_sig, reconn_now) =
        MockUnipileServer::signed_notify_envelope("RECONNECTED", "acc_mail_guard", &reconn_token);
    UnipileAccountService::handle_signed_hosted_auth_notify(
        &db,
        &mail_client,
        Some(fx.workspace_id),
        Some(guard_sender_id),
        Some(fx.desk.owner.id),
        Some("acc_mail_guard"),
        &reconn_sig,
        &reconn_body,
        reconn_now,
        300,
    )
    .await
    .unwrap();
    // Now retry runs cleanly and delivers once on the reconnected account!
    run_tick(&db, provider(), plus(DUE, 360)).await;
    assert_eq!(
        fx.action_status(t_mid[0]).await.as_deref(),
        Some("simulated")
    );
    assert_eq!(
        mock.state.lock().unwrap().count("POST", "/api/v1/emails"),
        2
    );
    let (final_uni_status, final_uni_attempts): (String, i32) = sqlx::query_as(
        "SELECT status, attempt_count FROM unipile_deliveries WHERE workspace_id=$1 AND action_id=$2",
    )
    .bind(fx.workspace_id)
    .bind(failed_action)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!((final_uni_status.as_str(), final_uni_attempts), ("sent", 2));

    // 11. Author disabled / contact suppressed / audience removed / sender address changed / approval withdrawn
    //     all stop or hold Unipile touches with zero HTTP calls.
    for case in [
        "author_disabled",
        "sender_address_changed",
        "approval_withdrawn",
        "audience_removed",
        "contact_suppressed",
    ] {
        // Restore contact & author state for each check in a fresh workspace.
        let sub = UnipilePlanFixture::new(&db).await;
        let acc_name = format!("acc_guard_{case}");
        mock.add_email_account_with_mailbox(&acc_name, "sub@example.invalid", "OK");
        let s_val = sub
            .create_unipile_sender("email", "sub@example.invalid", Some("env:UNIPILE_MAIL"))
            .await;
        let s_id: Uuid = s_val["id"].as_str().unwrap().parse().unwrap();
        sub.connect_sender(&mock, &mock.client(MOCK_MAIL_KEY), s_id, &acc_name)
            .await;
        let (p_id, t_ids) = sub
            .create_approved_plan(&[TouchSpec {
                channel: "email",
                sender_id: s_id,
                recipient: "robin@example.invalid",
                subject: "Guard check",
                body: "Must not send.",
                due_at: DUE,
            }])
            .await;
        match case {
            "author_disabled" => {
                sub.desk
                    .own(
                        "agent_set",
                        json!({"id": sub.desk.agent.id, "enabled": false, "can_write": true, "send_mode": "review"}),
                    )
                    .await;
            }
            "sender_address_changed" => {
                sub.desk
                    .own(
                        "sender_save",
                        json!({"id": s_val["id"], "version": s_val["version"], "address": "changed@example.invalid"}),
                    )
                    .await;
            }
            "approval_withdrawn" => {
                sqlx::query(
                    "INSERT INTO plan_decisions(workspace_id,plan_id,plan_version,actor_id,approved) VALUES($1,$2,1,$3,false)",
                )
                .bind(sub.workspace_id)
                .bind(p_id)
                .bind(sub.desk.owner.id)
                .execute(&db)
                .await
                .unwrap();
            }
            "audience_removed" => {
                sub.desk
                    .own(
                        "audience_save",
                        json!({"id": sub.audience["id"], "version": sub.audience["version"], "contact_ids": []}),
                    )
                    .await;
            }
            "contact_suppressed" => {
                sub.desk
                    .own(
                        "contact_update",
                        json!({"id": sub.contact["id"], "version": sub.contact["version"], "suppressed": true}),
                    )
                    .await;
            }
            _ => unreachable!(),
        }
        let posts_before = mock.state.lock().unwrap().count("POST", "/api/v1/emails");
        let sub_provider = UnipileDispatchProvider::loopback_with_env_lookup(
            db.clone(),
            sub.allowlist(),
            mock.env_lookup(),
        );
        run_tick(&db, sub_provider, at(DUE)).await;
        assert_eq!(sub.action_status(t_ids[0]).await, None, "{case}");
        assert_eq!(
            mock.state.lock().unwrap().count("POST", "/api/v1/emails"),
            posts_before,
            "{case}"
        );
    }

    // 12. Cross-workspace lookup isolation: foreign workspace never sees Workspace A's delivery.
    let other_ws = Desk::new(&db).await;
    let foreign_lookup = provider()
        .lookup_in(&Lookup {
            workspace_id: other_ws.owner.workspace_id,
            action_id: failed_action,
            key: t_mid[0],
            sender_id: guard_sender_id,
        })
        .await;
    assert_eq!(foreign_lookup, Answer::NotReceived);
    // Bare `lookup(key)` without workspace context never leaks cross-tenant state.
    assert_eq!(provider().lookup(t_mid[0]).await, Answer::Unknown);
}
