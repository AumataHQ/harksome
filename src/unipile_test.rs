//! Simulated Unipile HTTP provider and contract tests for integration.
//! Every external call targets a disposable loopback mock server (`127.0.0.1`) with fictional data.

use super::*;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use hmac::{Hmac, Mac};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MOCK_API_KEY: &str = "fictional-unipile-test-key";
const MOCK_WEBHOOK_SECRET: &str = "fictional-webhook-signing-secret";

#[derive(Clone, Debug)]
enum SendFault {
    None,
    Throttle429 { retry_after_secs: u64 },
    DisconnectedAccount,
    AccountRestricted,
    PreDispatch503,
    Ambiguous504AfterWrite,
    TimeoutAfterWrite { delay_ms: u64 },
    Ambiguous500WithoutWrite,
    Malformed2xx,
    Permanent422 { error_type: String },
    Redirect302,
}

#[derive(Clone, Debug)]
struct MockEmail {
    id: String,
    provider_id: String,
    tracking_id: String,
    provider_immutable_id: String,
    account_id: String,
    to_email: String,
    subject: String,
    body: String,
    headers: Vec<(String, String)>,
}

#[derive(Clone, Debug)]
struct MockChatMessage {
    id: String,
    text: String,
    is_sender: bool,
    timestamp: DateTime<Utc>,
}

#[derive(Clone, Debug)]
struct MockChat {
    id: String,
    account_id: String,
    attendee_provider_id: String,
    messages: Vec<MockChatMessage>,
}

#[derive(Default)]
struct MockState {
    accounts: HashMap<String, Value>,
    users: HashMap<String, String>,
    emails: Vec<MockEmail>,
    chats: Vec<MockChat>,
    requests: Vec<(String, String, Value)>,
    email_fault: Option<SendFault>,
    chat_fault: Option<SendFault>,
    user_lookup_fault_once: bool,
    hosted_link_fail_once: bool,
    next_id: u64,
}

impl MockState {
    fn alloc(&mut self, prefix: &str) -> String {
        self.next_id += 1;
        format!("{prefix}_{}", self.next_id)
    }

    fn count_requests(&self, method: &str, path_prefix: &str) -> usize {
        self.requests
            .iter()
            .filter(|(m, p, _)| m == method && p.starts_with(path_prefix))
            .count()
    }
}

struct MockUnipile {
    base_url: String,
    state: Arc<Mutex<MockState>>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for MockUnipile {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl MockUnipile {
    async fn start() -> Self {
        let state = Arc::new(Mutex::new(MockState::default()));
        let app = Router::new()
            .route("/api/v1/hosted/accounts/link", post(mock_hosted_link))
            .route("/api/v1/accounts", get(mock_list_accounts))
            .route("/api/v1/accounts/{id}", get(mock_get_account))
            .route("/api/v1/accounts/{id}", delete(mock_delete_account))
            .route(
                "/api/v1/emails",
                post(mock_send_email).get(mock_list_emails),
            )
            .route("/api/v1/users/{identifier}", get(mock_get_user))
            .route("/api/v1/chats", post(mock_start_chat).get(mock_list_chats))
            .route(
                "/api/v1/chats/{chat_id}/messages",
                post(mock_send_chat_message).get(mock_list_chat_messages),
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
            MOCK_API_KEY,
            Some(MOCK_WEBHOOK_SECRET.to_owned()),
        )
        .unwrap();
        UnipileClient::new(cfg).unwrap()
    }

    fn client_with_timeout(&self, request_timeout: Duration) -> UnipileClient {
        let cfg = UnipileConfig::loopback_for_testing(
            &self.base_url,
            MOCK_API_KEY,
            Some(MOCK_WEBHOOK_SECRET.to_owned()),
        )
        .unwrap()
        .with_timeouts(Duration::from_secs(2), request_timeout);
        UnipileClient::new(cfg).unwrap()
    }

    fn add_email_account(&self, id: &str, status: &str) {
        self.add_email_account_with_mailbox(id, "desk@example.invalid", status);
    }

    fn add_email_account_with_mailbox(&self, id: &str, mailbox: &str, status: &str) {
        let mut s = self.state.lock().unwrap();
        s.accounts.insert(
            id.to_owned(),
            json!({
                "object": "Account",
                "id": id,
                "type": "GOOGLE_OAUTH",
                "name": mailbox,
                "sources": [{"id": format!("{id}_mail"), "status": status}],
                "connection_params": {"mail": {"id": format!("{id}_mb"), "username": mailbox}}
            }),
        );
    }

    fn add_linkedin_account(&self, id: &str, status: &str, premium_features: &[&str]) {
        self.add_linkedin_account_with_identity(
            id,
            &format!("ACo{id}"),
            "fictional-desk",
            status,
            premium_features,
        );
    }

    fn add_linkedin_account_with_identity(
        &self,
        id: &str,
        provider_id: &str,
        public_identifier: &str,
        status: &str,
        premium_features: &[&str],
    ) {
        let mut s = self.state.lock().unwrap();
        s.accounts.insert(
            id.to_owned(),
            json!({
                "object": "Account",
                "id": id,
                "type": "LINKEDIN",
                "name": "Fictional Sender",
                "sources": [{"id": format!("{id}_li"), "status": status}],
                "connection_params": {
                    "im": {
                        "id": provider_id,
                        "publicIdentifier": public_identifier,
                        "premiumFeatures": premium_features
                    }
                }
            }),
        );
    }

    fn last_hosted_link_state_token(&self) -> String {
        let s = self.state.lock().unwrap();
        s.requests
            .iter()
            .rev()
            .find(|(m, p, _)| m == "POST" && p == "/api/v1/hosted/accounts/link")
            .and_then(|(_, _, body)| body["name"].as_str())
            .expect("expected a POST /api/v1/hosted/accounts/link request")
            .to_owned()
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
        let sig = sign_webhook(MOCK_WEBHOOK_SECRET, now.timestamp(), &body);
        (body, sig, now)
    }

    fn get_account_call_count(&self) -> usize {
        self.state
            .lock()
            .unwrap()
            .count_requests("GET", "/api/v1/accounts/")
    }

    fn add_linkedin_user(&self, public_slug: &str, provider_id: &str) {
        self.state
            .lock()
            .unwrap()
            .users
            .insert(public_slug.to_owned(), provider_id.to_owned());
    }

    fn send_call_count(&self) -> usize {
        let s = self.state.lock().unwrap();
        s.count_requests("POST", "/api/v1/emails") + s.count_requests("POST", "/api/v1/chats")
    }
}

fn check_mock_api_key(headers: &HeaderMap) -> Option<Response> {
    let ok = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|k| k == MOCK_API_KEY);
    if ok {
        None
    } else {
        Some(
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({
                    "object": "Error",
                    "status": 401,
                    "type": "errors/invalid_api_key",
                    "title": "Unauthorized",
                    "detail": "Missing or invalid X-API-KEY"
                })),
            )
                .into_response(),
        )
    }
}

fn read_multipart_fields(headers: &HeaderMap, body: &Bytes) -> BTreeMap<String, String> {
    let mut fields = BTreeMap::new();
    let Some(ct) = headers.get("content-type").and_then(|v| v.to_str().ok()) else {
        return fields;
    };
    let Some(boundary) = ct
        .split(';')
        .find_map(|part| part.trim().strip_prefix("boundary="))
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

async fn apply_fault(fault: SendFault) -> Option<Response> {
    match fault {
        SendFault::None => None,
        SendFault::Throttle429 { retry_after_secs } => {
            let mut resp = (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({
                    "object": "Error",
                    "status": 429,
                    "type": "errors/too_many_requests",
                    "title": "Too Many Requests",
                    "detail": "Pre-emptive rate limit reached",
                    "req_id": "req_429_sim"
                })),
            )
                .into_response();
            let h = resp.headers_mut();
            h.insert("retry-after", retry_after_secs.to_string().parse().unwrap());
            h.insert("x-ratelimit-limit", "10".parse().unwrap());
            h.insert("x-ratelimit-remaining", "0".parse().unwrap());
            Some(resp)
        }
        SendFault::DisconnectedAccount => Some(
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({
                    "object": "Error",
                    "status": 401,
                    "type": "errors/disconnected_account",
                    "title": "Disconnected account",
                    "detail": "Provider session expired",
                    "req_id": "req_disc_sim"
                })),
            )
                .into_response(),
        ),
        SendFault::AccountRestricted => Some(
            (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "object": "Error",
                    "status": 403,
                    "type": "errors/account_restricted",
                    "title": "Account restricted",
                    "detail": "Provider flagged account for security verification",
                    "req_id": "req_rest_sim"
                })),
            )
                .into_response(),
        ),
        SendFault::PreDispatch503 => {
            let mut resp = (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "object": "Error",
                    "status": 503,
                    "type": "api/service_unavailable",
                    "title": "Service Unavailable",
                    "detail": "Temporary gateway overload before provider dispatch",
                    "req_id": "req_503_sim"
                })),
            )
                .into_response();
            resp.headers_mut()
                .insert("retry-after", "5".parse().unwrap());
            Some(resp)
        }
        SendFault::Ambiguous504AfterWrite => Some(
            (
                StatusCode::GATEWAY_TIMEOUT,
                Json(json!({
                    "object": "Error",
                    "status": 504,
                    "type": "provider/gateway_timeout",
                    "title": "Gateway Timeout",
                    "detail": "Upstream provider timed out after receiving request",
                    "req_id": "req_504_sim"
                })),
            )
                .into_response(),
        ),
        SendFault::TimeoutAfterWrite { delay_ms } => {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            Some((StatusCode::OK, Json(json!({"provider_id": "late"}))).into_response())
        }
        SendFault::Ambiguous500WithoutWrite => Some(
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "object": "Error",
                    "status": 500,
                    "type": "provider/internal_error",
                    "title": "Internal Error",
                    "detail": "Uncertain upstream failure",
                    "req_id": "req_500_sim"
                })),
            )
                .into_response(),
        ),
        SendFault::Malformed2xx => Some((StatusCode::CREATED, Json(json!({}))).into_response()),
        SendFault::Permanent422 { error_type } => Some(
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({
                    "object": "Error",
                    "status": 422,
                    "type": error_type,
                    "title": "Unprocessable Entity",
                    "detail": "Provider rejected recipient or limit",
                    "req_id": "req_422_sim"
                })),
            )
                .into_response(),
        ),
        SendFault::Redirect302 => {
            let mut resp = StatusCode::FOUND.into_response();
            resp.headers_mut().insert(
                "location",
                "https://evil.example.invalid/steal".parse().unwrap(),
            );
            Some(resp)
        }
    }
}

async fn mock_hosted_link(
    State(state): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Some(r) = check_mock_api_key(&headers) {
        return r;
    }
    let mut s = state.lock().unwrap();
    s.requests.push((
        "POST".into(),
        "/api/v1/hosted/accounts/link".into(),
        body.clone(),
    ));
    if s.hosted_link_fail_once {
        s.hosted_link_fail_once = false;
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"type": "api/service_unavailable", "detail": "Temporary outage"})),
        )
            .into_response();
    }
    let flow = body["type"].as_str().unwrap_or("");
    if flow == "reconnect" {
        if body.get("providers").is_some() || body["reconnect_account"].as_str().is_none() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"type": "errors/invalid_parameters", "detail": "reconnect requires reconnect_account and forbids providers"})),
            )
                .into_response();
        }
    } else if flow == "create" {
        if body.get("reconnect_account").is_some() || body["providers"].as_array().is_none() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"type": "errors/invalid_parameters", "detail": "create requires providers and forbids reconnect_account"})),
            )
                .into_response();
        }
    } else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"type": "errors/invalid_parameters", "detail": "invalid type"})),
        )
            .into_response();
    }
    let token = s.alloc("hosted");
    (
        StatusCode::CREATED,
        Json(json!({
            "object": "HostedAuthURL",
            "url": format!("https://account.unipile.example.invalid/wizard/{token}")
        })),
    )
        .into_response()
}

async fn mock_list_accounts(
    State(state): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
) -> Response {
    if let Some(r) = check_mock_api_key(&headers) {
        return r;
    }
    let mut s = state.lock().unwrap();
    s.requests
        .push(("GET".into(), "/api/v1/accounts".into(), Value::Null));
    let items: Vec<Value> = s.accounts.values().cloned().collect();
    (StatusCode::OK, Json(json!({"items": items}))).into_response()
}

async fn mock_get_account(
    State(state): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Some(r) = check_mock_api_key(&headers) {
        return r;
    }
    let mut s = state.lock().unwrap();
    s.requests
        .push(("GET".into(), format!("/api/v1/accounts/{id}"), Value::Null));
    match s.accounts.get(&id).cloned() {
        Some(acc) => (StatusCode::OK, Json(acc)).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"type": "errors/not_found", "detail": "Account not found"})),
        )
            .into_response(),
    }
}

async fn mock_delete_account(
    State(state): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Some(r) = check_mock_api_key(&headers) {
        return r;
    }
    let mut s = state.lock().unwrap();
    s.requests.push((
        "DELETE".into(),
        format!("/api/v1/accounts/{id}"),
        json!(query),
    ));
    if s.accounts.remove(&id).is_some() {
        (StatusCode::OK, Json(json!({"object": "AccountDeleted"}))).into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(json!({"type": "errors/not_found", "detail": "Account already deleted"})),
        )
            .into_response()
    }
}

async fn mock_send_email(
    State(state): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(r) = check_mock_api_key(&headers) {
        return r;
    }
    let fields = read_multipart_fields(&headers, &body);
    let fault = {
        let mut s = state.lock().unwrap();
        s.requests
            .push(("POST".into(), "/api/v1/emails".into(), json!(fields)));
        s.email_fault.take().unwrap_or(SendFault::None)
    };

    let should_persist_write = matches!(
        fault,
        SendFault::None | SendFault::Ambiguous504AfterWrite | SendFault::TimeoutAfterWrite { .. }
    );
    let created = if should_persist_write {
        let to_arr: Vec<Value> = fields
            .get("to")
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_default();
        let to_email = to_arr
            .first()
            .and_then(|x| x["identifier"].as_str())
            .unwrap_or("")
            .to_owned();
        let custom_headers: Vec<(String, String)> = fields
            .get("custom_headers")
            .and_then(|raw| serde_json::from_str::<Vec<Value>>(raw).ok())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|h| {
                Some((
                    h["name"].as_str()?.to_owned(),
                    h["value"].as_str()?.to_owned(),
                ))
            })
            .collect();
        let mut s = state.lock().unwrap();
        let email = MockEmail {
            id: s.alloc("eml"),
            provider_id: s.alloc("prov_msg"),
            tracking_id: s.alloc("trk"),
            provider_immutable_id: s.alloc("imm"),
            account_id: fields.get("account_id").cloned().unwrap_or_default(),
            to_email,
            subject: fields.get("subject").cloned().unwrap_or_default(),
            body: fields.get("body").cloned().unwrap_or_default(),
            headers: custom_headers,
        };
        s.emails.push(email.clone());
        Some(email)
    } else {
        None
    };

    if let Some(resp) = apply_fault(fault).await {
        return resp;
    }
    let email = created.unwrap();
    (
        StatusCode::CREATED,
        Json(json!({
            "object": "EmailSent",
            "id": email.id,
            "provider_id": email.provider_id,
            "tracking_id": email.tracking_id,
            "provider_immutable_id": email.provider_immutable_id
        })),
    )
        .into_response()
}

async fn mock_list_emails(
    State(state): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Some(r) = check_mock_api_key(&headers) {
        return r;
    }
    let mut s = state.lock().unwrap();
    s.requests
        .push(("GET".into(), "/api/v1/emails".into(), json!(query)));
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
                "subject": e.subject,
                "body": e.body,
                "to_attendees": [{"identifier": e.to_email}],
                "headers": e.headers.iter().map(|(n, v)| json!({"name": n, "value": v})).collect::<Vec<_>>()
            })
        })
        .collect();
    (StatusCode::OK, Json(json!({"items": items}))).into_response()
}

async fn mock_get_user(
    State(state): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Path(identifier): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Some(r) = check_mock_api_key(&headers) {
        return r;
    }
    let mut s = state.lock().unwrap();
    s.requests.push((
        "GET".into(),
        format!("/api/v1/users/{identifier}"),
        json!(query),
    ));
    if s.user_lookup_fault_once {
        s.user_lookup_fault_once = false;
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({"type": "provider/bad_gateway", "detail": "Temporary lookup error"})),
        )
            .into_response();
    }
    match s.users.get(&identifier).cloned() {
        Some(pid) => (
            StatusCode::OK,
            Json(json!({"provider_id": pid, "public_identifier": identifier})),
        )
            .into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"type": "errors/user_not_found", "detail": "LinkedIn profile not found"})),
        )
            .into_response(),
    }
}

async fn mock_start_chat(
    State(state): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(r) = check_mock_api_key(&headers) {
        return r;
    }
    let fields = read_multipart_fields(&headers, &body);
    let fault = {
        let mut s = state.lock().unwrap();
        s.requests
            .push(("POST".into(), "/api/v1/chats".into(), json!(fields)));
        s.chat_fault.take().unwrap_or(SendFault::None)
    };

    let should_persist_write = matches!(
        fault,
        SendFault::None | SendFault::Ambiguous504AfterWrite | SendFault::TimeoutAfterWrite { .. }
    );
    let created = if should_persist_write {
        let mut s = state.lock().unwrap();
        let chat_id = s.alloc("chat");
        let msg_id = s.alloc("li_msg");
        let msg = MockChatMessage {
            id: msg_id.clone(),
            text: fields.get("text").cloned().unwrap_or_default(),
            is_sender: true,
            timestamp: Utc::now(),
        };
        s.chats.push(MockChat {
            id: chat_id.clone(),
            account_id: fields.get("account_id").cloned().unwrap_or_default(),
            attendee_provider_id: fields.get("attendees_ids").cloned().unwrap_or_default(),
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
        Json(json!({
            "object": "ChatStarted",
            "chat_id": chat_id,
            "message_id": msg_id
        })),
    )
        .into_response()
}

async fn mock_send_chat_message(
    State(state): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Path(chat_id): Path<String>,
    body: Bytes,
) -> Response {
    if let Some(r) = check_mock_api_key(&headers) {
        return r;
    }
    let fields = read_multipart_fields(&headers, &body);
    let fault = {
        let mut s = state.lock().unwrap();
        s.requests.push((
            "POST".into(),
            format!("/api/v1/chats/{chat_id}/messages"),
            json!(fields),
        ));
        s.chat_fault.take().unwrap_or(SendFault::None)
    };
    let should_persist_write = matches!(
        fault,
        SendFault::None | SendFault::Ambiguous504AfterWrite | SendFault::TimeoutAfterWrite { .. }
    );
    let msg_id = if should_persist_write {
        let mut s = state.lock().unwrap();
        let msg_id = s.alloc("li_msg");
        let msg = MockChatMessage {
            id: msg_id.clone(),
            text: fields.get("text").cloned().unwrap_or_default(),
            is_sender: true,
            timestamp: Utc::now(),
        };
        if let Some(chat) = s.chats.iter_mut().find(|c| c.id == chat_id) {
            chat.messages.push(msg);
        } else {
            s.chats.push(MockChat {
                id: chat_id.clone(),
                account_id: fields.get("account_id").cloned().unwrap_or_default(),
                attendee_provider_id: String::new(),
                messages: vec![msg],
            });
        }
        Some(msg_id)
    } else {
        None
    };

    if let Some(resp) = apply_fault(fault).await {
        return resp;
    }
    (
        StatusCode::CREATED,
        Json(json!({"object": "MessageSent", "message_id": msg_id.unwrap()})),
    )
        .into_response()
}

async fn mock_list_chats(
    State(state): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Some(r) = check_mock_api_key(&headers) {
        return r;
    }
    let mut s = state.lock().unwrap();
    s.requests
        .push(("GET".into(), "/api/v1/chats".into(), json!(query)));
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

async fn mock_list_chat_messages(
    State(state): State<Arc<Mutex<MockState>>>,
    headers: HeaderMap,
    Path(chat_id): Path<String>,
) -> Response {
    if let Some(r) = check_mock_api_key(&headers) {
        return r;
    }
    let mut s = state.lock().unwrap();
    s.requests.push((
        "GET".into(),
        format!("/api/v1/chats/{chat_id}/messages"),
        Value::Null,
    ));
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

struct TestWorkspace {
    db: PgPool,
    workspace_id: Uuid,
    owner: Actor,
    agent: Actor,
}

impl TestWorkspace {
    async fn new(db: &PgPool) -> Self {
        let workspace_id: Uuid = sqlx::query_scalar(
            "INSERT INTO workspaces(name) VALUES('Fictional Unipile') RETURNING id",
        )
        .fetch_one(db)
        .await
        .unwrap();
        let owner = make_actor(db, workspace_id, "Owner", true).await;
        let agent = make_actor(db, workspace_id, "Planner", false).await;
        Self {
            db: db.clone(),
            workspace_id,
            owner,
            agent,
        }
    }

    async fn create_unipile_sender(
        &self,
        channel: &str,
        address: &str,
        cred_ref: Option<&str>,
    ) -> Uuid {
        let mut args = json!({
            "name": format!("Unipile {channel}"),
            "channel": channel,
            "address": address,
            "provider": "unipile",
            "enabled": false
        });
        if let Some(c) = cred_ref {
            args["credential_ref"] = json!(c);
        }
        let key = Uuid::new_v4().to_string();
        let row = crate::crm::run(&self.db, &self.owner, "sender_save", args, Some(&key))
            .await
            .unwrap();
        row["id"].as_str().unwrap().parse().unwrap()
    }

    async fn connect_sender(
        &self,
        mock: &MockUnipile,
        client: &UnipileClient,
        sender_id: Uuid,
        provider_account_id: &str,
    ) -> UnipileAccountRecord {
        UnipileAccountService::start_connect(
            &self.db,
            client,
            self.workspace_id,
            self.owner.id,
            sender_id,
            ConnectStartOptions::default(),
        )
        .await
        .unwrap();
        let state_token = mock.last_hosted_link_state_token();
        let (body, sig, now) = MockUnipile::signed_notify_envelope(
            "CREATION_SUCCESS",
            provider_account_id,
            &state_token,
        );
        UnipileAccountService::handle_signed_hosted_auth_notify(
            &self.db,
            client,
            Some(self.workspace_id),
            Some(sender_id),
            Some(self.owner.id),
            Some(provider_account_id),
            &sig,
            &body,
            now,
            300,
        )
        .await
        .unwrap()
    }
}

async fn make_actor(db: &PgPool, workspace_id: Uuid, name: &str, human: bool) -> Actor {
    sqlx::query_as(
        "INSERT INTO actors(workspace_id,name,key_hash,human,can_write,send_mode) VALUES($1,$2,$3,$4,true,$5) RETURNING id,workspace_id,name,human,can_write,can_publish,send_mode",
    )
    .bind(workspace_id)
    .bind(name)
    .bind(Uuid::new_v4().as_bytes().to_vec())
    .bind(human)
    .bind(if human { "deny" } else { "review" })
    .fetch_one(db)
    .await
    .unwrap()
}

fn sign_webhook(secret: &str, timestamp: i64, raw_body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(raw_body);
    let sig = hex::encode(mac.finalize().into_bytes());
    format!("t={timestamp},v0={sig}")
}

#[test]
fn config_redacts_secrets_and_enforces_dsn_policies() {
    let ws = Uuid::new_v4();
    let allowlist = WorkspaceCredentialAllowlist::from_json(
        &json!({ws.to_string(): ["env:UNIPILE_MAIN"]}).to_string(),
    )
    .unwrap();
    let mut env_map = HashMap::new();
    env_map.insert(
        "UNIPILE_MAIN_API_KEY".to_owned(),
        "super_secret_fictional_key".to_owned(),
    );
    env_map.insert(
        "UNIPILE_MAIN_DSN".to_owned(),
        "https://api12.unipile.com:13421".to_owned(),
    );
    env_map.insert(
        "UNIPILE_MAIN_WEBHOOK_SECRET".to_owned(),
        "super_secret_webhook".to_owned(),
    );
    let cfg = UnipileConfig::from_workspace_credential_ref_with_lookup(
        ws,
        "env:UNIPILE_MAIN",
        &allowlist,
        DsnPolicy::ProductionHttpsOnly,
        |k| env_map.get(k).cloned(),
    )
    .unwrap();
    let dbg = format!("{cfg:?}");
    assert!(!dbg.contains("super_secret_fictional_key"));
    assert!(!dbg.contains("super_secret_webhook"));
    assert!(dbg.contains("[REDACTED]"));
    assert_eq!(cfg.dsn_base(), "https://api12.unipile.com:13421");

    // Raw secrets, malformed env refs, non-Unipile vars, and suffix-bearing names are refused.
    for bad_ref in ["sk_live_fictional", "env:lower", "env:1BAD", "env:", ""] {
        assert!(parse_credential_ref(bad_ref).is_err(), "{bad_ref}");
    }
    for non_unipile in [
        "env:DATABASE_URL",
        "env:SENDER_KEY",
        "env:PATH",
        "env:UNIPILE",
        "env:UNIPILE_",
        "env:UNIPILE__BAD",
        "env:UNIPILE_MAIN_API_KEY",
        "env:UNIPILE_MAIN_DSN",
        "env:UNIPILE_MAIN_WEBHOOK_SECRET",
        "env:UNIPILE_MAIN_NOTIFY_URL",
    ] {
        assert!(
            parse_unipile_credential_alias(non_unipile).is_err(),
            "{non_unipile}"
        );
    }

    // Production policy rejects HTTP, loopback, embedded creds, query strings and non-Unipile hosts.
    for bad_dsn in [
        "http://api12.unipile.com:13421",
        "https://127.0.0.1:4317",
        "https://user:pass@api12.unipile.com:13421",
        "https://api12.unipile.com:13421/api/v1",
        "https://api12.unipile.com:13421?x=1",
        "https://evil.example.invalid",
    ] {
        assert!(
            UnipileConfig::new(
                bad_dsn,
                "key".into(),
                None,
                None,
                DsnPolicy::ProductionHttpsOnly
            )
            .is_err(),
            "production accepted {bad_dsn}"
        );
    }

    // Loopback test policy can NEVER dial a real Unipile host.
    assert!(
        UnipileConfig::loopback_for_testing("https://api12.unipile.com:13421", "key", None)
            .is_err()
    );
    assert!(
        UnipileConfig::loopback_for_testing("http://127.0.0.1:18080", "key", None)
            .unwrap()
            .is_loopback()
    );
}

#[test]
fn webhook_signature_and_custom_auth_verification() {
    let now = Utc::now();
    let ts = now.timestamp();
    let body = br#"{"account_id":"acc_1","status":"CREDENTIALS"}"#;
    let header = sign_webhook(MOCK_WEBHOOK_SECRET, ts, body);

    assert_eq!(
        verify_unipile_signature(MOCK_WEBHOOK_SECRET, &header, body, now, 300).unwrap(),
        ts
    );
    // Tampered body, wrong secret, replayed old timestamp and malformed headers all fail.
    assert!(verify_unipile_signature(MOCK_WEBHOOK_SECRET, &header, b"{}", now, 300).is_err());
    assert!(verify_unipile_signature("wrong-secret", &header, body, now, 300).is_err());
    let old = sign_webhook(MOCK_WEBHOOK_SECRET, ts - 600, body);
    assert!(verify_unipile_signature(MOCK_WEBHOOK_SECRET, &old, body, now, 300).is_err());
    assert!(verify_unipile_signature(MOCK_WEBHOOK_SECRET, "v0=abcd", body, now, 300).is_err());

    verify_custom_auth_header("secret-token", "secret-token").unwrap();
    assert!(verify_custom_auth_header("secret-token", "wrong-token").is_err());
    assert!(verify_custom_auth_header("", "").is_err());
}

#[sqlx::test]
async fn capabilities_readiness_and_newsletter_limitations_are_explicit(db: PgPool) {
    let mock = MockUnipile::start().await;
    mock.add_email_account("acc_mail_cap", "OK");
    mock.add_linkedin_account("acc_li_classic", "OK", &[]);
    let client = mock.client();

    let w = TestWorkspace::new(&db).await;
    let email_sender = w
        .create_unipile_sender("email", "desk@example.invalid", Some("env:UNIPILE_MAIL"))
        .await;
    let li_sender = w
        .create_unipile_sender("linkedin", "fictional-desk", Some("env:UNIPILE_LI"))
        .await;
    let wa_sender = w
        .create_unipile_sender("whatsapp", "+10000000000", Some("env:UNIPILE_WA"))
        .await;

    // Before connecting, senders report not_connected + live_providers_disabled.
    let before = crate::crm::run(&db, &w.agent, "sender_list", json!({}), None)
        .await
        .unwrap();
    assert_eq!(before["live_senders"], 0);
    assert_eq!(before["external_delivery"], false);
    assert!(!before.to_string().contains("UNIPILE_MAIL"));
    assert!(!before.to_string().contains("UNIPILE_LI"));

    let find = |page: &Value, id: Uuid| -> Value {
        page["senders"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == id.to_string())
            .unwrap()
            .clone()
    };
    let email_before = find(&before, email_sender);
    assert_eq!(email_before["connection_status"], "not_connected");
    assert_eq!(email_before["account_ready"], false);
    assert_eq!(email_before["ready_for_delivery"], false);
    assert!(
        email_before["blockers"]
            .as_array()
            .unwrap()
            .contains(&json!("live_providers_disabled"))
    );

    // Connect both email and classic LinkedIn accounts.
    w.connect_sender(&mock, &client, email_sender, "acc_mail_cap")
        .await;
    w.connect_sender(&mock, &client, li_sender, "acc_li_classic")
        .await;

    let after = crate::crm::run(&db, &w.agent, "sender_list", json!({}), None)
        .await
        .unwrap();
    // Agents never see raw provider_account_id or env variable names in sender_list.
    let rendered = after.to_string();
    assert!(!rendered.contains("acc_mail_cap"));
    assert!(!rendered.contains("acc_li_classic"));
    assert!(!rendered.contains("UNIPILE_MAIL"));

    let email_after = find(&after, email_sender);
    assert_eq!(email_after["connection_status"], "connected");
    assert_eq!(email_after["account_ready"], true);
    assert_eq!(email_after["ready_for_delivery"], false);
    assert_eq!(
        email_after["supported_actions"],
        json!(["email_send", "email_newsletter_recipient"])
    );
    let email_unsupported: Vec<&str> = email_after["unsupported_actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["action"].as_str().unwrap())
        .collect();
    assert!(email_unsupported.contains(&"bulk_newsletter_broadcast"));
    assert!(email_unsupported.contains(&"newsletter_list_and_unsubscribe_management"));

    let li_after = find(&after, li_sender);
    assert_eq!(li_after["connection_status"], "connected");
    assert_eq!(li_after["supported_actions"], json!(["linkedin_message"]));
    let li_unsupported: Vec<&str> = li_after["unsupported_actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["action"].as_str().unwrap())
        .collect();
    assert!(li_unsupported.contains(&"linkedin_newsletter_publish"));
    assert!(li_unsupported.contains(&"linkedin_inmail"));

    let wa_after = find(&after, wa_sender);
    assert_eq!(wa_after["supported_actions"], json!([]));
    assert!(
        wa_after["blockers"]
            .as_array()
            .unwrap()
            .contains(&json!("channel_unsupported"))
    );
}

#[sqlx::test]
async fn connect_reconnect_sync_disconnect_and_red1_677_contract(db: PgPool) {
    let mock = MockUnipile::start().await;
    mock.add_email_account_with_mailbox("acc_mail_1", "desk@example.invalid", "OK");
    mock.add_linkedin_account_with_identity(
        "acc_li_sn",
        "ACoFictionalSn01",
        "fictional-desk",
        "OK",
        &["sales_navigator"],
    );
    let client = mock.client();

    let w1 = TestWorkspace::new(&db).await;
    let w2 = TestWorkspace::new(&db).await;
    let email_sender = w1
        .create_unipile_sender("email", "desk@example.invalid", Some("env:UNIPILE_MAIL"))
        .await;
    let li_sender = w1
        .create_unipile_sender("linkedin", "fictional-desk", Some("env:UNIPILE_LI"))
        .await;
    let other_email_sender = w2
        .create_unipile_sender("email", "desk@example.invalid", Some("env:UNIPILE_OTHER"))
        .await;

    // Channel mismatch is refused before binding.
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
    let email_state = mock.last_hosted_link_state_token();
    let (bad_chan_body, bad_chan_sig, now) =
        MockUnipile::signed_notify_envelope("CREATION_SUCCESS", "acc_li_sn", &email_state);
    let err = UnipileAccountService::handle_signed_hosted_auth_notify(
        &db,
        &client,
        Some(w1.workspace_id),
        Some(email_sender),
        Some(w1.owner.id),
        None,
        &bad_chan_sig,
        &bad_chan_body,
        now,
        300,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("incompatible"), "{err}");

    // Cross-workspace completion of w1's state_token is rejected.
    let (mail_body, mail_sig, now) =
        MockUnipile::signed_notify_envelope("CREATION_SUCCESS", "acc_mail_1", &email_state);
    assert!(
        UnipileAccountService::handle_signed_hosted_auth_notify(
            &db,
            &client,
            Some(w2.workspace_id),
            Some(other_email_sender),
            Some(w2.owner.id),
            None,
            &mail_sig,
            &mail_body,
            now,
            300,
        )
        .await
        .is_err()
    );

    // Valid signed callback binds acc_mail_1 to w1's email sender.
    let bound = UnipileAccountService::handle_signed_hosted_auth_notify(
        &db,
        &client,
        Some(w1.workspace_id),
        Some(email_sender),
        Some(w1.owner.id),
        Some("acc_mail_1"),
        &mail_sig,
        &mail_body,
        now,
        300,
    )
    .await
    .unwrap();
    assert_eq!(bound.provider_account_id, "acc_mail_1");
    assert_eq!(bound.status, "ok");
    assert_eq!(
        bound.capabilities["verified_identity"],
        "desk@example.invalid"
    );
    assert!(bound.disconnected_at.is_none());

    // Single-use session cannot be replayed.
    assert!(
        UnipileAccountService::handle_signed_hosted_auth_notify(
            &db,
            &client,
            Some(w1.workspace_id),
            Some(email_sender),
            Some(w1.owner.id),
            None,
            &mail_sig,
            &mail_body,
            now,
            300,
        )
        .await
        .is_err()
    );

    // Another workspace cannot bind the same provider_account_id (global UNIQUE guard).
    UnipileAccountService::start_connect(
        &db,
        &client,
        w2.workspace_id,
        w2.owner.id,
        other_email_sender,
        ConnectStartOptions::default(),
    )
    .await
    .unwrap();
    let w2_state = mock.last_hosted_link_state_token();
    let (dup_body, dup_sig, now) =
        MockUnipile::signed_notify_envelope("CREATION_SUCCESS", "acc_mail_1", &w2_state);
    let dup = UnipileAccountService::handle_signed_hosted_auth_notify(
        &db,
        &client,
        Some(w2.workspace_id),
        Some(other_email_sender),
        Some(w2.owner.id),
        None,
        &dup_sig,
        &dup_body,
        now,
        300,
    )
    .await
    .unwrap_err();
    assert!(dup.to_string().contains("already bound"), "{dup}");

    // Separately written callback entrypoint `handle_hosted_auth_notify` completes LinkedIn cleanly.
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
    let li_state = mock.last_hosted_link_state_token();
    let li_bound = UnipileAccountService::handle_hosted_auth_notify(
        &db,
        &client,
        &HostedAuthNotifyPayload {
            status: "CREATION_SUCCESS".into(),
            account_id: "acc_li_sn".into(),
            name: li_state,
        },
    )
    .await
    .unwrap();
    assert_eq!(li_bound.capabilities["inmail_supported"], true);
    assert_eq!(li_bound.capabilities["verified_identity"], "fictional-desk");

    // AccountStatus webhook marks CREDENTIALS, then reconnect restores OK.
    let cred = UnipileAccountService::apply_account_status_webhook(
        &db,
        &AccountStatusWebhook {
            account_id: "acc_mail_1".into(),
            status: "CREDENTIALS".into(),
            account_type: None,
            name: None,
        },
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(cred.status, "credentials_required");

    let reconnect_session = UnipileAccountService::start_reconnect(
        &db,
        &client,
        w1.workspace_id,
        w1.owner.id,
        email_sender,
        ReconnectStartOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(reconnect_session.flow_type, "reconnect");
    let reconn_state = mock.last_hosted_link_state_token();
    // Reconnect rejects a different account id.
    assert!(
        UnipileAccountService::handle_hosted_auth_notify(
            &db,
            &client,
            &HostedAuthNotifyPayload {
                status: "RECONNECTED".into(),
                account_id: "acc_other".into(),
                name: reconn_state.clone(),
            },
        )
        .await
        .is_err()
    );
    let reconnected = UnipileAccountService::handle_hosted_auth_notify(
        &db,
        &client,
        &HostedAuthNotifyPayload {
            status: "RECONNECTED".into(),
            account_id: "acc_mail_1".into(),
            name: reconn_state,
        },
    )
    .await
    .unwrap();
    assert_eq!(reconnected.status, "ok");
    assert!(reconnected.reconnected_at.is_some());

    // Disconnect revokes remote account and sets disconnected_at.
    let disconnected = UnipileAccountService::disconnect_account(
        &db,
        Some(&client),
        w1.workspace_id,
        w1.owner.id,
        email_sender,
        true,
        true,
    )
    .await
    .unwrap();
    assert!(disconnected.disconnected_at.is_some());
    assert_eq!(disconnected.status, "deleted");

    // Unsolicited webhook cannot re-enable a disconnected account.
    let after_hook = UnipileAccountService::apply_account_status_webhook(
        &db,
        &AccountStatusWebhook {
            account_id: "acc_mail_1".into(),
            status: "OK".into(),
            account_type: None,
            name: None,
        },
    )
    .await
    .unwrap()
    .unwrap();
    assert!(after_hook.disconnected_at.is_some());

    // integration additive minimal contract: inserting (workspace_id, sender_id, provider_account_id)
    // and updating disconnected_at directly works without extra required columns.
    sqlx::query(
        "INSERT INTO unipile_accounts(workspace_id,sender_id,provider_account_id) VALUES($1,$2,$3)",
    )
    .bind(w2.workspace_id)
    .bind(other_email_sender)
    .bind("acc_red1_677_direct")
    .execute(&db)
    .await
    .unwrap();
    let lookup: (Uuid, Uuid, Option<DateTime<Utc>>) = sqlx::query_as(
        "SELECT workspace_id,sender_id,disconnected_at FROM unipile_accounts WHERE provider_account_id=$1",
    )
    .bind("acc_red1_677_direct")
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(lookup, (w2.workspace_id, other_email_sender, None));
    sqlx::query("UPDATE unipile_accounts SET disconnected_at=now() WHERE provider_account_id=$1")
        .bind("acc_red1_677_direct")
        .execute(&db)
        .await
        .unwrap();
}

#[sqlx::test]
async fn live_gate_and_explicit_capability_refusals_make_zero_http_calls(db: PgPool) {
    let mock = MockUnipile::start().await;
    mock.add_email_account("acc_mail_gate", "OK");
    mock.add_linkedin_account("acc_li_basic", "OK", &[]);
    let client = mock.client();

    let w = TestWorkspace::new(&db).await;
    let email_sender = w
        .create_unipile_sender("email", "desk@example.invalid", Some("env:UNIPILE_MAIL"))
        .await;
    let li_sender = w
        .create_unipile_sender("linkedin", "fictional-desk", Some("env:UNIPILE_LI"))
        .await;
    w.connect_sender(&mock, &client, email_sender, "acc_mail_gate")
        .await;
    w.connect_sender(&mock, &client, li_sender, "acc_li_basic")
        .await;

    assert_eq!(mock.send_call_count(), 0);

    // 1. Default Disabled gate blocks live delivery completely.
    let disabled_adapter = UnipileOutboundAdapter::new(db.clone(), LiveDeliveryGate::Disabled);
    let out = disabled_adapter
        .deliver(
            w.workspace_id,
            &client,
            OutboundRequest {
                correlation_id: "corr-disabled-1".into(),
                sender_id: email_sender,
                action_id: None,
                payload: OutboundPayload::Email(EmailMessage {
                    to_email: "robin@example.invalid".into(),
                    to_name: None,
                    subject: "Hello".into(),
                    body: "Test".into(),
                    reply_to_message_id: None,
                    from_alias: None,
                    extra_headers: vec![],
                }),
            },
        )
        .await
        .unwrap();
    assert!(matches!(out, DeliveryOutcome::LiveDeliveryDisabled { .. }));

    // 2. Native LinkedIn newsletter is explicitly refused as unsupported.
    let sim = UnipileOutboundAdapter::new(db.clone(), LiveDeliveryGate::SimulatedLoopbackOnly);
    let li_news = sim
        .deliver(
            w.workspace_id,
            &client,
            OutboundRequest {
                correlation_id: "corr-li-news".into(),
                sender_id: li_sender,
                action_id: None,
                payload: OutboundPayload::LinkedinNewsletterUnsupported {
                    topic: "product-updates".into(),
                },
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        li_news,
        DeliveryOutcome::UnsupportedCapability { ref action, .. } if action == "linkedin_newsletter_publish"
    ));

    // 3. Oversized email newsletter batch (>50) is explicitly refused.
    let bulk_news = sim
        .deliver(
            w.workspace_id,
            &client,
            OutboundRequest {
                correlation_id: "corr-bulk-news".into(),
                sender_id: email_sender,
                action_id: None,
                payload: OutboundPayload::EmailNewsletterRecipient(NewsletterRecipientEmail {
                    topic: "digest".into(),
                    edition_id: None,
                    to_email: "robin@example.invalid".into(),
                    to_name: None,
                    subject: "Monthly Digest".into(),
                    body: "Edition body".into(),
                    recipient_batch_size: MAX_UNIPILE_EMAIL_NEWSLETTER_BATCH + 1,
                }),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        bulk_news,
        DeliveryOutcome::UnsupportedCapability { ref action, .. } if action == "bulk_newsletter_broadcast"
    ));

    // 4. LinkedIn InMail on a non-Premium/non-SalesNav account is refused locally.
    let no_inmail = sim
        .deliver(
            w.workspace_id,
            &client,
            OutboundRequest {
                correlation_id: "corr-inmail-denied".into(),
                sender_id: li_sender,
                action_id: None,
                payload: OutboundPayload::LinkedinInmail(LinkedinInmail {
                    recipient: "ACoFictional01".into(),
                    subject: "Quick question".into(),
                    body: "Hello".into(),
                    linkedin_api: None,
                }),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        no_inmail,
        DeliveryOutcome::UnsupportedCapability { ref action, .. } if action == "linkedin_inmail"
    ));

    // 5. Channel mismatch and reserved headers are rejected locally.
    let mismatch = sim
        .deliver(
            w.workspace_id,
            &client,
            OutboundRequest {
                correlation_id: "corr-mismatch".into(),
                sender_id: email_sender,
                action_id: None,
                payload: OutboundPayload::LinkedinMessage(LinkedinMessage {
                    recipient: "ACoFictional01".into(),
                    existing_chat_id: None,
                    body: "Wrong channel".into(),
                }),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        mismatch,
        DeliveryOutcome::UnsupportedCapability { .. }
    ));

    let reserved_hdr = sim
        .deliver(
            w.workspace_id,
            &client,
            OutboundRequest {
                correlation_id: "corr-reserved-hdr".into(),
                sender_id: email_sender,
                action_id: None,
                payload: OutboundPayload::Email(EmailMessage {
                    to_email: "robin@example.invalid".into(),
                    to_name: None,
                    subject: "Hi".into(),
                    body: "Body".into(),
                    reply_to_message_id: None,
                    from_alias: None,
                    extra_headers: vec![(CORRELATION_HEADER.into(), "spoofed".into())],
                }),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        reserved_hdr,
        DeliveryOutcome::PermanentFailure { ref code, .. } if code == "invalid_custom_headers"
    ));

    // Zero send HTTP calls occurred across all six refusals.
    assert_eq!(mock.send_call_count(), 0);
}

#[sqlx::test]
async fn email_delivery_idempotency_ambiguous_outcomes_and_reconciliation(db: PgPool) {
    let mock = MockUnipile::start().await;
    mock.add_email_account("acc_mail_send", "OK");
    let client = mock.client();

    let w = TestWorkspace::new(&db).await;
    let sender_id = w
        .create_unipile_sender("email", "desk@example.invalid", Some("env:UNIPILE_MAIL"))
        .await;
    w.connect_sender(&mock, &client, sender_id, "acc_mail_send")
        .await;
    let adapter = UnipileOutboundAdapter::new(db.clone(), LiveDeliveryGate::SimulatedLoopbackOnly);

    // 1. Authorized email send persists outbound IDs and custom correlation header.
    let req = OutboundRequest {
        correlation_id: "comet:touch:email-001".into(),
        sender_id,
        action_id: None,
        payload: OutboundPayload::Email(EmailMessage {
            to_email: "Priya@Example.Invalid".into(),
            to_name: Some("Priya Shah".into()),
            subject: "Onboarding overview".into(),
            body: "Here is the fictional overview.".into(),
            reply_to_message_id: None,
            from_alias: None,
            extra_headers: vec![("X-Custom-Tag".into(), "pilot".into())],
        }),
    };
    let sent = adapter
        .deliver(w.workspace_id, &client, req.clone())
        .await
        .unwrap();
    let first_ids = match sent {
        DeliveryOutcome::Sent {
            replayed,
            outbound_ids,
            attempt_count,
            ..
        } => {
            assert!(!replayed);
            assert_eq!(attempt_count, 1);
            assert!(outbound_ids.provider_message_id.is_some());
            assert!(outbound_ids.provider_tracking_id.is_some());
            assert!(outbound_ids.provider_immutable_id.is_some());
            outbound_ids
        }
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(
        mock.state
            .lock()
            .unwrap()
            .count_requests("POST", "/api/v1/emails"),
        1
    );

    // 2. Exact replay returns persisted outbound IDs with zero extra HTTP calls.
    let replay = adapter.deliver(w.workspace_id, &client, req).await.unwrap();
    assert!(matches!(
        replay,
        DeliveryOutcome::Sent {
            replayed: true,
            ref outbound_ids,
            attempt_count: 1,
            ..
        } if outbound_ids == &first_ids
    ));
    assert_eq!(
        mock.state
            .lock()
            .unwrap()
            .count_requests("POST", "/api/v1/emails"),
        1
    );

    // 3. Reusing the same correlation_id with a different body is rejected permanently.
    let tampered = adapter
        .deliver(
            w.workspace_id,
            &client,
            OutboundRequest {
                correlation_id: "comet:touch:email-001".into(),
                sender_id,
                action_id: None,
                payload: OutboundPayload::Email(EmailMessage {
                    to_email: "priya@example.invalid".into(),
                    to_name: None,
                    subject: "Onboarding overview".into(),
                    body: "Different body!".into(),
                    reply_to_message_id: None,
                    from_alias: None,
                    extra_headers: vec![],
                }),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        tampered,
        DeliveryOutcome::PermanentFailure { ref code, .. } if code == "correlation_id_payload_mismatch"
    ));

    // 4. Small-batch newsletter recipient email succeeds and tags topic + correlation headers.
    let news_out = adapter
        .deliver(
            w.workspace_id,
            &client,
            OutboundRequest {
                correlation_id: "comet:edition:news-001".into(),
                sender_id,
                action_id: None,
                payload: OutboundPayload::EmailNewsletterRecipient(NewsletterRecipientEmail {
                    topic: "monthly-notes".into(),
                    edition_id: Some(Uuid::new_v4()),
                    to_email: "sam@example.invalid".into(),
                    to_name: Some("Sam Rivera".into()),
                    subject: "Fictional monthly notes".into(),
                    body: "Consented subscriber edition.".into(),
                    recipient_batch_size: 12,
                }),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        news_out,
        DeliveryOutcome::Sent {
            replayed: false,
            ..
        }
    ));

    // 5. Ambiguous 504 after provider accepted the email -> persisted as `uncertain`, blocks blind
    //    resend, and reconciles cleanly via X-Comet-Correlation-Id in SENT folder!
    mock.state.lock().unwrap().email_fault = Some(SendFault::Ambiguous504AfterWrite);
    let amb_req = OutboundRequest {
        correlation_id: "comet:touch:email-ambiguous-504".into(),
        sender_id,
        action_id: None,
        payload: OutboundPayload::Email(EmailMessage {
            to_email: "jamie@example.invalid".into(),
            to_name: None,
            subject: "Follow up".into(),
            body: "Fictional follow up.".into(),
            reply_to_message_id: None,
            from_alias: None,
            extra_headers: vec![],
        }),
    };
    let unc = adapter
        .deliver(w.workspace_id, &client, amb_req.clone())
        .await
        .unwrap();
    assert!(matches!(
        unc,
        DeliveryOutcome::Uncertain {
            http_status: Some(504),
            reconcilable: true,
            ..
        }
    ));
    let calls_before = mock
        .state
        .lock()
        .unwrap()
        .count_requests("POST", "/api/v1/emails");

    // Calling deliver() again MUST refuse a blind resend!
    let blocked = adapter
        .deliver(w.workspace_id, &client, amb_req.clone())
        .await
        .unwrap();
    assert!(matches!(blocked, DeliveryOutcome::Uncertain { .. }));
    assert_eq!(
        mock.state
            .lock()
            .unwrap()
            .count_requests("POST", "/api/v1/emails"),
        calls_before
    );

    // Reconcile recovers the outbound IDs and transitions uncertain -> sent.
    let reconciled = adapter
        .reconcile(w.workspace_id, &client, "comet:touch:email-ambiguous-504")
        .await
        .unwrap();
    assert!(matches!(reconciled, ReconcileOutcome::ConfirmedSent { .. }));
    let after_reconcile = adapter
        .deliver(w.workspace_id, &client, amb_req)
        .await
        .unwrap();
    assert!(matches!(
        after_reconcile,
        DeliveryOutcome::Sent { replayed: true, .. }
    ));

    // 6. Client timeout after write is also classified `uncertain` and reconciles cleanly.
    mock.state.lock().unwrap().email_fault = Some(SendFault::TimeoutAfterWrite { delay_ms: 400 });
    let short_client = mock.client_with_timeout(Duration::from_millis(100));
    let timeout_out = adapter
        .deliver(
            w.workspace_id,
            &short_client,
            OutboundRequest {
                correlation_id: "comet:touch:email-timeout".into(),
                sender_id,
                action_id: None,
                payload: OutboundPayload::Email(EmailMessage {
                    to_email: "noor@example.invalid".into(),
                    to_name: None,
                    subject: "Timeout test".into(),
                    body: "Fictional timeout body.".into(),
                    reply_to_message_id: None,
                    from_alias: None,
                    extra_headers: vec![],
                }),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        timeout_out,
        DeliveryOutcome::Uncertain {
            http_status: None,
            ref code,
            ..
        } if code == "transport/timeout_after_send"
    ));
    let rec_timeout = adapter
        .reconcile(w.workspace_id, &client, "comet:touch:email-timeout")
        .await
        .unwrap();
    assert!(matches!(
        rec_timeout,
        ReconcileOutcome::ConfirmedSent { .. }
    ));

    // 7. Ambiguous 500 where provider did NOT persist the message stays `StillUncertain`
    //    (never blindly resends!). Also test malformed 2xx response and redirect refusal.
    mock.state.lock().unwrap().email_fault = Some(SendFault::Ambiguous500WithoutWrite);
    let u500 = adapter
        .deliver(
            w.workspace_id,
            &client,
            OutboundRequest {
                correlation_id: "comet:touch:email-500".into(),
                sender_id,
                action_id: None,
                payload: OutboundPayload::Email(EmailMessage {
                    to_email: "drew@example.invalid".into(),
                    to_name: None,
                    subject: "500 test".into(),
                    body: "Fictional 500 body.".into(),
                    reply_to_message_id: None,
                    from_alias: None,
                    extra_headers: vec![],
                }),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        u500,
        DeliveryOutcome::Uncertain {
            http_status: Some(500),
            ..
        }
    ));
    let still = adapter
        .reconcile(w.workspace_id, &client, "comet:touch:email-500")
        .await
        .unwrap();
    assert!(matches!(still, ReconcileOutcome::StillUncertain { .. }));

    mock.state.lock().unwrap().email_fault = Some(SendFault::Malformed2xx);
    let bad2xx = adapter
        .deliver(
            w.workspace_id,
            &client,
            OutboundRequest {
                correlation_id: "comet:touch:email-bad2xx".into(),
                sender_id,
                action_id: None,
                payload: OutboundPayload::Email(EmailMessage {
                    to_email: "drew@example.invalid".into(),
                    to_name: None,
                    subject: "Malformed 2xx".into(),
                    body: "Fictional body.".into(),
                    reply_to_message_id: None,
                    from_alias: None,
                    extra_headers: vec![],
                }),
            },
        )
        .await
        .unwrap();
    assert!(matches!(bad2xx, DeliveryOutcome::Uncertain { .. }));

    mock.state.lock().unwrap().email_fault = Some(SendFault::Redirect302);
    let redir = adapter
        .deliver(
            w.workspace_id,
            &client,
            OutboundRequest {
                correlation_id: "comet:touch:email-redir".into(),
                sender_id,
                action_id: None,
                payload: OutboundPayload::Email(EmailMessage {
                    to_email: "drew@example.invalid".into(),
                    to_name: None,
                    subject: "Redirect test".into(),
                    body: "Fictional body.".into(),
                    reply_to_message_id: None,
                    from_alias: None,
                    extra_headers: vec![],
                }),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        redir,
        DeliveryOutcome::PermanentFailure {
            http_status: Some(302),
            ref code,
            ..
        } if code == "http/unexpected_redirect"
    ));
}

#[sqlx::test]
async fn linkedin_delivery_inmail_lookup_retry_and_reconciliation(db: PgPool) {
    let mock = MockUnipile::start().await;
    mock.add_linkedin_account("acc_li_send", "OK", &["sales_navigator"]);
    mock.add_linkedin_user("fictional-alex", "ACoFictionalAlex01");
    let client = mock.client();

    let w = TestWorkspace::new(&db).await;
    let sender_id = w
        .create_unipile_sender("linkedin", "fictional-desk", Some("env:UNIPILE_LI"))
        .await;
    w.connect_sender(&mock, &client, sender_id, "acc_li_send")
        .await;
    let adapter = UnipileOutboundAdapter::new(db.clone(), LiveDeliveryGate::SimulatedLoopbackOnly);

    // 1. Transient 502 on read-only user lookup BEFORE POST /api/v1/chats -> TransientFailure
    //    (safe to retry, not uncertain!).
    mock.state.lock().unwrap().user_lookup_fault_once = true;
    let li_req = OutboundRequest {
        correlation_id: "comet:touch:li-001".into(),
        sender_id,
        action_id: None,
        payload: OutboundPayload::LinkedinMessage(LinkedinMessage {
            recipient: "https://www.linkedin.com/in/fictional-alex/".into(),
            existing_chat_id: None,
            body: "Hello Alex from fictional Comet test.".into(),
        }),
    };
    let first = adapter
        .deliver(w.workspace_id, &client, li_req.clone())
        .await
        .unwrap();
    assert!(matches!(
        first,
        DeliveryOutcome::TransientFailure {
            attempt_count: 1,
            ..
        }
    ));
    assert_eq!(
        mock.state
            .lock()
            .unwrap()
            .count_requests("POST", "/api/v1/chats"),
        0
    );

    // Retry resolves user -> ACoFictionalAlex01 and starts chat cleanly.
    let second = adapter
        .deliver(w.workspace_id, &client, li_req)
        .await
        .unwrap();
    let chat_id = match second {
        DeliveryOutcome::Sent {
            replayed: false,
            outbound_ids,
            attempt_count: 2,
            ..
        } => {
            assert!(outbound_ids.provider_message_id.is_some());
            outbound_ids.provider_chat_id.unwrap()
        }
        other => panic!("unexpected {other:?}"),
    };

    // 2. Reply inside existing chat skips user lookup and posts to /api/v1/chats/{id}/messages.
    let reply_out = adapter
        .deliver(
            w.workspace_id,
            &client,
            OutboundRequest {
                correlation_id: "comet:touch:li-002".into(),
                sender_id,
                action_id: None,
                payload: OutboundPayload::LinkedinMessage(LinkedinMessage {
                    recipient: "ACoFictionalAlex01".into(),
                    existing_chat_id: Some(chat_id.clone()),
                    body: "Following up in thread.".into(),
                }),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        reply_out,
        DeliveryOutcome::Sent {
            outbound_ids: OutboundIds {
                provider_chat_id: Some(ref cid),
                provider_message_id: Some(_),
                ..
            },
            ..
        } if cid == &chat_id
    ));

    // 3. InMail succeeds on Sales Navigator account.
    let inmail_out = adapter
        .deliver(
            w.workspace_id,
            &client,
            OutboundRequest {
                correlation_id: "comet:touch:li-inmail-001".into(),
                sender_id,
                action_id: None,
                payload: OutboundPayload::LinkedinInmail(LinkedinInmail {
                    recipient: "ACoFictionalAlex01".into(),
                    subject: "Fictional intro".into(),
                    body: "Testing Sales Navigator InMail.".into(),
                    linkedin_api: Some(LinkedinApiFlavor::SalesNavigator),
                }),
            },
        )
        .await
        .unwrap();
    assert!(matches!(inmail_out, DeliveryOutcome::Sent { .. }));

    // 4. Ambiguous 504 on POST /api/v1/chats after write -> uncertain -> reconciles via chat list!
    mock.state.lock().unwrap().chat_fault = Some(SendFault::Ambiguous504AfterWrite);
    let li_unc = adapter
        .deliver(
            w.workspace_id,
            &client,
            OutboundRequest {
                correlation_id: "comet:touch:li-ambiguous".into(),
                sender_id,
                action_id: None,
                payload: OutboundPayload::LinkedinMessage(LinkedinMessage {
                    recipient: "ACoFictionalAlex01".into(),
                    existing_chat_id: None,
                    body: "Unique fictional body for LinkedIn reconciliation.".into(),
                }),
            },
        )
        .await
        .unwrap();
    assert!(matches!(li_unc, DeliveryOutcome::Uncertain { .. }));
    let rec = adapter
        .reconcile(w.workspace_id, &client, "comet:touch:li-ambiguous")
        .await
        .unwrap();
    assert!(matches!(
        rec,
        ReconcileOutcome::ConfirmedSent {
            outbound_ids: OutboundIds {
                provider_chat_id: Some(_),
                provider_message_id: Some(_),
                ..
            },
            ..
        }
    ));
}

#[sqlx::test]
async fn throttling_disconnection_transient_and_stale_recovery(db: PgPool) {
    let mock = MockUnipile::start().await;
    mock.add_email_account("acc_mail_err", "OK");
    let client = mock.client();

    let w = TestWorkspace::new(&db).await;
    let sender_id = w
        .create_unipile_sender("email", "desk@example.invalid", Some("env:UNIPILE_MAIL"))
        .await;
    w.connect_sender(&mock, &client, sender_id, "acc_mail_err")
        .await;
    let adapter = UnipileOutboundAdapter::new(db.clone(), LiveDeliveryGate::SimulatedLoopbackOnly);

    // 1. Throttling (429): persists retry_after_at, blocks early retry locally, succeeds after window.
    mock.state.lock().unwrap().email_fault = Some(SendFault::Throttle429 {
        retry_after_secs: 120,
    });
    let throttle_req = OutboundRequest {
        correlation_id: "comet:touch:throttle-1".into(),
        sender_id,
        action_id: None,
        payload: OutboundPayload::Email(EmailMessage {
            to_email: "robin@example.invalid".into(),
            to_name: None,
            subject: "Throttle test".into(),
            body: "Fictional throttle body.".into(),
            reply_to_message_id: None,
            from_alias: None,
            extra_headers: vec![],
        }),
    };
    let t1 = adapter
        .deliver(w.workspace_id, &client, throttle_req.clone())
        .await
        .unwrap();
    assert!(matches!(
        t1,
        DeliveryOutcome::Throttled {
            attempt_count: 1,
            ..
        }
    ));
    assert_eq!(
        mock.state
            .lock()
            .unwrap()
            .count_requests("POST", "/api/v1/emails"),
        1
    );

    // Retrying while retry_after_at is still in the future makes ZERO HTTP calls.
    let t2 = adapter
        .deliver(w.workspace_id, &client, throttle_req.clone())
        .await
        .unwrap();
    assert!(matches!(
        t2,
        DeliveryOutcome::Throttled {
            attempt_count: 1,
            ..
        }
    ));
    assert_eq!(
        mock.state
            .lock()
            .unwrap()
            .count_requests("POST", "/api/v1/emails"),
        1
    );

    // Once retry_after_at elapses, retry succeeds with attempt_count = 2.
    sqlx::query(
        "UPDATE unipile_deliveries SET retry_after_at=now()-interval '1 second' WHERE workspace_id=$1 AND correlation_id=$2",
    )
    .bind(w.workspace_id)
    .bind("comet:touch:throttle-1")
    .execute(&db)
    .await
    .unwrap();
    let t3 = adapter
        .deliver(w.workspace_id, &client, throttle_req)
        .await
        .unwrap();
    assert!(matches!(
        t3,
        DeliveryOutcome::Sent {
            replayed: false,
            attempt_count: 2,
            ..
        }
    ));

    // 2. Disconnection (errors/disconnected_account): marks account credentials_required,
    //    fails fast locally without calling Unipile, and recovers cleanly after reconnect.
    mock.state.lock().unwrap().email_fault = Some(SendFault::DisconnectedAccount);
    let disc_req = OutboundRequest {
        correlation_id: "comet:touch:disc-1".into(),
        sender_id,
        action_id: None,
        payload: OutboundPayload::Email(EmailMessage {
            to_email: "robin@example.invalid".into(),
            to_name: None,
            subject: "Disconnect test".into(),
            body: "Fictional disconnect body.".into(),
            reply_to_message_id: None,
            from_alias: None,
            extra_headers: vec![],
        }),
    };
    let d1 = adapter
        .deliver(w.workspace_id, &client, disc_req.clone())
        .await
        .unwrap();
    assert!(matches!(
        d1,
        DeliveryOutcome::Disconnected {
            account_status: AccountStatus::CredentialsRequired,
            ..
        }
    ));
    let calls_after_disc = mock
        .state
        .lock()
        .unwrap()
        .count_requests("POST", "/api/v1/emails");

    // Next attempt fails fast locally (zero HTTP calls) because unipile_accounts.status != ok.
    let d2 = adapter
        .deliver(w.workspace_id, &client, disc_req.clone())
        .await
        .unwrap();
    assert!(matches!(
        d2,
        DeliveryOutcome::Disconnected {
            account_status: AccountStatus::CredentialsRequired,
            ..
        }
    ));
    assert_eq!(
        mock.state
            .lock()
            .unwrap()
            .count_requests("POST", "/api/v1/emails"),
        calls_after_disc
    );

    // Reconnect account and retry -> succeeds with attempt_count = 2.
    UnipileAccountService::start_reconnect(
        &db,
        &client,
        w.workspace_id,
        w.owner.id,
        sender_id,
        ReconnectStartOptions::default(),
    )
    .await
    .unwrap();
    let reconn_state = mock.last_hosted_link_state_token();
    UnipileAccountService::handle_hosted_auth_notify(
        &db,
        &client,
        &HostedAuthNotifyPayload {
            status: "RECONNECTED".into(),
            account_id: "acc_mail_err".into(),
            name: reconn_state,
        },
    )
    .await
    .unwrap();
    let d3 = adapter
        .deliver(w.workspace_id, &client, disc_req)
        .await
        .unwrap();
    assert!(matches!(
        d3,
        DeliveryOutcome::Sent {
            replayed: false,
            attempt_count: 2,
            ..
        }
    ));

    // 3. Pre-dispatch 503 is TransientFailure and retries cleanly.
    mock.state.lock().unwrap().email_fault = Some(SendFault::PreDispatch503);
    let tr_req = OutboundRequest {
        correlation_id: "comet:touch:transient-503".into(),
        sender_id,
        action_id: None,
        payload: OutboundPayload::Email(EmailMessage {
            to_email: "robin@example.invalid".into(),
            to_name: None,
            subject: "Transient test".into(),
            body: "Fictional transient body.".into(),
            reply_to_message_id: None,
            from_alias: None,
            extra_headers: vec![],
        }),
    };
    let tr1 = adapter
        .deliver(w.workspace_id, &client, tr_req.clone())
        .await
        .unwrap();
    assert!(matches!(
        tr1,
        DeliveryOutcome::TransientFailure {
            attempt_count: 1,
            retry_after_at: Some(_),
            ..
        }
    ));
    let tr2 = adapter
        .deliver(w.workspace_id, &client, tr_req)
        .await
        .unwrap();
    assert!(matches!(
        tr2,
        DeliveryOutcome::Sent {
            replayed: false,
            attempt_count: 2,
            ..
        }
    ));

    // 4. Permanent 422 refuses subsequent retries with zero extra HTTP calls.
    mock.state.lock().unwrap().email_fault = Some(SendFault::Permanent422 {
        error_type: "errors/cannot_resend_yet".into(),
    });
    let perm_req = OutboundRequest {
        correlation_id: "comet:touch:perm-422".into(),
        sender_id,
        action_id: None,
        payload: OutboundPayload::Email(EmailMessage {
            to_email: "robin@example.invalid".into(),
            to_name: None,
            subject: "Perm 422".into(),
            body: "Fictional perm body.".into(),
            reply_to_message_id: None,
            from_alias: None,
            extra_headers: vec![],
        }),
    };
    let p1 = adapter
        .deliver(w.workspace_id, &client, perm_req.clone())
        .await
        .unwrap();
    assert!(matches!(
        p1,
        DeliveryOutcome::PermanentFailure {
            http_status: Some(422),
            ..
        }
    ));
    let calls_before_perm_retry = mock
        .state
        .lock()
        .unwrap()
        .count_requests("POST", "/api/v1/emails");
    let p2 = adapter
        .deliver(w.workspace_id, &client, perm_req)
        .await
        .unwrap();
    assert!(matches!(p2, DeliveryOutcome::PermanentFailure { .. }));
    assert_eq!(
        mock.state
            .lock()
            .unwrap()
            .count_requests("POST", "/api/v1/emails"),
        calls_before_perm_retry
    );

    // 5. Account restricted (403 errors/account_restricted) updates account status to restricted.
    mock.state.lock().unwrap().email_fault = Some(SendFault::AccountRestricted);
    let r1 = adapter
        .deliver(
            w.workspace_id,
            &client,
            OutboundRequest {
                correlation_id: "comet:touch:restricted-1".into(),
                sender_id,
                action_id: None,
                payload: OutboundPayload::Email(EmailMessage {
                    to_email: "robin@example.invalid".into(),
                    to_name: None,
                    subject: "Restricted".into(),
                    body: "Fictional body.".into(),
                    reply_to_message_id: None,
                    from_alias: None,
                    extra_headers: vec![],
                }),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        r1,
        DeliveryOutcome::Disconnected {
            account_status: AccountStatus::Restricted,
            ..
        }
    ));

    // 6. Stale in_flight recovery marks crashed rows uncertain instead of allowing blind resend.
    sqlx::query(
        "INSERT INTO unipile_deliveries(workspace_id,correlation_id,sender_id,provider_account_id,channel,operation,recipient,subject,body_sha256,status,updated_at) VALUES($1,'comet:touch:crashed-1',$2,'acc_mail_err','email','email_send','robin@example.invalid','Subj',$3,'in_flight',now()-interval '10 minutes')",
    )
    .bind(w.workspace_id)
    .bind(sender_id)
    .bind(Sha256::digest(b"crashed").to_vec())
    .execute(&db)
    .await
    .unwrap();
    let recovered = adapter
        .mark_stale_in_flight_uncertain(w.workspace_id, Utc::now() - ChronoDuration::minutes(5))
        .await
        .unwrap();
    assert_eq!(recovered, 1);
    let status: String = sqlx::query_scalar(
        "SELECT status FROM unipile_deliveries WHERE workspace_id=$1 AND correlation_id='comet:touch:crashed-1'",
    )
    .bind(w.workspace_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(status, "uncertain");
}

#[sqlx::test]
async fn owner_commands_enforce_human_authority_and_workspace_isolation(db: PgPool) {
    let mock = MockUnipile::start().await;
    mock.add_email_account("acc_mail_iso", "OK");
    let client = mock.client();

    let w1 = TestWorkspace::new(&db).await;
    let w2 = TestWorkspace::new(&db).await;
    let sender_id = w1
        .create_unipile_sender("email", "desk@example.invalid", Some("env:UNIPILE_ISO"))
        .await;
    w1.connect_sender(&mock, &client, sender_id, "acc_mail_iso")
        .await;

    // Agents are refused every Unipile owner command.
    for cmd in OWNER_COMMANDS {
        let err = crate::crm::run(&db, &w1.agent, cmd, json!({"sender_id": sender_id}), None)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "Human authority required", "{cmd}");
    }

    // Owner in workspace 1 inspects accounts and deliveries cleanly.
    let list1 = crate::crm::run(&db, &w1.owner, "unipile_account_list", json!({}), None)
        .await
        .unwrap();
    assert_eq!(list1["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(
        list1["accounts"][0]["account"]["provider_account_id"],
        "acc_mail_iso"
    );
    assert_eq!(list1["external_delivery"], false);

    let detail1 = crate::crm::run(
        &db,
        &w1.owner,
        "unipile_account_get",
        json!({"sender_id": sender_id}),
        None,
    )
    .await
    .unwrap();
    assert_eq!(detail1["readiness"]["account_ready"], true);
    assert_eq!(detail1["readiness"]["ready_for_delivery"], false);
    assert!(!detail1.to_string().contains("state_hash"));

    // Owner in workspace 2 sees nothing from workspace 1.
    let list2 = crate::crm::run(&db, &w2.owner, "unipile_account_list", json!({}), None)
        .await
        .unwrap();
    assert_eq!(list2["accounts"].as_array().unwrap().len(), 0);
    assert!(
        crate::crm::run(
            &db,
            &w2.owner,
            "unipile_account_get",
            json!({"sender_id": sender_id}),
            None,
        )
        .await
        .is_err()
    );
    let deliv2 = crate::crm::run(&db, &w2.owner, "unipile_delivery_list", json!({}), None)
        .await
        .unwrap();
    assert_eq!(deliv2["deliveries"].as_array().unwrap().len(), 0);
}

#[sqlx::test]
async fn connect_refused_is_transient_and_sync_handles_remote_deletion(db: PgPool) {
    let mock = MockUnipile::start().await;
    mock.add_email_account_with_mailbox("acc_mail_sync", "sync@example.invalid", "OK");
    let client = mock.client();

    let w = TestWorkspace::new(&db).await;
    let sender_id = w
        .create_unipile_sender("email", "sync@example.invalid", Some("env:UNIPILE_SYNC"))
        .await;
    w.connect_sender(&mock, &client, sender_id, "acc_mail_sync")
        .await;

    // Bind a TCP port and drop it immediately so connections fail with ECONNREFUSED before write.
    let dead_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_addr = dead_listener.local_addr().unwrap();
    drop(dead_listener);
    let dead_client = UnipileClient::new(
        UnipileConfig::loopback_for_testing(&format!("http://{dead_addr}"), MOCK_API_KEY, None)
            .unwrap(),
    )
    .unwrap();

    let adapter = UnipileOutboundAdapter::new(db.clone(), LiveDeliveryGate::SimulatedLoopbackOnly);
    let req = OutboundRequest {
        correlation_id: "comet:touch:conn-refused-1".into(),
        sender_id,
        action_id: None,
        payload: OutboundPayload::Email(EmailMessage {
            to_email: "robin@example.invalid".into(),
            to_name: None,
            subject: "Connect refused".into(),
            body: "Fictional pre-send connect failure.".into(),
            reply_to_message_id: None,
            from_alias: None,
            extra_headers: vec![],
        }),
    };
    let failed = adapter
        .deliver(w.workspace_id, &dead_client, req.clone())
        .await
        .unwrap();
    assert!(matches!(
        failed,
        DeliveryOutcome::TransientFailure {
            ref code,
            attempt_count: 1,
            ..
        } if code == "transport/connect_failed"
    ));

    // Retrying against the healthy mock provider succeeds cleanly with attempt_count = 2.
    let ok = adapter.deliver(w.workspace_id, &client, req).await.unwrap();
    assert!(matches!(
        ok,
        DeliveryOutcome::Sent {
            replayed: false,
            attempt_count: 2,
            ..
        }
    ));

    // Sync observes CREDENTIALS -> reconnect_required, then 404 -> deleted + disconnected_at.
    mock.add_email_account_with_mailbox("acc_mail_sync", "sync@example.invalid", "CREDENTIALS");
    let synced_cred =
        UnipileAccountService::sync_account(&db, &client, w.workspace_id, w.owner.id, sender_id)
            .await
            .unwrap();
    assert_eq!(synced_cred.status, "credentials_required");
    let readiness = adapter
        .inspect_readiness(w.workspace_id, sender_id)
        .await
        .unwrap();
    assert_eq!(readiness.connection_status, "reconnect_required");
    assert!(!readiness.account_ready);

    // Removing account remotely -> sync marks it deleted with disconnected_at set.
    mock.state.lock().unwrap().accounts.remove("acc_mail_sync");
    let synced_del =
        UnipileAccountService::sync_account(&db, &client, w.workspace_id, w.owner.id, sender_id)
            .await
            .unwrap();
    assert_eq!(synced_del.status, "deleted");
    assert!(synced_del.disconnected_at.is_some());
}

#[sqlx::test]
async fn schema_invariants_action_fk_owner_idempotency_and_crash_reconcile(db: PgPool) {
    let mock = MockUnipile::start().await;
    mock.add_email_account_with_mailbox("acc_mail_inv", "inv@example.invalid", "OK");
    mock.add_linkedin_account_with_identity(
        "acc_li_inv",
        "ACoFictionalInv01",
        "fictional-inv",
        "OK",
        &[],
    );
    mock.add_linkedin_user("fictional-crash", "ACoFictionalCrash01");
    let client = mock.client();

    let w1 = TestWorkspace::new(&db).await;
    let w2 = TestWorkspace::new(&db).await;
    let mail_sender = w1
        .create_unipile_sender("email", "inv@example.invalid", Some("env:UNIPILE_INV"))
        .await;
    let li_sender = w1
        .create_unipile_sender("linkedin", "fictional-inv", Some("env:UNIPILE_INV"))
        .await;
    w1.connect_sender(&mock, &client, mail_sender, "acc_mail_inv")
        .await;
    w1.connect_sender(&mock, &client, li_sender, "acc_li_inv")
        .await;

    // 1. live_providers_disabled remains strictly enforced at the DB level after migration 0007.
    let err = sqlx::query("UPDATE sender_accounts SET enabled=true WHERE id=$1")
        .bind(mail_sender)
        .execute(&db)
        .await
        .unwrap_err();
    assert_eq!(
        err.as_database_error().unwrap().constraint(),
        Some("live_providers_disabled")
    );

    // 2. DB CHECK forbids marking a unipile_deliveries row 'sent' without any provider outbound ID.
    let err = sqlx::query(
        "INSERT INTO unipile_deliveries(workspace_id,correlation_id,sender_id,provider_account_id,channel,operation,recipient,subject,body_sha256,status) VALUES($1,'bad-sent',$2,'acc_mail_inv','email','email_send','a@example.invalid','S',$3,'sent')",
    )
    .bind(w1.workspace_id)
    .bind(mail_sender)
    .bind(Sha256::digest(b"body").to_vec())
    .execute(&db)
    .await
    .unwrap_err();
    assert!(err.as_database_error().unwrap().is_check_violation());

    // 3. Same-workspace action_id FK links cleanly; cross-workspace action_id FK is rejected.
    let contact1 = crate::crm::run(
        &db,
        &w1.agent,
        "contact_create",
        json!({"request_id": Uuid::new_v4().to_string(), "name": "C1", "email": "c1@example.invalid"}),
        None,
    )
    .await
    .unwrap();
    let action1: Uuid = sqlx::query_scalar(
        "INSERT INTO actions(workspace_id,actor_id,contact_id,contact_version,recipient,subject,body,status) VALUES($1,$2,$3,1,'c1@example.invalid','S','B','simulated') RETURNING id",
    )
    .bind(w1.workspace_id)
    .bind(w1.agent.id)
    .bind(contact1["id"].as_str().unwrap().parse::<Uuid>().unwrap())
    .fetch_one(&db)
    .await
    .unwrap();

    let contact2 = crate::crm::run(
        &db,
        &w2.agent,
        "contact_create",
        json!({"request_id": Uuid::new_v4().to_string(), "name": "C2", "email": "c2@example.invalid"}),
        None,
    )
    .await
    .unwrap();
    let foreign_action: Uuid = sqlx::query_scalar(
        "INSERT INTO actions(workspace_id,actor_id,contact_id,contact_version,recipient,subject,body,status) VALUES($1,$2,$3,1,'c2@example.invalid','S','B','simulated') RETURNING id",
    )
    .bind(w2.workspace_id)
    .bind(w2.agent.id)
    .bind(contact2["id"].as_str().unwrap().parse::<Uuid>().unwrap())
    .fetch_one(&db)
    .await
    .unwrap();

    let adapter = UnipileOutboundAdapter::new(db.clone(), LiveDeliveryGate::SimulatedLoopbackOnly);
    let linked = adapter
        .deliver(
            w1.workspace_id,
            &client,
            OutboundRequest {
                correlation_id: "comet:action:linked-1".into(),
                sender_id: mail_sender,
                action_id: Some(action1),
                payload: OutboundPayload::Email(EmailMessage {
                    to_email: "c1@example.invalid".into(),
                    to_name: None,
                    subject: "Linked".into(),
                    body: "Fictional linked body.".into(),
                    reply_to_message_id: None,
                    from_alias: None,
                    extra_headers: vec![],
                }),
            },
        )
        .await
        .unwrap();
    assert!(matches!(linked, DeliveryOutcome::Sent { .. }));

    // Foreign workspace action_id is rejected by the composite FK (workspace_id, action_id).
    let fk_err = adapter
        .deliver(
            w1.workspace_id,
            &client,
            OutboundRequest {
                correlation_id: "comet:action:foreign-1".into(),
                sender_id: mail_sender,
                action_id: Some(foreign_action),
                payload: OutboundPayload::Email(EmailMessage {
                    to_email: "c1@example.invalid".into(),
                    to_name: None,
                    subject: "Foreign".into(),
                    body: "Fictional foreign body.".into(),
                    reply_to_message_id: None,
                    from_alias: None,
                    extra_headers: vec![],
                }),
            },
        )
        .await
        .unwrap_err();
    assert!(
        fk_err
            .downcast_ref::<sqlx::Error>()
            .and_then(sqlx::Error::as_database_error)
            .is_some_and(|e| e.is_foreign_key_violation())
    );

    // 4. Crash recovery on LinkedIn public-slug send: even if the worker crashed mid-POST before
    //    persisting recipient_provider_id, mark_stale_in_flight_uncertain + reconcile resolves the
    //    slug and recovers chat_id + message_id without blind resending!
    let crash_body = "Unique fictional crashed LinkedIn message.";
    {
        let mut s = mock.state.lock().unwrap();
        s.chats.push(MockChat {
            id: "chat_crashed_99".into(),
            account_id: "acc_li_inv".into(),
            attendee_provider_id: "ACoFictionalCrash01".into(),
            messages: vec![MockChatMessage {
                id: "li_msg_crashed_99".into(),
                text: crash_body.into(),
                is_sender: true,
                timestamp: Utc::now(),
            }],
        });
    }
    sqlx::query(
        "INSERT INTO unipile_deliveries(workspace_id,correlation_id,sender_id,provider_account_id,channel,operation,recipient,subject,body_sha256,status,updated_at) VALUES($1,'comet:touch:li-crashed',$2,'acc_li_inv','linkedin','linkedin_message','https://www.linkedin.com/in/fictional-crash/','',$3,'in_flight',now()-interval '10 minutes')",
    )
    .bind(w1.workspace_id)
    .bind(li_sender)
    .bind(Sha256::digest(crash_body.as_bytes()).to_vec())
    .execute(&db)
    .await
    .unwrap();
    assert_eq!(
        adapter
            .mark_stale_in_flight_uncertain(
                w1.workspace_id,
                Utc::now() - ChronoDuration::minutes(5)
            )
            .await
            .unwrap(),
        1
    );
    let recovered = adapter
        .reconcile(w1.workspace_id, &client, "comet:touch:li-crashed")
        .await
        .unwrap();
    assert!(matches!(
        recovered,
        ReconcileOutcome::ConfirmedSent {
            outbound_ids: OutboundIds {
                provider_chat_id: Some(ref cid),
                provider_message_id: Some(ref mid),
                ..
            },
            ..
        } if cid == "chat_crashed_99" && mid == "li_msg_crashed_99"
    ));

    // 5. Owner local disconnect command honors Idempotency-Key replay & intent mismatch.
    let key = Uuid::new_v4().to_string();
    let args = json!({"sender_id": mail_sender, "revoke_remote": false});
    let first = crate::crm::run(
        &db,
        &w1.owner,
        "unipile_account_disconnect",
        args.clone(),
        Some(&key),
    )
    .await
    .unwrap();
    assert_eq!(first["status"], "disconnected");
    let replay = crate::crm::run(
        &db,
        &w1.owner,
        "unipile_account_disconnect",
        args,
        Some(&key),
    )
    .await
    .unwrap();
    assert_eq!(replay, first);
    let mismatch = crate::crm::run(
        &db,
        &w1.owner,
        "unipile_account_disconnect",
        json!({"sender_id": li_sender, "revoke_remote": false}),
        Some(&key),
    )
    .await
    .unwrap_err();
    assert_eq!(
        mismatch.to_string(),
        "Idempotency key belongs to a different intent"
    );
}

#[sqlx::test]
async fn workspace_allowlist_blocks_arbitrary_cross_workspace_and_raw_fallbacks(db: PgPool) {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let ws_a = Uuid::new_v4();
    let ws_b = Uuid::new_v4();
    let ws_c = Uuid::new_v4();

    // 1. Malformed, wildcard, non-Unipile, suffix-bearing, and cross-workspace shared allowlists fail closed.
    for bad_json in [
        "",
        "not json",
        "[]",
        r#"{"*": ["env:UNIPILE_WILDCARD"]}"#,
        &json!({ws_a.to_string(): ["env:DATABASE_URL"]}).to_string(),
        &json!({ws_a.to_string(): ["env:SENDER_KEY"]}).to_string(),
        &json!({ws_a.to_string(): ["env:UNIPILE_ALPHA_API_KEY"]}).to_string(),
        &json!({
            ws_a.to_string(): ["env:UNIPILE_SHARED"],
            ws_b.to_string(): ["env:UNIPILE_SHARED"]
        })
        .to_string(),
    ] {
        assert!(
            WorkspaceCredentialAllowlist::from_json(bad_json).is_err(),
            "allowlist unexpectedly accepted: {bad_json}"
        );
    }

    // 2. Valid per-workspace allowlist: ws_a -> env:UNIPILE_ALPHA, ws_b -> env:UNIPILE_BETA.
    let allowlist = WorkspaceCredentialAllowlist::from_json(
        &json!({
            ws_a.to_string(): ["env:UNIPILE_ALPHA"],
            ws_b.to_string(): ["env:UNIPILE_BETA"]
        })
        .to_string(),
    )
    .unwrap();

    // Sensitive host variables and global fallbacks present in the fake env map must NEVER be read.
    let mut env_map = HashMap::new();
    env_map.insert(
        "DATABASE_URL".to_owned(),
        "postgres://fictional:secret@db.invalid/prod".to_owned(),
    );
    env_map.insert(
        "UNIPILE_DSN".to_owned(),
        "https://api1.unipile.com:13421".to_owned(),
    );
    env_map.insert(
        "UNIPILE_WEBHOOK_SECRET".to_owned(),
        "global-secret-must-not-be-used".to_owned(),
    );
    env_map.insert(
        "UNIPILE_NOTIFY_URL".to_owned(),
        "https://global.example.invalid/notify".to_owned(),
    );
    env_map.insert(
        "UNIPILE_ALPHA".to_owned(),
        "raw-var-must-not-be-used".to_owned(),
    );
    env_map.insert(
        "UNIPILE_BETA_API_KEY".to_owned(),
        "fictional-beta-key".to_owned(),
    );
    env_map.insert(
        "UNIPILE_BETA_DSN".to_owned(),
        "https://api2.unipile.com:13421".to_owned(),
    );

    // Non-provider names, cross-workspace aliases, and unlisted workspaces are rejected BEFORE any env lookup.
    let lookup_calls = AtomicUsize::new(0);
    let tracked_lookup = |k: &str| {
        lookup_calls.fetch_add(1, Ordering::SeqCst);
        env_map.get(k).cloned()
    };
    for (ws, cred_ref) in [
        (ws_a, "env:DATABASE_URL"),
        (ws_a, "env:SENDER_KEY"),
        (ws_a, "env:UNIPILE_BETA"),
        (ws_c, "env:UNIPILE_ALPHA"),
        (ws_a, "env:UNIPILE_UNLISTED"),
    ] {
        assert!(
            UnipileConfig::from_workspace_credential_ref_with_lookup(
                ws,
                cred_ref,
                &allowlist,
                DsnPolicy::ProductionHttpsOnly,
                tracked_lookup,
            )
            .is_err(),
            "should reject ({ws}, {cred_ref})"
        );
    }
    assert_eq!(
        lookup_calls.load(Ordering::SeqCst),
        0,
        "rejected refs must not read any environment variable"
    );

    // 3. No raw `<ALIAS>` fallback: UNIPILE_ALPHA alone is rejected when UNIPILE_ALPHA_API_KEY is unset.
    assert!(
        UnipileConfig::from_workspace_credential_ref_with_lookup(
            ws_a,
            "env:UNIPILE_ALPHA",
            &allowlist,
            DsnPolicy::ProductionHttpsOnly,
            |k| env_map.get(k).cloned(),
        )
        .is_err()
    );

    // 4. No global `UNIPILE_DSN` fallback: UNIPILE_ALPHA_API_KEY without UNIPILE_ALPHA_DSN fails closed.
    env_map.insert(
        "UNIPILE_ALPHA_API_KEY".to_owned(),
        "fictional-alpha-key".to_owned(),
    );
    assert!(
        UnipileConfig::from_workspace_credential_ref_with_lookup(
            ws_a,
            "env:UNIPILE_ALPHA",
            &allowlist,
            DsnPolicy::ProductionHttpsOnly,
            |k| env_map.get(k).cloned(),
        )
        .is_err()
    );

    // 5. Once dedicated UNIPILE_ALPHA_DSN is set, global webhook_secret & notify_url are STILL ignored.
    env_map.insert(
        "UNIPILE_ALPHA_DSN".to_owned(),
        "https://api9.unipile.com:13421".to_owned(),
    );
    let cfg = UnipileConfig::from_workspace_credential_ref_with_lookup(
        ws_a,
        "env:UNIPILE_ALPHA",
        &allowlist,
        DsnPolicy::ProductionHttpsOnly,
        |k| env_map.get(k).cloned(),
    )
    .unwrap();
    assert_eq!(cfg.dsn_base(), "https://api9.unipile.com:13421");
    assert!(cfg.webhook_secret().is_none());
    assert!(cfg.notify_url().is_none());

    // 6. Database + adapter check: resolve_sender_client and UnipileOutboundAdapter reject non-provider
    //    names and cross-workspace aliases BEFORE any network call.
    let mock = MockUnipile::start().await;
    mock.add_email_account_with_mailbox("acc_mail_allow", "desk@example.invalid", "OK");
    let client = mock.client();

    let w1 = TestWorkspace::new(&db).await;
    let w2 = TestWorkspace::new(&db).await;
    let non_provider_sender = w1
        .create_unipile_sender("email", "bad@example.invalid", Some("env:DATABASE_URL"))
        .await;
    let cross_ws_sender = w1
        .create_unipile_sender("email", "desk@example.invalid", Some("env:UNIPILE_W2_ONLY"))
        .await;
    let db_allowlist = WorkspaceCredentialAllowlist::from_json(
        &json!({
            w1.workspace_id.to_string(): ["env:UNIPILE_W1_ONLY"],
            w2.workspace_id.to_string(): ["env:UNIPILE_W2_ONLY"]
        })
        .to_string(),
    )
    .unwrap();

    assert!(
        resolve_sender_client(
            &db,
            w1.workspace_id,
            non_provider_sender,
            &db_allowlist,
            DsnPolicy::LoopbackHttpOnly,
        )
        .await
        .is_err()
    );
    assert!(
        resolve_sender_client(
            &db,
            w1.workspace_id,
            cross_ws_sender,
            &db_allowlist,
            DsnPolicy::LoopbackHttpOnly,
        )
        .await
        .is_err()
    );

    // Outbound adapter with explicit allowlist rejects both with ZERO HTTP calls.
    let gated_adapter =
        UnipileOutboundAdapter::new(db.clone(), LiveDeliveryGate::SimulatedLoopbackOnly)
            .with_allowlist(db_allowlist);
    for (corr, sid, addr, expected_code) in [
        (
            "corr-non-provider",
            non_provider_sender,
            "bad@example.invalid",
            "credential_ref_not_unipile_alias",
        ),
        (
            "corr-cross-ws",
            cross_ws_sender,
            "desk@example.invalid",
            "credential_ref_not_allowlisted",
        ),
    ] {
        let out = gated_adapter
            .deliver(
                w1.workspace_id,
                &client,
                OutboundRequest {
                    correlation_id: corr.into(),
                    sender_id: sid,
                    action_id: None,
                    payload: OutboundPayload::Email(EmailMessage {
                        to_email: addr.into(),
                        to_name: None,
                        subject: "Blocked".into(),
                        body: "Must not send.".into(),
                        reply_to_message_id: None,
                        from_alias: None,
                        extra_headers: vec![],
                    }),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(out, DeliveryOutcome::PermanentFailure { ref code, .. } if code == expected_code),
            "unexpected outcome for {corr}: {out:?}"
        );
    }
    assert_eq!(mock.send_call_count(), 0);
}

#[sqlx::test]
async fn authoritative_binding_evidence_and_sender_identity_verification(db: PgPool) {
    let mock = MockUnipile::start().await;
    // Account with matching mailbox email.
    mock.add_email_account_with_mailbox("acc_alice_mail", "alice@example.invalid", "OK");
    // Account whose display name spoofs alice@example.invalid, but verified connection_params.mail.username is bob@example.invalid!
    mock.state.lock().unwrap().accounts.insert(
        "acc_bob_spoof".into(),
        json!({
            "object": "Account",
            "id": "acc_bob_spoof",
            "type": "GOOGLE_OAUTH",
            "name": "alice@example.invalid",
            "sources": [{"id": "mb_bob", "status": "OK"}],
            "connection_params": {"mail": {"id": "mb_bob", "username": "bob@example.invalid"}}
        }),
    );
    // Account missing verified mailbox evidence in connection_params altogether.
    mock.state.lock().unwrap().accounts.insert(
        "acc_no_mailbox".into(),
        json!({
            "object": "Account",
            "id": "acc_no_mailbox",
            "type": "GOOGLE_OAUTH",
            "name": "alice@example.invalid",
            "sources": [{"id": "mb_none", "status": "OK"}],
            "connection_params": {}
        }),
    );
    // LinkedIn accounts: matching slug, mismatched slug (with spoofed display name), missing identity, and matching provider_id.
    mock.add_linkedin_account_with_identity(
        "acc_li_match",
        "ACoFictionalOwner01",
        "fictional-alice",
        "OK",
        &[],
    );
    mock.state.lock().unwrap().accounts.insert(
        "acc_li_wrong_slug".into(),
        json!({
            "object": "Account",
            "id": "acc_li_wrong_slug",
            "type": "LINKEDIN",
            "name": "fictional-alice",
            "sources": [{"id": "li_wrong", "status": "OK"}],
            "connection_params": {"im": {"id": "ACoSomeoneElse99", "publicIdentifier": "someone-else"}}
        }),
    );
    mock.state.lock().unwrap().accounts.insert(
        "acc_li_no_identity".into(),
        json!({
            "object": "Account",
            "id": "acc_li_no_identity",
            "type": "LINKEDIN",
            "name": "fictional-alice",
            "sources": [{"id": "li_none", "status": "OK"}],
            "connection_params": {"im": {}}
        }),
    );

    let client = mock.client();
    let w = TestWorkspace::new(&db).await;
    let alice_sender = w
        .create_unipile_sender("email", "alice@example.invalid", Some("env:UNIPILE_ALICE"))
        .await;
    let li_slug_sender = w
        .create_unipile_sender(
            "linkedin",
            "https://www.linkedin.com/in/fictional-alice/",
            Some("env:UNIPILE_ALICE_LI"),
        )
        .await;
    let li_pid_sender = w
        .create_unipile_sender(
            "linkedin",
            "ACoFictionalOwner01",
            Some("env:UNIPILE_ALICE_PID"),
        )
        .await;

    // 1. start_connect NEVER exposes state_token in its returned struct; only Unipile receives it.
    let started = UnipileAccountService::start_connect(
        &db,
        &client,
        w.workspace_id,
        w.owner.id,
        alice_sender,
        ConnectStartOptions::default(),
    )
    .await
    .unwrap();
    let started_json = serde_json::to_value(&started).unwrap();
    assert!(started_json.get("state_token").is_none());
    let alice_state = mock.last_hosted_link_state_token();

    // 2. Arbitrary owner-supplied provider_account_id via /api/command `unipile_connect_complete`
    //    is REJECTED before any network call, even for a compatible email account with matching mailbox!
    let get_calls_before = mock.get_account_call_count();
    let arbitrary_err = crate::crm::run(
        &db,
        &w.owner,
        "unipile_connect_complete",
        json!({
            "sender_id": alice_sender,
            "state_token": alice_state,
            "provider_account_id": "acc_alice_mail"
        }),
        Some(&Uuid::new_v4().to_string()),
    )
    .await
    .unwrap_err();
    assert!(
        arbitrary_err
            .to_string()
            .contains("Authoritative signed Hosted Auth callback proof"),
        "{arbitrary_err}"
    );
    assert_eq!(mock.get_account_call_count(), get_calls_before);

    // 3. Forged/wrong signature is rejected BEFORE any GET /api/v1/accounts call.
    let (valid_body, valid_sig, now) =
        MockUnipile::signed_notify_envelope("CREATION_SUCCESS", "acc_alice_mail", &alice_state);
    let bad_sig = sign_webhook("wrong-fictional-secret", now.timestamp(), &valid_body);
    assert!(
        UnipileAccountService::handle_signed_hosted_auth_notify(
            &db,
            &client,
            Some(w.workspace_id),
            Some(alice_sender),
            Some(w.owner.id),
            Some("acc_alice_mail"),
            &bad_sig,
            &valid_body,
            now,
            300,
        )
        .await
        .is_err()
    );
    assert_eq!(mock.get_account_call_count(), get_calls_before);

    // Client without webhook_secret fails closed before any network call.
    let no_secret_client = UnipileClient::new(
        UnipileConfig::loopback_for_testing(&mock.base_url, MOCK_API_KEY, None).unwrap(),
    )
    .unwrap();
    assert!(
        UnipileAccountService::handle_signed_hosted_auth_notify(
            &db,
            &no_secret_client,
            Some(w.workspace_id),
            Some(alice_sender),
            Some(w.owner.id),
            None,
            &valid_sig,
            &valid_body,
            now,
            300,
        )
        .await
        .is_err()
    );
    assert_eq!(mock.get_account_call_count(), get_calls_before);

    // 4. Mismatched verified mailbox email (even with spoofed display name) and missing mailbox
    //    evidence are both rejected by handle_hosted_auth_notify without consuming the session.
    let spoof_err = UnipileAccountService::handle_hosted_auth_notify(
        &db,
        &client,
        &HostedAuthNotifyPayload {
            status: "CREATION_SUCCESS".into(),
            account_id: "acc_bob_spoof".into(),
            name: alice_state.clone(),
        },
    )
    .await
    .unwrap_err();
    assert!(
        spoof_err.to_string().contains("mailbox identity"),
        "{spoof_err}"
    );
    let missing_mb_err = UnipileAccountService::handle_hosted_auth_notify(
        &db,
        &client,
        &HostedAuthNotifyPayload {
            status: "CREATION_SUCCESS".into(),
            account_id: "acc_no_mailbox".into(),
            name: alice_state.clone(),
        },
    )
    .await
    .unwrap_err();
    assert!(
        missing_mb_err
            .to_string()
            .contains("verified mailbox email"),
        "{missing_mb_err}"
    );

    // 5. Verified matching mailbox succeeds via `handle_hosted_auth_notify` (existing callback contract).
    let bound_alice = UnipileAccountService::handle_hosted_auth_notify(
        &db,
        &client,
        &HostedAuthNotifyPayload {
            status: "CREATION_SUCCESS".into(),
            account_id: "acc_alice_mail".into(),
            name: alice_state,
        },
    )
    .await
    .unwrap();
    assert_eq!(bound_alice.provider_account_id, "acc_alice_mail");
    assert_eq!(
        bound_alice.capabilities["verified_identity"],
        "alice@example.invalid"
    );

    // 6. If the owner later changes sender_accounts.address without reconnecting, readiness flags
    //    `sender_identity_mismatch`, delivery is refused with zero HTTP calls, and sync fails closed.
    crate::crm::run(
        &db,
        &w.owner,
        "sender_save",
        json!({"id": alice_sender, "version": 1, "address": "carol@example.invalid"}),
        Some(&Uuid::new_v4().to_string()),
    )
    .await
    .unwrap();
    let adapter = UnipileOutboundAdapter::new(db.clone(), LiveDeliveryGate::SimulatedLoopbackOnly);
    let drifted = adapter
        .inspect_readiness(w.workspace_id, alice_sender)
        .await
        .unwrap();
    assert!(!drifted.account_ready);
    assert!(
        drifted
            .blockers
            .contains(&"sender_identity_mismatch".into())
    );

    let drift_send = adapter
        .deliver(
            w.workspace_id,
            &client,
            OutboundRequest {
                correlation_id: "corr-drift-blocked".into(),
                sender_id: alice_sender,
                action_id: None,
                payload: OutboundPayload::Email(EmailMessage {
                    to_email: "robin@example.invalid".into(),
                    to_name: None,
                    subject: "Drifted".into(),
                    body: "Must not send from mismatched mailbox.".into(),
                    reply_to_message_id: None,
                    from_alias: None,
                    extra_headers: vec![],
                }),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        drift_send,
        DeliveryOutcome::Disconnected { ref code, .. } if code == "sender_identity_mismatch"
    ));
    assert_eq!(mock.send_call_count(), 0);
    assert!(
        UnipileAccountService::sync_account(&db, &client, w.workspace_id, w.owner.id, alice_sender)
            .await
            .is_err()
    );
    let after_drift_sync = sqlx::query_as::<_, UnipileAccountRecord>(
        "SELECT * FROM unipile_accounts WHERE workspace_id=$1 AND sender_id=$2",
    )
    .bind(w.workspace_id)
    .bind(alice_sender)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(after_drift_sync.status, "credentials_required");
    assert_eq!(
        after_drift_sync.last_error_code.as_deref(),
        Some("sender_identity_mismatch")
    );
    assert!(
        after_drift_sync
            .capabilities
            .get("verified_identity")
            .is_none()
    );
    assert_eq!(after_drift_sync.capabilities["identity_mismatch"], true);

    // 7. LinkedIn identity verification (publicIdentifier for slug/URL senders, im.id for provider_id senders).
    UnipileAccountService::start_connect(
        &db,
        &client,
        w.workspace_id,
        w.owner.id,
        li_slug_sender,
        ConnectStartOptions::default(),
    )
    .await
    .unwrap();
    let li_slug_state = mock.last_hosted_link_state_token();
    for bad_li in ["acc_li_wrong_slug", "acc_li_no_identity"] {
        assert!(
            UnipileAccountService::handle_hosted_auth_notify(
                &db,
                &client,
                &HostedAuthNotifyPayload {
                    status: "CREATION_SUCCESS".into(),
                    account_id: bad_li.into(),
                    name: li_slug_state.clone(),
                },
            )
            .await
            .is_err(),
            "should reject LinkedIn account {bad_li}"
        );
    }
    let li_bound = UnipileAccountService::handle_hosted_auth_notify(
        &db,
        &client,
        &HostedAuthNotifyPayload {
            status: "CREATION_SUCCESS".into(),
            account_id: "acc_li_match".into(),
            name: li_slug_state,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        li_bound.capabilities["verified_identity"],
        "fictional-alice"
    );

    // Provider-id LinkedIn sender matches `connection_params.im.id` strictly.
    UnipileAccountService::disconnect_account(
        &db,
        None,
        w.workspace_id,
        w.owner.id,
        li_slug_sender,
        false,
        false,
    )
    .await
    .unwrap();
    mock.add_linkedin_account_with_identity(
        "acc_li_pid_match",
        "ACoFictionalOwner01",
        "other-slug",
        "OK",
        &[],
    );
    UnipileAccountService::start_connect(
        &db,
        &client,
        w.workspace_id,
        w.owner.id,
        li_pid_sender,
        ConnectStartOptions::default(),
    )
    .await
    .unwrap();
    let li_pid_state = mock.last_hosted_link_state_token();
    assert!(
        UnipileAccountService::handle_hosted_auth_notify(
            &db,
            &client,
            &HostedAuthNotifyPayload {
                status: "CREATION_SUCCESS".into(),
                account_id: "acc_li_wrong_slug".into(),
                name: li_pid_state.clone(),
            },
        )
        .await
        .is_err()
    );
    let li_pid_bound = UnipileAccountService::handle_hosted_auth_notify(
        &db,
        &client,
        &HostedAuthNotifyPayload {
            status: "CREATION_SUCCESS".into(),
            account_id: "acc_li_pid_match".into(),
            name: li_pid_state,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        li_pid_bound.capabilities["verified_identity"],
        "ACoFictionalOwner01"
    );

    // 8. End-to-end signed callback resolution via per-workspace allowlist:
    //    rejects unallowlisted workspace and bad signature BEFORE any GET /api/v1/accounts call,
    //    then completes cleanly with the allowlisted alias's dedicated secrets.
    let cb_sender = w
        .create_unipile_sender("email", "cb@example.invalid", Some("env:UNIPILE_CB_TEST"))
        .await;
    mock.add_email_account_with_mailbox("acc_cb_mail", "cb@example.invalid", "OK");
    UnipileAccountService::start_connect(
        &db,
        &client,
        w.workspace_id,
        w.owner.id,
        cb_sender,
        ConnectStartOptions::default(),
    )
    .await
    .unwrap();
    let cb_state = mock.last_hosted_link_state_token();
    let (cb_body, cb_sig, now) =
        MockUnipile::signed_notify_envelope("CREATION_SUCCESS", "acc_cb_mail", &cb_state);
    let mut cb_env = HashMap::new();
    cb_env.insert(
        "UNIPILE_CB_TEST_API_KEY".to_owned(),
        MOCK_API_KEY.to_owned(),
    );
    cb_env.insert("UNIPILE_CB_TEST_DSN".to_owned(), mock.base_url.clone());
    cb_env.insert(
        "UNIPILE_CB_TEST_WEBHOOK_SECRET".to_owned(),
        MOCK_WEBHOOK_SECRET.to_owned(),
    );

    let empty_allowlist = WorkspaceCredentialAllowlist::from_json("{}").unwrap();
    let calls_before_cb = mock.get_account_call_count();
    assert!(
        UnipileAccountService::handle_signed_hosted_auth_notify_with_allowlist_and_lookup(
            &db,
            &empty_allowlist,
            DsnPolicy::LoopbackHttpOnly,
            &cb_sig,
            &cb_body,
            now,
            300,
            |k| cb_env.get(k).cloned(),
        )
        .await
        .is_err()
    );
    let valid_allowlist = WorkspaceCredentialAllowlist::from_json(
        &json!({w.workspace_id.to_string(): ["env:UNIPILE_CB_TEST"]}).to_string(),
    )
    .unwrap();
    let forged_sig = sign_webhook("forged-secret", now.timestamp(), &cb_body);
    assert!(
        UnipileAccountService::handle_signed_hosted_auth_notify_with_allowlist_and_lookup(
            &db,
            &valid_allowlist,
            DsnPolicy::LoopbackHttpOnly,
            &forged_sig,
            &cb_body,
            now,
            300,
            |k| cb_env.get(k).cloned(),
        )
        .await
        .is_err()
    );
    assert_eq!(
        mock.get_account_call_count(),
        calls_before_cb,
        "unallowlisted and forged callbacks must not call Unipile"
    );
    let cb_bound =
        UnipileAccountService::handle_signed_hosted_auth_notify_with_allowlist_and_lookup(
            &db,
            &valid_allowlist,
            DsnPolicy::LoopbackHttpOnly,
            &cb_sig,
            &cb_body,
            now,
            300,
            |k| cb_env.get(k).cloned(),
        )
        .await
        .unwrap();
    assert_eq!(cb_bound.provider_account_id, "acc_cb_mail");
    assert_eq!(
        cb_bound.capabilities["verified_identity"],
        "cb@example.invalid"
    );
}

async fn seed_approved_plan_for_sender(
    db: &PgPool,
    workspace_id: Uuid,
    owner_id: Uuid,
    sender_id: Uuid,
    channel: &str,
    recipient: &str,
) -> (Uuid, i64) {
    let contact_id: Uuid = sqlx::query_scalar(
        "INSERT INTO contacts(workspace_id,name,email) VALUES($1,'Fictional Prospect',$2) RETURNING id",
    )
    .bind(workspace_id)
    .bind(format!("prospect-{}@example.invalid", Uuid::new_v4().simple()))
    .fetch_one(db)
    .await
    .unwrap();
    let audience_id: Uuid = sqlx::query_scalar(
        "INSERT INTO audiences(workspace_id,name) VALUES($1,'Fictional Audience') RETURNING id",
    )
    .bind(workspace_id)
    .fetch_one(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO audience_members(workspace_id,audience_id,contact_id) VALUES($1,$2,$3)",
    )
    .bind(workspace_id)
    .bind(audience_id)
    .bind(contact_id)
    .execute(db)
    .await
    .unwrap();
    let campaign_id: Uuid = sqlx::query_scalar(
        "INSERT INTO campaigns(workspace_id,audience_id,name,status) VALUES($1,$2,'Fictional Campaign','active') RETURNING id",
    )
    .bind(workspace_id)
    .bind(audience_id)
    .fetch_one(db)
    .await
    .unwrap();
    let plan_id: Uuid = sqlx::query_scalar(
        "INSERT INTO outreach_plans(workspace_id,campaign_id,audience_id,contact_id,actor_id,contact_version) VALUES($1,$2,$3,$4,$5,1) RETURNING id",
    )
    .bind(workspace_id)
    .bind(campaign_id)
    .bind(audience_id)
    .bind(contact_id)
    .bind(owner_id)
    .fetch_one(db)
    .await
    .unwrap();
    let subject = if channel == "email" {
        "Fictional Subject"
    } else {
        ""
    };
    sqlx::query(
        "INSERT INTO plan_touches(workspace_id,plan_id,contact_id,channel,sender_id,recipient,subject,body,due_at) VALUES($1,$2,$3,$4,$5,$6,$7,'Fictional body',now())",
    )
    .bind(workspace_id)
    .bind(plan_id)
    .bind(contact_id)
    .bind(channel)
    .bind(sender_id)
    .bind(recipient)
    .bind(subject)
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO plan_versions(workspace_id,id,version,actor_id,snapshot) VALUES($1,$2,1,$3,$4)",
    )
    .bind(workspace_id)
    .bind(plan_id)
    .bind(owner_id)
    .bind(json!({"id": plan_id, "version": 1}))
    .execute(db)
    .await
    .unwrap();
    let decision_id: i64 = sqlx::query_scalar(
        "INSERT INTO plan_decisions(workspace_id,plan_id,plan_version,actor_id,approved) VALUES($1,$2,1,$3,true) RETURNING id",
    )
    .bind(workspace_id)
    .bind(plan_id)
    .bind(owner_id)
    .fetch_one(db)
    .await
    .unwrap();
    (plan_id, decision_id)
}

#[sqlx::test]
async fn sync_identity_drift_fails_closed_invalidating_readiness_and_approvals(db: PgPool) {
    let mock = MockUnipile::start().await;
    mock.add_email_account_with_mailbox("acc_mail_drift", "alice@example.invalid", "OK");
    mock.add_linkedin_account_with_identity(
        "acc_li_drift",
        "ACoFictionalDrift01",
        "fictional-li-drift",
        "OK",
        &[],
    );
    let client = mock.client();

    let w = TestWorkspace::new(&db).await;
    let email_sender = w
        .create_unipile_sender("email", "alice@example.invalid", Some("env:UNIPILE_DRIFT"))
        .await;
    let li_sender = w
        .create_unipile_sender(
            "linkedin",
            "fictional-li-drift",
            Some("env:UNIPILE_DRIFT_LI"),
        )
        .await;
    w.connect_sender(&mock, &client, email_sender, "acc_mail_drift")
        .await;
    w.connect_sender(&mock, &client, li_sender, "acc_li_drift")
        .await;

    let adapter = UnipileOutboundAdapter::new(db.clone(), LiveDeliveryGate::SimulatedLoopbackOnly);
    let initial_readiness = adapter
        .inspect_readiness(w.workspace_id, email_sender)
        .await
        .unwrap();
    assert_eq!(initial_readiness.connection_status, "connected");
    assert!(initial_readiness.account_ready);

    // Seed an approved plan referencing the connected email sender.
    let (email_plan_id, email_decision_id) = seed_approved_plan_for_sender(
        &db,
        w.workspace_id,
        w.owner.id,
        email_sender,
        "email",
        "robin@example.invalid",
    )
    .await;

    // 1. Remote Unipile mailbox silently switches to a different mailbox while keeping status=OK
    //    and even spoofing the old display name; sender_accounts.address is unchanged.
    mock.state.lock().unwrap().accounts.insert(
        "acc_mail_drift".into(),
        json!({
            "object": "Account",
            "id": "acc_mail_drift",
            "type": "GOOGLE_OAUTH",
            "name": "alice@example.invalid",
            "sources": [{"id": "acc_mail_drift_mail", "status": "OK"}],
            "connection_params": {"mail": {"id": "acc_mail_drift_mb", "username": "different@example.invalid"}}
        }),
    );

    let err =
        UnipileAccountService::sync_account(&db, &client, w.workspace_id, w.owner.id, email_sender)
            .await
            .unwrap_err();
    assert!(err.to_string().contains("mailbox identity"), "{err}");

    // Account row must NOT stay `ok` or retain the old verified identity.
    let drifted_row = sqlx::query_as::<_, UnipileAccountRecord>(
        "SELECT * FROM unipile_accounts WHERE workspace_id=$1 AND sender_id=$2",
    )
    .bind(w.workspace_id)
    .bind(email_sender)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(drifted_row.status, "credentials_required");
    assert_eq!(
        drifted_row.last_error_code.as_deref(),
        Some("sender_identity_mismatch")
    );
    assert!(drifted_row.last_error_detail.is_some());
    assert!(drifted_row.capabilities.get("verified_identity").is_none());
    assert!(drifted_row.capabilities.get("mailbox_hint").is_none());
    assert_eq!(drifted_row.capabilities["identity_mismatch"], true);
    assert!(
        !drifted_row
            .capabilities
            .to_string()
            .contains("alice@example.invalid")
    );

    // Readiness (both adapter and MCP sender_list) must be invalidated immediately.
    let readiness = adapter
        .inspect_readiness(w.workspace_id, email_sender)
        .await
        .unwrap();
    assert_eq!(readiness.connection_status, "reconnect_required");
    assert!(!readiness.account_ready);
    assert!(!readiness.ready_for_delivery);
    assert!(
        readiness
            .blockers
            .contains(&"account_credentials_required".into())
    );
    assert!(
        readiness
            .blockers
            .contains(&"sender_identity_mismatch".into())
    );

    let mcp_list = crate::crm::run(&db, &w.agent, "sender_list", json!({}), None)
        .await
        .unwrap();
    let mcp_sender = mcp_list["senders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == email_sender.to_string())
        .unwrap();
    assert_eq!(mcp_sender["connection_status"], "reconnect_required");
    assert_eq!(mcp_sender["account_ready"], false);
    assert_eq!(mcp_sender["ready_for_delivery"], false);
    assert!(
        mcp_sender["blockers"]
            .as_array()
            .unwrap()
            .contains(&json!("sender_identity_mismatch"))
    );

    // Delivery fails closed with zero HTTP calls.
    let blocked = adapter
        .deliver(
            w.workspace_id,
            &client,
            OutboundRequest {
                correlation_id: "corr-sync-drift-mail".into(),
                sender_id: email_sender,
                action_id: None,
                payload: OutboundPayload::Email(EmailMessage {
                    to_email: "robin@example.invalid".into(),
                    to_name: None,
                    subject: "Must fail closed".into(),
                    body: "Should never dispatch after mailbox identity drift.".into(),
                    reply_to_message_id: None,
                    from_alias: None,
                    extra_headers: vec![],
                }),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        blocked,
        DeliveryOutcome::Disconnected {
            account_status: AccountStatus::CredentialsRequired,
            ref code,
            ..
        } if code == "sender_identity_mismatch"
    ));
    assert_eq!(mock.send_call_count(), 0);

    // Approved plan referencing this sender must be invalidated with an audit event.
    let (inv_at, inv_reason): (Option<DateTime<Utc>>, Option<String>) = sqlx::query_as(
        "SELECT invalidated_at,invalidated_reason FROM plan_decisions WHERE workspace_id=$1 AND id=$2",
    )
    .bind(w.workspace_id)
    .bind(email_decision_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(inv_at.is_some());
    assert_eq!(
        inv_reason.as_deref(),
        Some("sender identity mismatch at Unipile")
    );

    let inv_events: Vec<Value> = sqlx::query_scalar(
        "SELECT detail FROM events WHERE workspace_id=$1 AND kind='plan.approval_invalidated'",
    )
    .bind(w.workspace_id)
    .fetch_all(&db)
    .await
    .unwrap();
    assert!(inv_events.iter().any(|d| {
        d["id"] == email_plan_id.to_string() && d["reason"] == "sender identity mismatch at Unipile"
    }));

    let sync_events: Vec<Value> = sqlx::query_scalar(
        "SELECT detail FROM events WHERE workspace_id=$1 AND kind='unipile.account_synced'",
    )
    .bind(w.workspace_id)
    .fetch_all(&db)
    .await
    .unwrap();
    assert!(sync_events.iter().any(|d| {
        d["sender_id"] == email_sender.to_string()
            && d["status"] == "credentials_required"
            && d["error_code"] == "sender_identity_mismatch"
    }));

    // Unsolicited AccountStatus OK webhook cannot silently clear an identity mismatch.
    let after_webhook = UnipileAccountService::apply_account_status_webhook(
        &db,
        &AccountStatusWebhook {
            account_id: "acc_mail_drift".into(),
            status: "OK".into(),
            account_type: None,
            name: None,
        },
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(after_webhook.status, "credentials_required");
    assert_eq!(after_webhook.capabilities["identity_mismatch"], true);
    assert!(
        !adapter
            .inspect_readiness(w.workspace_id, email_sender)
            .await
            .unwrap()
            .account_ready
    );

    // Restoring the verified matching mailbox and syncing recovers status=ok,
    // while keeping the previously voided approval permanently invalidated.
    mock.add_email_account_with_mailbox("acc_mail_drift", "alice@example.invalid", "OK");
    let recovered =
        UnipileAccountService::sync_account(&db, &client, w.workspace_id, w.owner.id, email_sender)
            .await
            .unwrap();
    assert_eq!(recovered.status, "ok");
    assert!(recovered.last_error_code.is_none());
    assert!(recovered.last_error_detail.is_none());
    assert_eq!(
        recovered.capabilities["verified_identity"],
        "alice@example.invalid"
    );
    assert!(recovered.capabilities.get("identity_mismatch").is_none());
    assert!(
        adapter
            .inspect_readiness(w.workspace_id, email_sender)
            .await
            .unwrap()
            .account_ready
    );
    let still_invalidated: Option<DateTime<Utc>> = sqlx::query_scalar(
        "SELECT invalidated_at FROM plan_decisions WHERE workspace_id=$1 AND id=$2",
    )
    .bind(w.workspace_id)
    .bind(email_decision_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(still_invalidated.is_some());

    // 2. Remote account type mismatch during sync also fails closed and invalidates approvals.
    let (_type_plan_id, type_decision_id) = seed_approved_plan_for_sender(
        &db,
        w.workspace_id,
        w.owner.id,
        email_sender,
        "email",
        "robin2@example.invalid",
    )
    .await;
    mock.add_linkedin_account_with_identity(
        "acc_mail_drift",
        "ACoFictionalWrongType",
        "wrong-type-slug",
        "OK",
        &[],
    );
    let type_err =
        UnipileAccountService::sync_account(&db, &client, w.workspace_id, w.owner.id, email_sender)
            .await
            .unwrap_err();
    assert!(
        type_err
            .to_string()
            .contains("does not match sender channel"),
        "{type_err}"
    );
    let type_row = sqlx::query_as::<_, UnipileAccountRecord>(
        "SELECT * FROM unipile_accounts WHERE workspace_id=$1 AND sender_id=$2",
    )
    .bind(w.workspace_id)
    .bind(email_sender)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(type_row.status, "credentials_required");
    assert_eq!(type_row.provider_type, "LINKEDIN");
    assert_eq!(
        type_row.last_error_code.as_deref(),
        Some("provider_type_channel_mismatch")
    );
    assert!(type_row.capabilities.get("verified_identity").is_none());
    let type_readiness = adapter
        .inspect_readiness(w.workspace_id, email_sender)
        .await
        .unwrap();
    assert!(!type_readiness.account_ready);
    assert!(
        type_readiness
            .blockers
            .contains(&"provider_type_channel_mismatch".into())
    );
    let type_blocked = adapter
        .deliver(
            w.workspace_id,
            &client,
            OutboundRequest {
                correlation_id: "corr-sync-type-mismatch".into(),
                sender_id: email_sender,
                action_id: None,
                payload: OutboundPayload::Email(EmailMessage {
                    to_email: "robin2@example.invalid".into(),
                    to_name: None,
                    subject: "Blocked".into(),
                    body: "Must not send on mismatched provider type.".into(),
                    reply_to_message_id: None,
                    from_alias: None,
                    extra_headers: vec![],
                }),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        type_blocked,
        DeliveryOutcome::Disconnected {
            account_status: AccountStatus::CredentialsRequired,
            ref code,
            ..
        } if code == "provider_type_channel_mismatch"
    ));
    assert_eq!(mock.send_call_count(), 0);
    let type_inv_reason: Option<String> = sqlx::query_scalar(
        "SELECT invalidated_reason FROM plan_decisions WHERE workspace_id=$1 AND id=$2",
    )
    .bind(w.workspace_id)
    .bind(type_decision_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(
        type_inv_reason.as_deref(),
        Some("sender account type mismatch at Unipile")
    );

    // 3. LinkedIn remote publicIdentifier drift during sync also fails closed and voids approvals.
    let (_li_plan_id, li_decision_id) = seed_approved_plan_for_sender(
        &db,
        w.workspace_id,
        w.owner.id,
        li_sender,
        "linkedin",
        "ACoFictionalRecipient01",
    )
    .await;
    mock.add_linkedin_account_with_identity(
        "acc_li_drift",
        "ACoFictionalDrift01",
        "different-li-identity",
        "OK",
        &[],
    );
    assert!(
        UnipileAccountService::sync_account(&db, &client, w.workspace_id, w.owner.id, li_sender)
            .await
            .is_err()
    );
    let li_row = sqlx::query_as::<_, UnipileAccountRecord>(
        "SELECT * FROM unipile_accounts WHERE workspace_id=$1 AND sender_id=$2",
    )
    .bind(w.workspace_id)
    .bind(li_sender)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(li_row.status, "credentials_required");
    assert_eq!(
        li_row.last_error_code.as_deref(),
        Some("sender_identity_mismatch")
    );
    assert!(li_row.capabilities.get("verified_identity").is_none());
    assert_eq!(li_row.capabilities["identity_mismatch"], true);
    let li_readiness = adapter
        .inspect_readiness(w.workspace_id, li_sender)
        .await
        .unwrap();
    assert_eq!(li_readiness.connection_status, "reconnect_required");
    assert!(!li_readiness.account_ready);
    assert!(
        li_readiness
            .blockers
            .contains(&"sender_identity_mismatch".into())
    );
    let li_blocked = adapter
        .deliver(
            w.workspace_id,
            &client,
            OutboundRequest {
                correlation_id: "corr-sync-drift-li".into(),
                sender_id: li_sender,
                action_id: None,
                payload: OutboundPayload::LinkedinMessage(LinkedinMessage {
                    recipient: "ACoFictionalRecipient01".into(),
                    body: "Must not send after LinkedIn identity drift.".into(),
                    existing_chat_id: None,
                }),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        li_blocked,
        DeliveryOutcome::Disconnected {
            account_status: AccountStatus::CredentialsRequired,
            ref code,
            ..
        } if code == "sender_identity_mismatch"
    ));
    assert_eq!(mock.send_call_count(), 0);
    let li_inv_reason: Option<String> = sqlx::query_scalar(
        "SELECT invalidated_reason FROM plan_decisions WHERE workspace_id=$1 AND id=$2",
    )
    .bind(w.workspace_id)
    .bind(li_decision_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(
        li_inv_reason.as_deref(),
        Some("sender identity mismatch at Unipile")
    );
}
