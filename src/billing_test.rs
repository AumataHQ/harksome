//! Unit and PostgreSQL integration tests for Harksome's Stripe test/live billing client,
//! webhook signature verification, mode isolation, over-limit transitions, and durable
//! subscription state machine.
//!
//! All API keys, webhook secrets, prices, emails, and Stripe IDs are strictly fictional.

use super::*;
use axum::{
    extract::{Path, Query},
    routing::get,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

const TEST_STRIPE_KEY: &str = "sk_test_fictional_comet_billing_key_01";
const TEST_WEBHOOK_SECRET: &str = "whsec_fictional_comet_webhook_secret_01";
const TEST_WEBHOOK_SECRET_ALT: &str = "whsec_fictional_comet_webhook_secret_02";
const TEST_STARTER_PRICE: &str = "price_test_comet_starter_01";
const TEST_AGENCY_PRICE: &str = "price_test_comet_agency_01";
const TEST_RAILWAY_DOMAIN: &str = "comet-billing.example.invalid";

const LIVE_STRIPE_KEY: &str = "sk_live_fictional_harksome_billing_key_01";
const LIVE_WEBHOOK_SECRET: &str = "whsec_fictional_harksome_live_webhook_01";
const LIVE_STARTER_PRICE: &str = "price_live_harksome_starter_01";
const LIVE_AGENCY_PRICE: &str = "price_live_harksome_agency_01";

fn sign_stripe_v1(secret: &str, timestamp: i64, raw_body: &[u8]) -> String {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(raw_body);
    hex::encode(mac.finalize().into_bytes())
}

fn stripe_signature_header(secret: &str, timestamp: i64, raw_body: &[u8]) -> String {
    format!(
        "t={timestamp},v1={}",
        sign_stripe_v1(secret, timestamp, raw_body)
    )
}

#[derive(Clone, Debug)]
struct RecordedCall {
    method: String,
    path: String,
    idempotency_key: Option<String>,
    form: HashMap<String, String>,
}

#[derive(Default)]
struct MockStripeState {
    calls: Vec<RecordedCall>,
    customer_by_idem: HashMap<String, String>,
    next_customer: usize,
    next_session: usize,
    next_portal: usize,
    remote_subscriptions: HashMap<String, Vec<Value>>,
    remote_subscription_pages: HashMap<String, Vec<Vec<Value>>>,
    session_statuses: HashMap<String, String>,
    expected_api_key: Option<String>,
    live_mode: bool,
    force_live_response: bool,
    override_livemode: Option<bool>,
    override_session_id: Option<String>,
    override_checkout_url: Option<String>,
    override_portal_url: Option<String>,
    force_http_error: Option<(u16, String)>,
}

impl MockStripeState {
    fn response_livemode(&self) -> bool {
        if let Some(ov) = self.override_livemode {
            ov
        } else if self.force_live_response {
            true
        } else {
            self.live_mode
        }
    }

    fn expected_key(&self) -> &str {
        self.expected_api_key.as_deref().unwrap_or(TEST_STRIPE_KEY)
    }
}

struct MockStripeServer {
    base_url: String,
    state: Arc<Mutex<MockStripeState>>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for MockStripeServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl MockStripeServer {
    async fn start() -> Self {
        Self::start_with_state(MockStripeState::default()).await
    }

    async fn start_live() -> Self {
        Self::start_with_state(MockStripeState {
            expected_api_key: Some(LIVE_STRIPE_KEY.to_owned()),
            live_mode: true,
            ..Default::default()
        })
        .await
    }

    async fn start_with_state(initial: MockStripeState) -> Self {
        let state = Arc::new(Mutex::new(initial));
        let app = Router::new()
            .route("/v1/customers", post(mock_create_customer))
            .route("/v1/subscriptions", get(mock_list_subscriptions))
            .route("/v1/checkout/sessions", post(mock_create_checkout))
            .route("/v1/checkout/sessions/{id}", get(mock_get_checkout))
            .route(
                "/v1/checkout/sessions/{id}/expire",
                post(mock_expire_checkout),
            )
            .route("/v1/billing_portal/sessions", post(mock_create_portal))
            .with_state(Arc::clone(&state));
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

    fn config(&self, railway_domain: Option<&str>) -> StripeConfig {
        StripeConfig::loopback_for_testing(
            &self.base_url,
            TEST_STRIPE_KEY,
            TEST_WEBHOOK_SECRET,
            TEST_STARTER_PRICE,
            TEST_AGENCY_PRICE,
            railway_domain,
        )
        .unwrap()
    }

    fn live_config(&self, railway_domain: Option<&str>) -> StripeConfig {
        StripeConfig::loopback_for_testing_with_mode(
            StripeMode::Live,
            &self.base_url,
            LIVE_STRIPE_KEY,
            LIVE_WEBHOOK_SECRET,
            LIVE_STARTER_PRICE,
            LIVE_AGENCY_PRICE,
            railway_domain,
        )
        .unwrap()
    }

    fn calls(&self) -> Vec<RecordedCall> {
        self.state.lock().unwrap().calls.clone()
    }

    fn set_remote_subscriptions(&self, customer_id: &str, subs: Vec<Value>) {
        self.state
            .lock()
            .unwrap()
            .remote_subscriptions
            .insert(customer_id.to_owned(), subs);
    }

    fn set_remote_subscription_pages(&self, customer_id: &str, pages: Vec<Vec<Value>>) {
        self.state
            .lock()
            .unwrap()
            .remote_subscription_pages
            .insert(customer_id.to_owned(), pages);
    }

    fn set_session_status(&self, session_id: &str, status: &str) {
        self.state
            .lock()
            .unwrap()
            .session_statuses
            .insert(session_id.to_owned(), status.to_owned());
    }
}

fn check_mock_auth(state: &MockStripeState, headers: &HeaderMap) -> bool {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        == Some(&format!("Bearer {}", state.expected_key()))
}

fn forced_error_response(state: &MockStripeState) -> Option<Response> {
    let (code, body) = state.force_http_error.as_ref()?;
    let status = StatusCode::from_u16(*code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    Some((status, body.clone()).into_response())
}

fn parse_form_map(body: &Bytes) -> HashMap<String, String> {
    url::form_urlencoded::parse(body)
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

fn mock_idem(headers: &HeaderMap) -> Option<String> {
    headers
        .get(IDEMPOTENCY_KEY_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

async fn mock_create_customer(
    State(state): State<Arc<Mutex<MockStripeState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let form = parse_form_map(&body);
    let idem = mock_idem(&headers);
    let mut guard = state.lock().unwrap();
    if !check_mock_auth(&guard, &headers) {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "auth"}))).into_response();
    }
    if let Some(err) = forced_error_response(&guard) {
        return err;
    }
    guard.calls.push(RecordedCall {
        method: "POST".into(),
        path: "/v1/customers".into(),
        idempotency_key: idem.clone(),
        form,
    });
    let livemode = guard.response_livemode();
    let prefix = if guard.live_mode {
        "cus_live_"
    } else {
        "cus_test_"
    };
    let id = if let Some(key) = idem {
        if let Some(existing) = guard.customer_by_idem.get(&key) {
            existing.clone()
        } else {
            guard.next_customer += 1;
            let created = format!("{prefix}{}", guard.next_customer);
            guard.customer_by_idem.insert(key, created.clone());
            created
        }
    } else {
        guard.next_customer += 1;
        format!("{prefix}{}", guard.next_customer)
    };
    (
        StatusCode::OK,
        Json(json!({"id": id, "livemode": livemode})),
    )
        .into_response()
}

async fn mock_list_subscriptions(
    State(state): State<Arc<Mutex<MockStripeState>>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let customer = params.get("customer").cloned().unwrap_or_default();
    let starting_after = params.get("starting_after").cloned();
    let mut guard = state.lock().unwrap();
    if !check_mock_auth(&guard, &headers) {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "auth"}))).into_response();
    }
    if let Some(err) = forced_error_response(&guard) {
        return err;
    }
    guard.calls.push(RecordedCall {
        method: "GET".into(),
        path: "/v1/subscriptions".into(),
        idempotency_key: None,
        form: params,
    });
    if let Some(pages) = guard.remote_subscription_pages.get(&customer) {
        let page_idx = if let Some(ref cursor) = starting_after {
            pages
                .iter()
                .position(|page| {
                    page.last()
                        .and_then(|item| item.get("id"))
                        .and_then(Value::as_str)
                        == Some(cursor.as_str())
                })
                .map_or(pages.len(), |idx| idx + 1)
        } else {
            0
        };
        let data = pages.get(page_idx).cloned().unwrap_or_default();
        let has_more = page_idx + 1 < pages.len();
        return (
            StatusCode::OK,
            Json(json!({"object": "list", "data": data, "has_more": has_more})),
        )
            .into_response();
    }
    let data = guard
        .remote_subscriptions
        .get(&customer)
        .cloned()
        .unwrap_or_default();
    (
        StatusCode::OK,
        Json(json!({"object": "list", "data": data, "has_more": false})),
    )
        .into_response()
}

async fn mock_create_checkout(
    State(state): State<Arc<Mutex<MockStripeState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let form = parse_form_map(&body);
    let idem = mock_idem(&headers);
    let mut guard = state.lock().unwrap();
    if !check_mock_auth(&guard, &headers) {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "auth"}))).into_response();
    }
    if let Some(err) = forced_error_response(&guard) {
        return err;
    }
    guard.calls.push(RecordedCall {
        method: "POST".into(),
        path: "/v1/checkout/sessions".into(),
        idempotency_key: idem,
        form,
    });
    guard.next_session += 1;
    let id = guard.override_session_id.clone().unwrap_or_else(|| {
        if guard.live_mode {
            format!("cs_live_session_{}", guard.next_session)
        } else {
            format!("cs_test_session_{}", guard.next_session)
        }
    });
    guard.session_statuses.insert(id.clone(), "open".into());
    let livemode = guard.response_livemode();
    let url = guard
        .override_checkout_url
        .clone()
        .unwrap_or_else(|| format!("https://checkout.stripe.com/c/pay/{id}"));
    let expires_at = (Utc::now() + ChronoDuration::hours(24)).timestamp();
    (
        StatusCode::OK,
        Json(json!({
            "id": id,
            "url": url,
            "status": "open",
            "expires_at": expires_at,
            "livemode": livemode,
        })),
    )
        .into_response()
}

async fn mock_expire_checkout(
    State(state): State<Arc<Mutex<MockStripeState>>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let mut guard = state.lock().unwrap();
    if !check_mock_auth(&guard, &headers) {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "auth"}))).into_response();
    }
    if let Some(err) = forced_error_response(&guard) {
        return err;
    }
    guard.calls.push(RecordedCall {
        method: "POST".into(),
        path: format!("/v1/checkout/sessions/{id}/expire"),
        idempotency_key: None,
        form: HashMap::new(),
    });
    let livemode = guard.response_livemode();
    let current = guard
        .session_statuses
        .get(&id)
        .cloned()
        .unwrap_or_else(|| "open".into());
    if current != "open" {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"code": "checkout_session_not_open"}})),
        )
            .into_response();
    }
    guard.session_statuses.insert(id.clone(), "expired".into());
    (
        StatusCode::OK,
        Json(json!({"id": id, "status": "expired", "livemode": livemode})),
    )
        .into_response()
}

async fn mock_get_checkout(
    State(state): State<Arc<Mutex<MockStripeState>>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let guard = state.lock().unwrap();
    if !check_mock_auth(&guard, &headers) {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "auth"}))).into_response();
    }
    if let Some(err) = forced_error_response(&guard) {
        return err;
    }
    let livemode = guard.response_livemode();
    let status = guard
        .session_statuses
        .get(&id)
        .cloned()
        .unwrap_or_else(|| "expired".into());
    (
        StatusCode::OK,
        Json(json!({"id": id, "status": status, "livemode": livemode})),
    )
        .into_response()
}

async fn mock_create_portal(
    State(state): State<Arc<Mutex<MockStripeState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let form = parse_form_map(&body);
    let mut guard = state.lock().unwrap();
    if !check_mock_auth(&guard, &headers) {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "auth"}))).into_response();
    }
    if let Some(err) = forced_error_response(&guard) {
        return err;
    }
    guard.calls.push(RecordedCall {
        method: "POST".into(),
        path: "/v1/billing_portal/sessions".into(),
        idempotency_key: None,
        form,
    });
    guard.next_portal += 1;
    let livemode = guard.response_livemode();
    let mode_tag = if guard.live_mode { "live" } else { "test" };
    let url = guard.override_portal_url.clone().unwrap_or_else(|| {
        format!(
            "https://billing.stripe.com/p/session/{mode_tag}_{}",
            guard.next_portal
        )
    });
    (
        StatusCode::OK,
        Json(json!({
            "id": format!("bps_{mode_tag}_{}", guard.next_portal),
            "url": url,
            "livemode": livemode,
        })),
    )
        .into_response()
}

struct WebhookServer {
    base_url: String,
    client: reqwest::Client,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for WebhookServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl WebhookServer {
    async fn start(db: PgPool, config: Option<StripeConfig>) -> Self {
        let app = routes_with_config(db, config);
        Self::serve(app).await
    }

    async fn start_with_resolution(db: PgPool, resolution: ConfigResolution) -> Self {
        let app = routes_with_resolution(db, resolution);
        Self::serve(app).await
    }

    async fn serve(app: Router) -> Self {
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

    async fn post_signed(&self, secret: &str, ts: i64, payload: &Value) -> (u16, Value) {
        let raw = serde_json::to_vec(payload).unwrap();
        let sig = stripe_signature_header(secret, ts, &raw);
        let resp = self
            .client
            .post(format!("{}{STRIPE_WEBHOOK_PATH}", self.base_url))
            .header("content-type", "application/json")
            .header(STRIPE_SIGNATURE_HEADER, sig)
            .body(raw)
            .send()
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let body: Value = resp.json().await.unwrap();
        (status, body)
    }

    async fn post_event(&self, payload: &Value) -> (u16, Value) {
        self.post_signed(TEST_WEBHOOK_SECRET, Utc::now().timestamp(), payload)
            .await
    }

    async fn post_live_event(&self, payload: &Value) -> (u16, Value) {
        self.post_signed(LIVE_WEBHOOK_SECRET, Utc::now().timestamp(), payload)
            .await
    }
}

async fn create_org(
    db: &PgPool,
    name: &str,
    kind: &str,
    owner_email: Option<&str>,
    plan: &str,
    status: &str,
) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO organizations(name, kind, owner_email, plan, status) \
         VALUES ($1, $2, $3, $4, $5) \
         RETURNING id",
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

async fn create_member(
    db: &PgPool,
    org_id: Uuid,
    workspace_name: &str,
    email: &str,
    role: &str,
    enabled: bool,
) -> (Uuid, Uuid) {
    let ws_id: Uuid = sqlx::query_scalar(
        "INSERT INTO workspaces(name, organization_id) VALUES ($1, $2) RETURNING id",
    )
    .bind(workspace_name)
    .bind(org_id)
    .fetch_one(db)
    .await
    .unwrap();
    let key_hash = Sha256::digest(Uuid::new_v4().as_bytes()).to_vec();
    let actor_id: Uuid = sqlx::query_scalar(
        "INSERT INTO actors(workspace_id, name, key_hash, human, enabled) \
         VALUES ($1, $2, $3, true, $4) \
         RETURNING id",
    )
    .bind(ws_id)
    .bind(format!("User {email}"))
    .bind(key_hash)
    .bind(enabled)
    .fetch_one(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO workspace_members(workspace_id, actor_id, email, role) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(ws_id)
    .bind(actor_id)
    .bind(email.to_ascii_lowercase())
    .bind(role)
    .execute(db)
    .await
    .unwrap();
    (ws_id, actor_id)
}

async fn org_plan_status(db: &PgPool, org_id: Uuid) -> (String, String) {
    sqlx::query_as("SELECT plan, status FROM organizations WHERE id = $1")
        .bind(org_id)
        .fetch_one(db)
        .await
        .unwrap()
}

#[allow(clippy::too_many_arguments)]
fn sub_event(
    event_id: &str,
    event_type: &str,
    created: i64,
    sub_id: &str,
    customer_id: &str,
    status: &str,
    price_id: &str,
    cancel_at_period_end: bool,
    metadata_org: Option<Uuid>,
) -> Value {
    let mut metadata = serde_json::Map::new();
    if let Some(org_id) = metadata_org {
        metadata.insert("organization_id".into(), json!(org_id.to_string()));
    }
    json!({
        "id": event_id,
        "type": event_type,
        "created": created,
        "livemode": false,
        "data": {
            "object": {
                "id": sub_id,
                "object": "subscription",
                "customer": customer_id,
                "status": status,
                "created": created - 10,
                "cancel_at_period_end": cancel_at_period_end,
                "current_period_end": created + 2_592_000,
                "livemode": false,
                "metadata": metadata,
                "items": {
                    "data": [{
                        "price": {"id": price_id}
                    }]
                }
            }
        }
    })
}

#[test]
fn config_is_disabled_by_default_and_enforces_test_keys_only() {
    assert!(StripeConfig::from_lookup(|_| None).is_none());

    let valid = |key: &str| -> Option<String> {
        match key {
            STRIPE_KEY_ENV => Some(TEST_STRIPE_KEY.into()),
            STRIPE_WEBHOOK_SECRET_ENV => Some(TEST_WEBHOOK_SECRET.into()),
            STRIPE_STARTER_PRICE_ENV => Some(TEST_STARTER_PRICE.into()),
            STRIPE_AGENCY_PRICE_ENV => Some(TEST_AGENCY_PRICE.into()),
            RAILWAY_PUBLIC_DOMAIN_ENV => Some(TEST_RAILWAY_DOMAIN.into()),
            _ => None,
        }
    };

    let cfg = StripeConfig::from_lookup(valid).expect("valid test config");
    assert_eq!(
        cfg.manage_origin(),
        Some("https://comet-billing.example.invalid")
    );
    assert_eq!(
        cfg.plan_for_price(TEST_STARTER_PRICE),
        Some(BillingPlan::Starter)
    );
    assert_eq!(
        cfg.plan_for_price(TEST_AGENCY_PRICE),
        Some(BillingPlan::Agency)
    );
    assert_eq!(cfg.plan_for_price("price_unknown_999"), None);
    let dbg = format!("{cfg:?}");
    assert!(!dbg.contains(TEST_STRIPE_KEY));
    assert!(!dbg.contains(TEST_WEBHOOK_SECRET));
    assert!(dbg.contains("[REDACTED]"));

    // Live keys and non-sk_test keys are always rejected.
    for bad_key in [
        "sk_live_1234567890abcdef",
        "rk_live_1234567890abcdef",
        "rk_test_1234567890abcdef",
        "pk_test_1234567890abcdef",
        "sk_test_",
        " sk_test_1234567890 ",
    ] {
        let out = StripeConfig::from_lookup(|k| {
            if k == STRIPE_KEY_ENV {
                Some(bad_key.into())
            } else {
                valid(k)
            }
        });
        assert!(out.is_none(), "expected rejection for key {bad_key}");
    }

    // Identical starter and agency prices must fail closed.
    let dup_prices = StripeConfig::from_lookup(|k| {
        if k == STRIPE_AGENCY_PRICE_ENV {
            Some(TEST_STARTER_PRICE.into())
        } else {
            valid(k)
        }
    });
    assert!(dup_prices.is_none());

    // Missing any required Stripe variable fails closed.
    for omitted in [
        STRIPE_KEY_ENV,
        STRIPE_WEBHOOK_SECRET_ENV,
        STRIPE_STARTER_PRICE_ENV,
        STRIPE_AGENCY_PRICE_ENV,
    ] {
        let out = StripeConfig::from_lookup(|k| valid(k).filter(|_| k != omitted));
        assert!(out.is_none(), "expected None when {omitted} is absent");
    }

    // Invalid RAILWAY_PUBLIC_DOMAIN fails closed; absent domain disables checkout/portal origin.
    for bad_domain in [
        "https://comet.example.invalid",
        "comet.example.invalid/path",
        "comet.example.invalid:8443",
        "user@comet.example.invalid",
        "127.0.0.1",
        "localhost",
    ] {
        let out = StripeConfig::from_lookup(|k| {
            if k == RAILWAY_PUBLIC_DOMAIN_ENV {
                Some(bad_domain.into())
            } else {
                valid(k)
            }
        });
        assert!(out.is_none(), "expected rejection for domain {bad_domain}");
    }

    let no_domain = StripeConfig::from_lookup(|k| {
        if k == RAILWAY_PUBLIC_DOMAIN_ENV {
            None
        } else {
            valid(k)
        }
    })
    .expect("webhook config without domain");
    assert!(no_domain.manage_origin().is_none());
}

#[test]
fn stripe_webhook_signature_verification_enforces_hmac_rotation_and_replay_window() {
    let secret = validate_webhook_secret(TEST_WEBHOOK_SECRET).unwrap();
    let now = Utc::now();
    let ts = now.timestamp();
    let body = br#"{"id":"evt_test_1","type":"ping","created":1700000000,"livemode":false}"#;

    let mut headers = HeaderMap::new();
    headers.insert(
        STRIPE_SIGNATURE_HEADER,
        stripe_signature_header(TEST_WEBHOOK_SECRET, ts, body)
            .parse()
            .unwrap(),
    );
    assert!(verify_stripe_signature(&secret, &headers, body, now));

    // Secret rotation with multiple v1 entries plus v0 succeeds when one v1 matches.
    let wrong = sign_stripe_v1(TEST_WEBHOOK_SECRET_ALT, ts, body);
    let right = sign_stripe_v1(TEST_WEBHOOK_SECRET, ts, body);
    let mut rotated = HeaderMap::new();
    rotated.insert(
        STRIPE_SIGNATURE_HEADER,
        format!("t={ts},v0=deadbeef,v1={wrong},v1={right}")
            .parse()
            .unwrap(),
    );
    assert!(verify_stripe_signature(&secret, &rotated, body, now));

    // Tampered body fails.
    assert!(!verify_stripe_signature(&secret, &headers, b"{}", now));

    // Expired timestamp (> 300s) and future timestamp (> 300s) fail.
    for bad_ts in [ts - 301, ts + 301] {
        let mut h = HeaderMap::new();
        h.insert(
            STRIPE_SIGNATURE_HEADER,
            stripe_signature_header(TEST_WEBHOOK_SECRET, bad_ts, body)
                .parse()
                .unwrap(),
        );
        assert!(!verify_stripe_signature(&secret, &h, body, now));
    }

    // Duplicate t= parameter or duplicate header fails.
    let mut dup_t = HeaderMap::new();
    dup_t.insert(
        STRIPE_SIGNATURE_HEADER,
        format!("t={ts},t={ts},v1={right}").parse().unwrap(),
    );
    assert!(!verify_stripe_signature(&secret, &dup_t, body, now));

    let mut dup_hdr = HeaderMap::new();
    dup_hdr.append(
        STRIPE_SIGNATURE_HEADER,
        stripe_signature_header(TEST_WEBHOOK_SECRET, ts, body)
            .parse()
            .unwrap(),
    );
    dup_hdr.append(
        STRIPE_SIGNATURE_HEADER,
        stripe_signature_header(TEST_WEBHOOK_SECRET, ts, body)
            .parse()
            .unwrap(),
    );
    assert!(!verify_stripe_signature(&secret, &dup_hdr, body, now));
}

#[sqlx::test]
async fn checkout_portal_and_full_subscription_lifecycle(db: PgPool) {
    let org_id = create_org(
        &db,
        "Acme Fiction",
        "direct",
        Some("owner@acme.invalid"),
        "trial",
        "trialing",
    )
    .await;
    create_member(&db, org_id, "Acme HQ", "owner@acme.invalid", "owner", true).await;

    // Unconfigured mode fails closed on checkout, portal, and webhook.
    let status = with_test_config(None, async {
        manage(
            &db,
            org_id,
            "owner@acme.invalid",
            "billing_status",
            &json!({}),
        )
        .await
    })
    .await
    .unwrap();
    assert_eq!(status["mode"], "unconfigured");
    assert_eq!(status["customer"], false);
    assert_eq!(status["plan"], "trial");
    assert_eq!(status["status"], "trialing");

    assert!(
        with_test_config(None, async {
            manage(
                &db,
                org_id,
                "owner@acme.invalid",
                "checkout",
                &json!({"plan": "starter"}),
            )
            .await
        })
        .await
        .is_err()
    );

    let disabled_wh = WebhookServer::start(db.clone(), None).await;
    let (code, _) = disabled_wh
        .post_event(&json!({"id": "evt_off_1", "type": "ping", "created": 1700000000, "livemode": false, "data": {"object": {}}}))
        .await;
    assert_eq!(code, 503);

    // Configured test mode with loopback mock Stripe server.
    let stripe = MockStripeServer::start().await;
    let cfg = stripe.config(Some(TEST_RAILWAY_DOMAIN));
    let wh = WebhookServer::start(db.clone(), Some(cfg.clone())).await;

    let status = with_test_config(Some(cfg.clone()), async {
        manage(
            &db,
            org_id,
            "OWNER@ACME.INVALID",
            "billing_status",
            &json!({}),
        )
        .await
    })
    .await
    .unwrap();
    assert_eq!(status["mode"], "test");
    assert_eq!(status["customer"], false);

    // Portal before customer exists fails cleanly.
    assert!(
        with_test_config(Some(cfg.clone()), async {
            manage(&db, org_id, "owner@acme.invalid", "portal", &json!({})).await
        })
        .await
        .is_err()
    );

    // Start Starter checkout; verify return URLs use RAILWAY_PUBLIC_DOMAIN and no access is granted.
    let checkout = with_test_config(Some(cfg.clone()), async {
        manage(
            &db,
            org_id,
            "owner@acme.invalid",
            "checkout",
            &json!({"plan": "starter"}),
        )
        .await
    })
    .await
    .unwrap();
    let url = checkout["url"].as_str().unwrap();
    assert!(url.starts_with("https://checkout.stripe.com/c/pay/cs_test_"));
    assert_eq!(
        org_plan_status(&db, org_id).await,
        ("trial".into(), "trialing".into())
    );

    let calls = stripe.calls();
    let cust_call = calls.iter().find(|c| c.path == "/v1/customers").unwrap();
    assert_eq!(cust_call.method, "POST");
    assert_eq!(
        cust_call.idempotency_key.as_deref(),
        Some(format!("comet-customer-{org_id}").as_str())
    );
    assert_eq!(
        cust_call.form.get("email").map(String::as_str),
        Some("owner@acme.invalid")
    );
    let sess_call = calls
        .iter()
        .find(|c| c.path == "/v1/checkout/sessions")
        .unwrap();
    assert_eq!(
        sess_call
            .form
            .get("line_items[0][price]")
            .map(String::as_str),
        Some(TEST_STARTER_PRICE)
    );
    assert_eq!(
        sess_call.form.get("success_url").map(String::as_str),
        Some("https://comet-billing.example.invalid/?billing=checkout_return")
    );
    assert_eq!(
        sess_call.form.get("cancel_url").map(String::as_str),
        Some("https://comet-billing.example.invalid/?billing=checkout_cancel")
    );
    assert_eq!(
        sess_call
            .form
            .get("client_reference_id")
            .map(String::as_str),
        Some(org_id.to_string().as_str())
    );

    // Billing status now shows customer=true, still trialing.
    let status = with_test_config(Some(cfg.clone()), async {
        manage(
            &db,
            org_id,
            "owner@acme.invalid",
            "billing_status",
            &json!({}),
        )
        .await
    })
    .await
    .unwrap();
    assert_eq!(status["mode"], "test");
    assert_eq!(status["customer"], true);
    assert_eq!(status["plan"], "trial");

    // Portal uses stored customer and RAILWAY_PUBLIC_DOMAIN return URL.
    let portal = with_test_config(Some(cfg.clone()), async {
        manage(&db, org_id, "owner@acme.invalid", "portal", &json!({})).await
    })
    .await
    .unwrap();
    assert!(
        portal["url"]
            .as_str()
            .unwrap()
            .starts_with("https://billing.stripe.com/p/session/")
    );
    let portal_call = stripe
        .calls()
        .into_iter()
        .find(|c| c.path == "/v1/billing_portal/sessions")
        .unwrap();
    assert_eq!(
        portal_call.form.get("customer").map(String::as_str),
        Some("cus_test_1")
    );
    assert_eq!(
        portal_call.form.get("return_url").map(String::as_str),
        Some("https://comet-billing.example.invalid/?billing=portal_return")
    );

    let t0 = Utc::now().timestamp();

    // checkout.session.completed closes the checkout session but never grants access by itself.
    let (code, body) = wh
        .post_event(&json!({
            "id": "evt_cs_done_1",
            "type": "checkout.session.completed",
            "created": t0,
            "livemode": false,
            "data": {
                "object": {
                    "id": "cs_test_session_1",
                    "customer": "cus_test_1",
                    "client_reference_id": org_id.to_string(),
                    "livemode": false,
                }
            }
        }))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "applied");
    assert_eq!(
        org_plan_status(&db, org_id).await,
        ("trial".into(), "trialing".into())
    );

    // Incomplete subscription must NOT grant paid access.
    let (code, body) = wh
        .post_event(&sub_event(
            "evt_sub_inc_1",
            "customer.subscription.created",
            t0 + 1,
            "sub_test_1",
            "cus_test_1",
            "incomplete",
            TEST_STARTER_PRICE,
            false,
            Some(org_id),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "ignored_incomplete");
    assert_eq!(
        org_plan_status(&db, org_id).await,
        ("trial".into(), "trialing".into())
    );

    // Activation on Starter grants starter/active.
    let (code, body) = wh
        .post_event(&sub_event(
            "evt_sub_act_1",
            "customer.subscription.updated",
            t0 + 2,
            "sub_test_1",
            "cus_test_1",
            "active",
            TEST_STARTER_PRICE,
            false,
            Some(org_id),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "applied");
    assert_eq!(
        org_plan_status(&db, org_id).await,
        ("starter".into(), "active".into())
    );

    // Upgrade to Agency.
    let (code, body) = wh
        .post_event(&sub_event(
            "evt_sub_upg_1",
            "customer.subscription.updated",
            t0 + 3,
            "sub_test_1",
            "cus_test_1",
            "active",
            TEST_AGENCY_PRICE,
            false,
            Some(org_id),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "applied");
    assert_eq!(
        org_plan_status(&db, org_id).await,
        ("agency".into(), "active".into())
    );

    // Downgrade back to Starter.
    let (code, body) = wh
        .post_event(&sub_event(
            "evt_sub_dng_1",
            "customer.subscription.updated",
            t0 + 4,
            "sub_test_1",
            "cus_test_1",
            "active",
            TEST_STARTER_PRICE,
            false,
            Some(org_id),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "applied");
    assert_eq!(
        org_plan_status(&db, org_id).await,
        ("starter".into(), "active".into())
    );

    // Past due via subscription update, then recovery, then invoice.payment_failed.
    let (code, body) = wh
        .post_event(&sub_event(
            "evt_sub_pd_1",
            "customer.subscription.updated",
            t0 + 5,
            "sub_test_1",
            "cus_test_1",
            "past_due",
            TEST_STARTER_PRICE,
            false,
            Some(org_id),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "applied");
    assert_eq!(
        org_plan_status(&db, org_id).await,
        ("starter".into(), "past_due".into())
    );

    let (code, body) = wh
        .post_event(&sub_event(
            "evt_sub_rec_1",
            "customer.subscription.updated",
            t0 + 6,
            "sub_test_1",
            "cus_test_1",
            "active",
            TEST_STARTER_PRICE,
            true,
            Some(org_id),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "applied");
    assert_eq!(
        org_plan_status(&db, org_id).await,
        ("starter".into(), "active".into())
    );
    let status = with_test_config(Some(cfg.clone()), async {
        manage(
            &db,
            org_id,
            "owner@acme.invalid",
            "billing_status",
            &json!({}),
        )
        .await
    })
    .await
    .unwrap();
    assert_eq!(status["cancel_at_period_end"], true);

    let (code, body) = wh
        .post_event(&json!({
            "id": "evt_inv_fail_1",
            "type": "invoice.payment_failed",
            "created": t0 + 7,
            "livemode": false,
            "data": {
                "object": {
                    "id": "in_test_1",
                    "customer": "cus_test_1",
                    "subscription": "sub_test_1",
                    "billing_reason": "subscription_cycle",
                    "livemode": false,
                }
            }
        }))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "applied");
    assert_eq!(
        org_plan_status(&db, org_id).await,
        ("starter".into(), "past_due".into())
    );

    // Final cancellation.
    let (code, body) = wh
        .post_event(&sub_event(
            "evt_sub_del_1",
            "customer.subscription.deleted",
            t0 + 8,
            "sub_test_1",
            "cus_test_1",
            "canceled",
            "price_retired_after_rotation",
            true,
            Some(org_id),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "applied");
    assert_eq!(
        org_plan_status(&db, org_id).await,
        ("starter".into(), "canceled".into())
    );

    // After cancellation, the organization can start a fresh Agency checkout and resubscribe.
    let resub = with_test_config(Some(cfg), async {
        manage(
            &db,
            org_id,
            "owner@acme.invalid",
            "checkout",
            &json!({"plan": "agency"}),
        )
        .await
    })
    .await
    .unwrap();
    assert!(resub["url"].as_str().unwrap().contains("cs_test_session_2"));

    let (code, body) = wh
        .post_event(&sub_event(
            "evt_sub_resub_2",
            "customer.subscription.created",
            t0 + 20,
            "sub_test_2",
            "cus_test_1",
            "active",
            TEST_AGENCY_PRICE,
            false,
            Some(org_id),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "applied");
    assert_eq!(
        org_plan_status(&db, org_id).await,
        ("agency".into(), "active".into())
    );
}

#[sqlx::test]
async fn durable_idempotency_and_stale_overwrite_protection(db: PgPool) {
    let org_id = create_org(
        &db,
        "Orderly Org",
        "agency",
        Some("owner@orderly.invalid"),
        "trial",
        "trialing",
    )
    .await;
    sqlx::query(
        "INSERT INTO stripe_customers(organization_id, stripe_customer_id) VALUES ($1, $2)",
    )
    .bind(org_id)
    .bind("cus_orderly_1")
    .execute(&db)
    .await
    .unwrap();

    let cfg = StripeConfig::loopback_for_testing(
        "http://127.0.0.1:1",
        TEST_STRIPE_KEY,
        TEST_WEBHOOK_SECRET,
        TEST_STARTER_PRICE,
        TEST_AGENCY_PRICE,
        Some(TEST_RAILWAY_DOMAIN),
    )
    .unwrap();
    let wh = WebhookServer::start(db.clone(), Some(cfg)).await;
    let t = Utc::now().timestamp();

    // Newer upgrade arrives FIRST (t + 50).
    let newer = sub_event(
        "evt_ord_new",
        "customer.subscription.updated",
        t + 50,
        "sub_ord_1",
        "cus_orderly_1",
        "active",
        TEST_AGENCY_PRICE,
        false,
        Some(org_id),
    );
    let (r1, r2) = tokio::join!(wh.post_event(&newer), wh.post_event(&newer));
    assert_eq!(r1.0, 200);
    assert_eq!(r2.0, 200);
    let mut outcomes = [
        r1.1["outcome"].as_str().unwrap().to_owned(),
        r2.1["outcome"].as_str().unwrap().to_owned(),
    ];
    outcomes.sort();
    assert_eq!(outcomes, ["applied", "duplicate"]);
    assert_eq!(
        org_plan_status(&db, org_id).await,
        ("agency".into(), "active".into())
    );

    // Delayed older create (t + 10) must NOT overwrite Agency back to Starter.
    let (code, body) = wh
        .post_event(&sub_event(
            "evt_ord_old",
            "customer.subscription.created",
            t + 10,
            "sub_ord_1",
            "cus_orderly_1",
            "active",
            TEST_STARTER_PRICE,
            false,
            Some(org_id),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "stale");
    assert_eq!(
        org_plan_status(&db, org_id).await,
        ("agency".into(), "active".into())
    );

    // Same-second subscription.created after subscription.updated must also be stale.
    let (code, body) = wh
        .post_event(&sub_event(
            "evt_ord_same_sec_create",
            "customer.subscription.created",
            t + 50,
            "sub_ord_1",
            "cus_orderly_1",
            "incomplete",
            TEST_STARTER_PRICE,
            false,
            Some(org_id),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "stale");
    assert_eq!(
        org_plan_status(&db, org_id).await,
        ("agency".into(), "active".into())
    );

    // Cancel sub_ord_1 at t + 100; a late active update (even with a newer timestamp) never un-cancels it.
    let (code, body) = wh
        .post_event(&sub_event(
            "evt_ord_cancel",
            "customer.subscription.deleted",
            t + 100,
            "sub_ord_1",
            "cus_orderly_1",
            "canceled",
            TEST_AGENCY_PRICE,
            false,
            Some(org_id),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "applied");
    assert_eq!(
        org_plan_status(&db, org_id).await,
        ("agency".into(), "canceled".into())
    );

    let (code, body) = wh
        .post_event(&sub_event(
            "evt_ord_zombie",
            "customer.subscription.updated",
            t + 120,
            "sub_ord_1",
            "cus_orderly_1",
            "active",
            TEST_AGENCY_PRICE,
            false,
            Some(org_id),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "stale");
    assert_eq!(
        org_plan_status(&db, org_id).await,
        ("agency".into(), "canceled".into())
    );

    // Cross-subscription out-of-order: new sub_ord_2 activates before a delayed cancel on sub_ord_3.
    let (code, body) = wh
        .post_event(&sub_event(
            "evt_ord_sub2_act",
            "customer.subscription.created",
            t + 200,
            "sub_ord_2",
            "cus_orderly_1",
            "active",
            TEST_STARTER_PRICE,
            false,
            Some(org_id),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "applied");
    assert_eq!(
        org_plan_status(&db, org_id).await,
        ("starter".into(), "active".into())
    );

    let (code, body) = wh
        .post_event(&sub_event(
            "evt_ord_sub3_old_cancel",
            "customer.subscription.deleted",
            t + 150,
            "sub_ord_3",
            "cus_orderly_1",
            "canceled",
            TEST_AGENCY_PRICE,
            false,
            Some(org_id),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "applied");
    // Active sub_ord_2 still dominates canceled sub_ord_3.
    assert_eq!(
        org_plan_status(&db, org_id).await,
        ("starter".into(), "active".into())
    );
}

#[sqlx::test]
async fn prevents_double_customer_subscriptions_and_checkout_races(db: PgPool) {
    let org_id = create_org(
        &db,
        "Single Sub Org",
        "direct",
        Some("owner@single.invalid"),
        "trial",
        "trialing",
    )
    .await;
    let stripe = MockStripeServer::start().await;
    let cfg = stripe.config(Some(TEST_RAILWAY_DOMAIN));

    // Concurrent checkout requests for the same org and plan produce 1 customer and 1 session.
    let c1 = cfg.clone();
    let c2 = cfg.clone();
    let (res_a, res_b) = tokio::join!(
        with_test_config(Some(c1), async {
            manage(
                &db,
                org_id,
                "owner@single.invalid",
                "checkout",
                &json!({"plan": "starter"}),
            )
            .await
        }),
        with_test_config(Some(c2), async {
            manage(
                &db,
                org_id,
                "owner@single.invalid",
                "checkout",
                &json!({"plan": "starter"}),
            )
            .await
        }),
    );
    let url_a = res_a.unwrap()["url"].as_str().unwrap().to_owned();
    let url_b = res_b.unwrap()["url"].as_str().unwrap().to_owned();
    assert_eq!(url_a, url_b);
    let calls = stripe.calls();
    assert_eq!(
        calls.iter().filter(|c| c.path == "/v1/customers").count(),
        1
    );
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.path == "/v1/checkout/sessions")
            .count(),
        1
    );

    // Switching checkout plan expires the previous open session first.
    let agency = with_test_config(Some(cfg.clone()), async {
        manage(
            &db,
            org_id,
            "owner@single.invalid",
            "checkout",
            &json!({"plan": "agency"}),
        )
        .await
    })
    .await
    .unwrap();
    assert!(
        agency["url"]
            .as_str()
            .unwrap()
            .contains("cs_test_session_2")
    );
    assert!(
        stripe
            .calls()
            .iter()
            .any(|c| c.path == "/v1/checkout/sessions/cs_test_session_1/expire")
    );

    // If the open session was already completed remotely, plan switch refuses a second checkout.
    stripe.set_session_status("cs_test_session_2", "complete");
    assert!(
        with_test_config(Some(cfg.clone()), async {
            manage(
                &db,
                org_id,
                "owner@single.invalid",
                "checkout",
                &json!({"plan": "starter"}),
            )
            .await
        })
        .await
        .is_err()
    );

    // If Stripe reports an existing active/past_due subscription remotely (even before webhook arrives),
    // checkout is refused.
    stripe.set_session_status("cs_test_session_2", "expired");
    stripe.set_remote_subscriptions(
        "cus_test_1",
        vec![json!({"id": "sub_remote_1", "status": "active", "livemode": false})],
    );
    assert!(
        with_test_config(Some(cfg.clone()), async {
            manage(
                &db,
                org_id,
                "owner@single.invalid",
                "checkout",
                &json!({"plan": "starter"}),
            )
            .await
        })
        .await
        .is_err()
    );

    // Local live subscription also blocks checkout even if remote list were empty.
    stripe.set_remote_subscriptions("cus_test_1", vec![]);
    sqlx::query(
        "INSERT INTO stripe_subscriptions( \
            stripe_subscription_id, organization_id, stripe_customer_id, \
            stripe_price_id, plan, status \
         ) VALUES ('sub_local_1', $1, 'cus_test_1', $2, 'starter', 'past_due')",
    )
    .bind(org_id)
    .bind(TEST_STARTER_PRICE)
    .execute(&db)
    .await
    .unwrap();
    assert!(
        with_test_config(Some(cfg), async {
            manage(
                &db,
                org_id,
                "owner@single.invalid",
                "checkout",
                &json!({"plan": "agency"}),
            )
            .await
        })
        .await
        .is_err()
    );
}

#[sqlx::test]
async fn enforces_security_boundaries_trusted_prices_and_internal_immutability(db: PgPool) {
    let org_a = create_org(
        &db,
        "Org A",
        "direct",
        Some("owner-a@example.invalid"),
        "trial",
        "trialing",
    )
    .await;
    let org_b = create_org(
        &db,
        "Org B",
        "direct",
        Some("owner-b@example.invalid"),
        "trial",
        "trialing",
    )
    .await;
    let org_internal = create_org(
        &db,
        "Internal Org",
        "agency",
        Some("internal@example.invalid"),
        "internal",
        "active",
    )
    .await;
    let org_legacy = create_org(&db, "Legacy Org", "direct", None, "trial", "trialing").await;

    create_member(&db, org_a, "WS A", "owner-a@example.invalid", "owner", true).await;
    create_member(
        &db,
        org_a,
        "WS A2",
        "admin-a@example.invalid",
        "admin",
        true,
    )
    .await;
    create_member(
        &db,
        org_a,
        "WS A3",
        "disabled@example.invalid",
        "owner",
        false,
    )
    .await;

    let stripe = MockStripeServer::start().await;
    let cfg = stripe.config(Some(TEST_RAILWAY_DOMAIN));
    let wh = WebhookServer::start(db.clone(), Some(cfg.clone())).await;

    // Authorization checks: admin, disabled owner, stranger denied; legacy bearer owner allowed.
    for bad_email in [
        "admin-a@example.invalid",
        "disabled@example.invalid",
        "stranger@example.invalid",
        "",
    ] {
        assert!(
            with_test_config(Some(cfg.clone()), async {
                manage(&db, org_a, bad_email, "billing_status", &json!({})).await
            })
            .await
            .is_err(),
            "expected denial for {bad_email}"
        );
    }
    let legacy_status = with_test_config(Some(cfg.clone()), async {
        manage(&db, org_legacy, "", "billing_status", &json!({})).await
    })
    .await
    .unwrap();
    assert_eq!(legacy_status["mode"], "test");
    assert_eq!(legacy_status["customer"], false);

    // Client-supplied org, customer, price_id, and redirect URLs in input are completely ignored.
    let checkout_a = with_test_config(Some(cfg.clone()), async {
        manage(
            &db,
            org_a,
            "owner-a@example.invalid",
            "checkout",
            &json!({
                "plan": "starter",
                "organization_id": org_b,
                "org": org_b,
                "customer": "cus_victim_999",
                "price_id": TEST_AGENCY_PRICE,
                "success_url": "https://evil.invalid/steal",
                "cancel_url": "https://evil.invalid/cancel",
            }),
        )
        .await
    })
    .await
    .unwrap();
    assert!(
        checkout_a["url"]
            .as_str()
            .unwrap()
            .starts_with("https://checkout.stripe.com/")
    );
    let sess_call = stripe
        .calls()
        .into_iter()
        .find(|c| c.path == "/v1/checkout/sessions")
        .unwrap();
    assert_eq!(
        sess_call
            .form
            .get("client_reference_id")
            .map(String::as_str),
        Some(org_a.to_string().as_str())
    );
    assert_eq!(
        sess_call
            .form
            .get("line_items[0][price]")
            .map(String::as_str),
        Some(TEST_STARTER_PRICE)
    );
    assert_eq!(
        sess_call.form.get("success_url").map(String::as_str),
        Some("https://comet-billing.example.invalid/?billing=checkout_return")
    );

    // Internal org: billing_status allowed, checkout & portal rejected, webhooks never mutate it.
    let int_status = with_test_config(Some(cfg.clone()), async {
        manage(
            &db,
            org_internal,
            "internal@example.invalid",
            "billing_status",
            &json!({}),
        )
        .await
    })
    .await
    .unwrap();
    assert_eq!(int_status["plan"], "internal");
    assert!(
        with_test_config(Some(cfg.clone()), async {
            manage(
                &db,
                org_internal,
                "internal@example.invalid",
                "checkout",
                &json!({"plan": "starter"}),
            )
            .await
        })
        .await
        .is_err()
    );
    assert!(
        with_test_config(Some(cfg.clone()), async {
            manage(
                &db,
                org_internal,
                "internal@example.invalid",
                "portal",
                &json!({}),
            )
            .await
        })
        .await
        .is_err()
    );

    sqlx::query(
        "INSERT INTO stripe_customers(organization_id, stripe_customer_id) VALUES ($1, $2)",
    )
    .bind(org_internal)
    .bind("cus_internal_1")
    .execute(&db)
    .await
    .unwrap();

    let t = Utc::now().timestamp();
    let (code, body) = wh
        .post_event(&sub_event(
            "evt_int_1",
            "customer.subscription.deleted",
            t,
            "sub_int_1",
            "cus_internal_1",
            "canceled",
            TEST_STARTER_PRICE,
            false,
            Some(org_internal),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "ignored_internal");
    assert_eq!(
        org_plan_status(&db, org_internal).await,
        ("internal".into(), "active".into())
    );

    // Forged metadata organization_id mismatch is rejected.
    let (code, body) = wh
        .post_event(&sub_event(
            "evt_mismatch_1",
            "customer.subscription.created",
            t + 1,
            "sub_mismatch_1",
            "cus_test_1",
            "active",
            TEST_AGENCY_PRICE,
            false,
            Some(org_b),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "rejected_customer_mismatch");
    assert_eq!(
        org_plan_status(&db, org_a).await,
        ("trial".into(), "trialing".into())
    );
    assert_eq!(
        org_plan_status(&db, org_b).await,
        ("trial".into(), "trialing".into())
    );

    // Unmapped customer cannot hijack org_b via metadata.organization_id.
    let (code, body) = wh
        .post_event(&sub_event(
            "evt_unmapped_1",
            "customer.subscription.created",
            t + 2,
            "sub_unmapped_1",
            "cus_stranger_999",
            "active",
            TEST_AGENCY_PRICE,
            false,
            Some(org_b),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "ignored_unmapped_customer");
    assert_eq!(
        org_plan_status(&db, org_b).await,
        ("trial".into(), "trialing".into())
    );

    // Untrusted price ID is rejected even when metadata claims plan=agency.
    let mut bad_price_evt = sub_event(
        "evt_bad_price_1",
        "customer.subscription.created",
        t + 3,
        "sub_bad_price_1",
        "cus_test_1",
        "active",
        "price_untrusted_999",
        false,
        Some(org_a),
    );
    bad_price_evt["data"]["object"]["metadata"]["plan"] = json!("agency");
    let (code, body) = wh.post_event(&bad_price_evt).await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "rejected_untrusted_price");
    assert_eq!(
        org_plan_status(&db, org_a).await,
        ("trial".into(), "trialing".into())
    );

    // Trusted Starter price wins even if metadata claims plan=agency.
    let mut starter_meta_evt = sub_event(
        "evt_meta_spoof_1",
        "customer.subscription.created",
        t + 4,
        "sub_trusted_1",
        "cus_test_1",
        "active",
        TEST_STARTER_PRICE,
        false,
        Some(org_a),
    );
    starter_meta_evt["data"]["object"]["metadata"]["plan"] = json!("agency");
    let (code, body) = wh.post_event(&starter_meta_evt).await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "applied");
    assert_eq!(
        org_plan_status(&db, org_a).await,
        ("starter".into(), "active".into())
    );

    // Live-mode webhook event is rejected with 400 Bad Request even with a valid signature.
    let mut live_evt = sub_event(
        "evt_live_1",
        "customer.subscription.updated",
        t + 5,
        "sub_trusted_1",
        "cus_test_1",
        "active",
        TEST_AGENCY_PRICE,
        false,
        Some(org_a),
    );
    live_evt["livemode"] = json!(true);
    let (code, _) = wh.post_event(&live_evt).await;
    assert_eq!(code, 400);
    assert_eq!(
        org_plan_status(&db, org_a).await,
        ("starter".into(), "active".into())
    );

    // Bad signature is rejected with 401 Unauthorized.
    let (code, _) = wh
        .post_signed(TEST_WEBHOOK_SECRET_ALT, t, &starter_meta_evt)
        .await;
    assert_eq!(code, 401);

    // Non-Stripe redirect URL or livemode=true response from Stripe API is rejected.
    stripe.state.lock().unwrap().override_portal_url = Some("https://evil.invalid/phish".into());
    assert!(
        with_test_config(Some(cfg.clone()), async {
            manage(&db, org_a, "owner-a@example.invalid", "portal", &json!({})).await
        })
        .await
        .is_err()
    );
    stripe.state.lock().unwrap().override_portal_url = None;
    stripe.state.lock().unwrap().force_live_response = true;
    assert!(
        with_test_config(Some(cfg), async {
            manage(&db, org_a, "owner-a@example.invalid", "portal", &json!({})).await
        })
        .await
        .is_err()
    );
}

async fn add_workspace_member(
    db: &PgPool,
    ws_id: Uuid,
    email: &str,
    role: &str,
    enabled: bool,
) -> Uuid {
    let key_hash = Sha256::digest(Uuid::new_v4().as_bytes()).to_vec();
    let actor_id: Uuid = sqlx::query_scalar(
        "INSERT INTO actors(workspace_id, name, key_hash, human, enabled) \
         VALUES ($1, $2, $3, true, $4) \
         RETURNING id",
    )
    .bind(ws_id)
    .bind(format!("User {email}"))
    .bind(key_hash)
    .bind(enabled)
    .fetch_one(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO workspace_members(workspace_id, actor_id, email, role) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(ws_id)
    .bind(actor_id)
    .bind(email.to_ascii_lowercase())
    .bind(role)
    .execute(db)
    .await
    .unwrap();
    actor_id
}

async fn load_actor(db: &PgPool, actor_id: Uuid) -> crate::Actor {
    sqlx::query_as::<_, crate::Actor>(
        "SELECT id, workspace_id, name, human, can_write, can_publish, send_mode, autonomy_mode \
         FROM actors \
         WHERE id = $1",
    )
    .bind(actor_id)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn subscription_active(db: &PgPool, ws_id: Uuid) -> bool {
    sqlx::query_scalar("SELECT comet_subscription_active($1)")
        .bind(ws_id)
        .fetch_one(db)
        .await
        .unwrap()
}

#[allow(clippy::too_many_arguments)]
fn sub_event_with_mode(
    livemode: bool,
    event_id: &str,
    event_type: &str,
    created: i64,
    sub_id: &str,
    customer_id: &str,
    status: &str,
    price_id: &str,
    cancel_at_period_end: bool,
    metadata_org: Option<Uuid>,
    metadata_mode: Option<&str>,
) -> Value {
    let mut metadata = serde_json::Map::new();
    if let Some(org_id) = metadata_org {
        metadata.insert("organization_id".into(), json!(org_id.to_string()));
    }
    if let Some(mode) = metadata_mode {
        metadata.insert("comet_mode".into(), json!(mode));
    }
    json!({
        "id": event_id,
        "type": event_type,
        "created": created,
        "livemode": livemode,
        "data": {
            "object": {
                "id": sub_id,
                "object": "subscription",
                "customer": customer_id,
                "status": status,
                "created": created - 10,
                "cancel_at_period_end": cancel_at_period_end,
                "current_period_end": created + 2_592_000,
                "livemode": livemode,
                "metadata": metadata,
                "items": {
                    "data": [{
                        "price": {"id": price_id}
                    }]
                }
            }
        }
    })
}

#[test]
fn live_mode_config_fails_closed_by_default_and_rejects_mixed_environments() {
    let valid_live = |key: &str| -> Option<String> {
        match key {
            STRIPE_LIVE_BILLING_ENV => Some("enabled".into()),
            STRIPE_LIVE_KEY_ENV => Some(LIVE_STRIPE_KEY.into()),
            STRIPE_LIVE_WEBHOOK_SECRET_ENV => Some(LIVE_WEBHOOK_SECRET.into()),
            STRIPE_LIVE_STARTER_PRICE_ENV => Some(LIVE_STARTER_PRICE.into()),
            STRIPE_LIVE_AGENCY_PRICE_ENV => Some(LIVE_AGENCY_PRICE.into()),
            RAILWAY_PUBLIC_DOMAIN_ENV => Some(TEST_RAILWAY_DOMAIN.into()),
            _ => None,
        }
    };
    let valid_test = |key: &str| -> Option<String> {
        match key {
            STRIPE_KEY_ENV => Some(TEST_STRIPE_KEY.into()),
            STRIPE_WEBHOOK_SECRET_ENV => Some(TEST_WEBHOOK_SECRET.into()),
            STRIPE_STARTER_PRICE_ENV => Some(TEST_STARTER_PRICE.into()),
            STRIPE_AGENCY_PRICE_ENV => Some(TEST_AGENCY_PRICE.into()),
            RAILWAY_PUBLIC_DOMAIN_ENV => Some(TEST_RAILWAY_DOMAIN.into()),
            _ => None,
        }
    };

    // Live credentials staged without explicit opt-in stay fail-closed.
    assert!(matches!(
        StripeConfig::resolve_from_lookup(|k| {
            if k == STRIPE_LIVE_BILLING_ENV {
                None
            } else {
                valid_live(k)
            }
        }),
        ConfigResolution::Inactive(ConfigIssue::Unconfigured)
    ));
    for off_val in ["disabled", "off"] {
        assert!(matches!(
            StripeConfig::resolve_from_lookup(|k| {
                if k == STRIPE_LIVE_BILLING_ENV {
                    Some(off_val.into())
                } else {
                    valid_live(k)
                }
            }),
            ConfigResolution::Inactive(ConfigIssue::Disabled)
        ));
    }

    // Non-exact opt-in values fail closed as misconfigured and never fall back to test mode.
    for bad_opt_in in [
        "1", "true", "yes", "ENABLED", "live", " enabled", "enabled ",
    ] {
        assert!(matches!(
            StripeConfig::resolve_from_lookup(|k| {
                if k == STRIPE_LIVE_BILLING_ENV {
                    Some(bad_opt_in.into())
                } else {
                    valid_live(k)
                }
            }),
            ConfigResolution::Inactive(ConfigIssue::Misconfigured)
        ));
        assert!(matches!(
            StripeConfig::resolve_from_lookup(|k| {
                if k == STRIPE_LIVE_BILLING_ENV {
                    Some(bad_opt_in.into())
                } else {
                    valid_test(k)
                }
            }),
            ConfigResolution::Inactive(ConfigIssue::Misconfigured)
        ));
    }

    // Explicit live opt-in plus complete matching live config + public domain activates live mode.
    let live_cfg = StripeConfig::from_lookup(valid_live).expect("valid live config");
    assert_eq!(live_cfg.mode, StripeMode::Live);
    assert_eq!(
        live_cfg.manage_origin(),
        Some("https://comet-billing.example.invalid")
    );
    assert_eq!(
        live_cfg.plan_for_price(LIVE_STARTER_PRICE),
        Some(BillingPlan::Starter)
    );
    assert_eq!(
        live_cfg.plan_for_price(LIVE_AGENCY_PRICE),
        Some(BillingPlan::Agency)
    );
    assert_eq!(live_cfg.plan_for_price(TEST_STARTER_PRICE), None);
    let dbg = format!("{live_cfg:?}");
    assert!(!dbg.contains(LIVE_STRIPE_KEY));
    assert!(!dbg.contains(LIVE_WEBHOOK_SECRET));
    assert!(dbg.contains("[REDACTED]"));

    // Live mode requires RAILWAY_PUBLIC_DOMAIN (never activates on a local domainless process).
    assert!(matches!(
        StripeConfig::resolve_from_lookup(|k| {
            if k == RAILWAY_PUBLIC_DOMAIN_ENV {
                None
            } else {
                valid_live(k)
            }
        }),
        ConfigResolution::Inactive(ConfigIssue::MissingDomain)
    ));

    // Live mode rejects test keys, restricted keys, publishable keys, and short/padded keys.
    for bad_key in [
        TEST_STRIPE_KEY,
        "rk_live_1234567890abcdef",
        "rk_test_1234567890abcdef",
        "pk_live_1234567890abcdef",
        "sk_live_",
        " sk_live_1234567890 ",
    ] {
        assert!(matches!(
            StripeConfig::resolve_from_lookup(|k| {
                if k == STRIPE_LIVE_KEY_ENV {
                    Some(bad_key.into())
                } else {
                    valid_live(k)
                }
            }),
            ConfigResolution::Inactive(ConfigIssue::Misconfigured)
        ));
    }

    // Missing any live variable or duplicating starter/agency prices fails closed.
    for omitted in [
        STRIPE_LIVE_KEY_ENV,
        STRIPE_LIVE_WEBHOOK_SECRET_ENV,
        STRIPE_LIVE_STARTER_PRICE_ENV,
        STRIPE_LIVE_AGENCY_PRICE_ENV,
    ] {
        assert!(matches!(
            StripeConfig::resolve_from_lookup(|k| valid_live(k).filter(|_| k != omitted)),
            ConfigResolution::Inactive(ConfigIssue::Misconfigured)
        ));
    }
    assert!(matches!(
        StripeConfig::resolve_from_lookup(|k| {
            if k == STRIPE_LIVE_AGENCY_PRICE_ENV {
                Some(LIVE_STARTER_PRICE.into())
            } else {
                valid_live(k)
            }
        }),
        ConfigResolution::Inactive(ConfigIssue::Misconfigured)
    ));

    // Mixing ANY test variable with live configuration fails closed.
    for test_var in [
        STRIPE_KEY_ENV,
        STRIPE_WEBHOOK_SECRET_ENV,
        STRIPE_STARTER_PRICE_ENV,
        STRIPE_AGENCY_PRICE_ENV,
    ] {
        assert!(matches!(
            StripeConfig::resolve_from_lookup(|k| {
                if k == test_var {
                    valid_test(k)
                } else {
                    valid_live(k)
                }
            }),
            ConfigResolution::Inactive(ConfigIssue::Misconfigured)
        ));
    }

    // Mixing ANY live variable with test configuration fails closed even without live opt-in.
    for live_var in [
        STRIPE_LIVE_KEY_ENV,
        STRIPE_LIVE_WEBHOOK_SECRET_ENV,
        STRIPE_LIVE_STARTER_PRICE_ENV,
        STRIPE_LIVE_AGENCY_PRICE_ENV,
    ] {
        assert!(matches!(
            StripeConfig::resolve_from_lookup(|k| {
                if k == live_var {
                    valid_live(k)
                } else {
                    valid_test(k)
                }
            }),
            ConfigResolution::Inactive(ConfigIssue::Misconfigured)
        ));
    }

    // Explicit live=disabled alongside clean test vars preserves existing test mode.
    let explicit_test = StripeConfig::from_lookup(|k| {
        if k == STRIPE_LIVE_BILLING_ENV {
            Some("disabled".into())
        } else {
            valid_test(k)
        }
    })
    .expect("test mode preserved when live explicitly disabled");
    assert_eq!(explicit_test.mode, StripeMode::Test);

    // Global kill switch immediately disables both test and live configs.
    for kill_val in ["1", "true", "enabled", "disabled", "anything"] {
        assert!(matches!(
            StripeConfig::resolve_from_lookup(|k| {
                if k == STRIPE_BILLING_DISABLED_ENV {
                    Some(kill_val.into())
                } else {
                    valid_live(k)
                }
            }),
            ConfigResolution::Inactive(ConfigIssue::Disabled)
        ));
        assert!(matches!(
            StripeConfig::resolve_from_lookup(|k| {
                if k == STRIPE_BILLING_DISABLED_ENV {
                    Some(kill_val.into())
                } else {
                    valid_test(k)
                }
            }),
            ConfigResolution::Inactive(ConfigIssue::Disabled)
        ));
    }
    for non_kill in ["0", "false", ""] {
        assert!(
            StripeConfig::from_lookup(|k| {
                if k == STRIPE_BILLING_DISABLED_ENV {
                    Some(non_kill.into())
                } else {
                    valid_live(k)
                }
            })
            .is_some()
        );
    }
}

#[sqlx::test]
async fn live_mode_checkout_portal_webhooks_and_off_switch_end_to_end(db: PgPool) {
    let org_id = create_org(
        &db,
        "Northwind Fictional",
        "direct",
        Some("owner@northwind.invalid"),
        "trial",
        "trialing",
    )
    .await;
    create_member(
        &db,
        org_id,
        "Northwind HQ",
        "owner@northwind.invalid",
        "owner",
        true,
    )
    .await;

    let stripe = MockStripeServer::start_live().await;
    let live_cfg = stripe.live_config(Some(TEST_RAILWAY_DOMAIN));
    let wh = WebhookServer::start(db.clone(), Some(live_cfg.clone())).await;

    let status = with_test_config(Some(live_cfg.clone()), async {
        manage(
            &db,
            org_id,
            "owner@northwind.invalid",
            "billing_status",
            &json!({}),
        )
        .await
    })
    .await
    .unwrap();
    assert_eq!(status["mode"], "live");
    assert_eq!(status["live"], true);
    assert_eq!(status["configured"], true);
    assert_eq!(status["config_state"], "ready");
    assert_eq!(status["customer"], false);
    assert_eq!(status["environment_mismatch"], false);
    assert_eq!(status["can_checkout"], true);
    assert_eq!(status["can_portal"], false);
    assert_eq!(status["portal_required"], false);
    assert_eq!(status["checkout_blocked_reason"], Value::Null);
    assert_eq!(status["over_limit"]["any"], false);

    // Reject live checkout when Stripe mock returns mismatched livemode=false or cs_test_ ID.
    stripe.state.lock().unwrap().override_livemode = Some(false);
    assert!(
        with_test_config(Some(live_cfg.clone()), async {
            manage(
                &db,
                org_id,
                "owner@northwind.invalid",
                "checkout",
                &json!({"plan": "starter"}),
            )
            .await
        })
        .await
        .is_err()
    );
    stripe.state.lock().unwrap().override_livemode = None;
    stripe.state.lock().unwrap().override_session_id = Some("cs_test_wrong_mode_1".into());
    assert!(
        with_test_config(Some(live_cfg.clone()), async {
            manage(
                &db,
                org_id,
                "owner@northwind.invalid",
                "checkout",
                &json!({"plan": "starter"}),
            )
            .await
        })
        .await
        .is_err()
    );
    stripe.state.lock().unwrap().override_session_id = None;

    // Live checkout succeeds with cs_live_ session ID, live idempotency keys, and live metadata.
    let checkout = with_test_config(Some(live_cfg.clone()), async {
        manage(
            &db,
            org_id,
            "owner@northwind.invalid",
            "checkout",
            &json!({"plan": "starter"}),
        )
        .await
    })
    .await
    .unwrap();
    assert_eq!(checkout["mode"], "live");
    assert_eq!(checkout["plan"], "starter");
    let created_session_id = checkout["url"]
        .as_str()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_owned();
    assert!(created_session_id.starts_with("cs_live_"));

    let calls = stripe.calls();
    let cust_call = calls.iter().find(|c| c.path == "/v1/customers").unwrap();
    assert_eq!(
        cust_call.idempotency_key.as_deref(),
        Some(format!("comet-live-customer-{org_id}").as_str())
    );
    assert_eq!(
        cust_call
            .form
            .get("metadata[comet_mode]")
            .map(String::as_str),
        Some("live")
    );
    let sess_call = calls
        .iter()
        .rfind(|c| c.path == "/v1/checkout/sessions")
        .unwrap();
    assert!(
        sess_call
            .idempotency_key
            .as_deref()
            .is_some_and(|k| k.starts_with(&format!("comet-live-checkout-{org_id}-")))
    );
    assert_eq!(
        sess_call
            .form
            .get("line_items[0][price]")
            .map(String::as_str),
        Some(LIVE_STARTER_PRICE)
    );
    assert_eq!(
        sess_call
            .form
            .get("metadata[comet_mode]")
            .map(String::as_str),
        Some("live")
    );
    assert_eq!(
        sess_call
            .form
            .get("subscription_data[metadata][comet_mode]")
            .map(String::as_str),
        Some("live")
    );

    // Live portal works once live customer is bound.
    let portal = with_test_config(Some(live_cfg.clone()), async {
        manage(&db, org_id, "owner@northwind.invalid", "portal", &json!({})).await
    })
    .await
    .unwrap();
    assert_eq!(portal["mode"], "live");
    assert!(
        portal["url"]
            .as_str()
            .unwrap()
            .starts_with("https://billing.stripe.com/p/session/live_")
    );

    let t = Utc::now().timestamp();

    // Live webhook rejects test webhook secret (401), livemode=false (400), and cs_test_ (400).
    let live_sub = sub_event_with_mode(
        true,
        "evt_live_sub_1",
        "customer.subscription.created",
        t,
        "sub_live_1",
        "cus_live_1",
        "active",
        LIVE_STARTER_PRICE,
        false,
        Some(org_id),
        Some("live"),
    );
    let (code, _) = wh.post_signed(TEST_WEBHOOK_SECRET, t, &live_sub).await;
    assert_eq!(code, 401);

    let test_sub = sub_event_with_mode(
        false,
        "evt_test_on_live_1",
        "customer.subscription.created",
        t,
        "sub_live_1",
        "cus_live_1",
        "active",
        LIVE_STARTER_PRICE,
        false,
        Some(org_id),
        Some("live"),
    );
    let (code, _) = wh.post_live_event(&test_sub).await;
    assert_eq!(code, 400);

    let (code, _) = wh
        .post_live_event(&json!({
            "id": "evt_live_bad_cs_1",
            "type": "checkout.session.completed",
            "created": t,
            "livemode": true,
            "data": {
                "object": {
                    "id": "cs_test_session_1",
                    "customer": "cus_live_1",
                    "client_reference_id": org_id.to_string(),
                    "livemode": true,
                }
            }
        }))
        .await;
    assert_eq!(code, 400);

    // Test price ID on live webhook is rejected; mismatched metadata comet_mode=test is rejected.
    let (code, body) = wh
        .post_live_event(&sub_event_with_mode(
            true,
            "evt_live_test_price_1",
            "customer.subscription.created",
            t,
            "sub_live_bad_price",
            "cus_live_1",
            "active",
            TEST_STARTER_PRICE,
            false,
            Some(org_id),
            Some("live"),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "rejected_untrusted_price");

    let (code, body) = wh
        .post_live_event(&sub_event_with_mode(
            true,
            "evt_live_meta_test_1",
            "customer.subscription.created",
            t,
            "sub_live_bad_meta",
            "cus_live_1",
            "active",
            LIVE_STARTER_PRICE,
            false,
            Some(org_id),
            Some("test"),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "rejected_mode_mismatch");
    assert_eq!(
        org_plan_status(&db, org_id).await,
        ("trial".into(), "trialing".into())
    );

    // Valid live checkout.session.completed closes open session without granting access.
    let (code, body) = wh
        .post_live_event(&json!({
            "id": "evt_live_cs_done_1",
            "type": "checkout.session.completed",
            "created": t,
            "livemode": true,
            "data": {
                "object": {
                    "id": created_session_id,
                    "customer": "cus_live_1",
                    "client_reference_id": org_id.to_string(),
                    "livemode": true,
                    "metadata": {"organization_id": org_id.to_string(), "comet_mode": "live"},
                }
            }
        }))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "applied");
    assert_eq!(body["mode"], "live");
    assert_eq!(
        org_plan_status(&db, org_id).await,
        ("trial".into(), "trialing".into())
    );

    // Valid live subscription activates starter/active.
    let (code, body) = wh.post_live_event(&live_sub).await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "applied");
    assert_eq!(body["mode"], "live");
    assert_eq!(
        org_plan_status(&db, org_id).await,
        ("starter".into(), "active".into())
    );

    // Status now requires portal for plan changes.
    let status = with_test_config(Some(live_cfg), async {
        manage(
            &db,
            org_id,
            "owner@northwind.invalid",
            "billing_status",
            &json!({}),
        )
        .await
    })
    .await
    .unwrap();
    assert_eq!(status["mode"], "live");
    assert_eq!(status["customer"], true);
    assert_eq!(status["customer_mode"], "live");
    assert_eq!(status["has_active_subscription"], true);
    assert_eq!(status["can_checkout"], false);
    assert_eq!(status["portal_required"], true);
    assert_eq!(status["can_portal"], true);
    assert_eq!(status["checkout_blocked_reason"], "existing_subscription");

    // Flipping the kill switch immediately disables actions and webhooks.
    let disabled_status =
        with_test_resolution(ConfigResolution::Inactive(ConfigIssue::Disabled), async {
            manage(
                &db,
                org_id,
                "owner@northwind.invalid",
                "billing_status",
                &json!({}),
            )
            .await
        })
        .await
        .unwrap();
    assert_eq!(disabled_status["mode"], "unconfigured");
    assert_eq!(disabled_status["live"], false);
    assert_eq!(disabled_status["configured"], false);
    assert_eq!(disabled_status["config_state"], "disabled");
    assert_eq!(disabled_status["can_checkout"], false);
    assert_eq!(disabled_status["can_portal"], false);

    assert!(
        with_test_resolution(ConfigResolution::Inactive(ConfigIssue::Disabled), async {
            manage(&db, org_id, "owner@northwind.invalid", "portal", &json!({})).await
        })
        .await
        .is_err()
    );

    let disabled_wh = WebhookServer::start_with_resolution(
        db.clone(),
        ConfigResolution::Inactive(ConfigIssue::Disabled),
    )
    .await;
    let (code, _) = disabled_wh.post_live_event(&live_sub).await;
    assert_eq!(code, 503);
}

#[sqlx::test]
async fn never_mixes_test_and_live_environments_or_old_subscriptions(db: PgPool) {
    let test_org = create_org(
        &db,
        "Sandbox Org",
        "direct",
        Some("owner@sandbox.invalid"),
        "trial",
        "trialing",
    )
    .await;
    let live_org = create_org(
        &db,
        "Production Org",
        "direct",
        Some("owner@production.invalid"),
        "trial",
        "trialing",
    )
    .await;
    let legacy_paid_org = create_org(
        &db,
        "Untracked Paid Org",
        "agency",
        Some("owner@untracked.invalid"),
        "agency",
        "active",
    )
    .await;
    let paginated_org = create_org(
        &db,
        "Paginated Org",
        "direct",
        Some("owner@paginated.invalid"),
        "trial",
        "trialing",
    )
    .await;

    let test_stripe = MockStripeServer::start().await;
    let test_cfg = test_stripe.config(Some(TEST_RAILWAY_DOMAIN));
    let test_wh = WebhookServer::start(db.clone(), Some(test_cfg.clone())).await;

    let live_stripe = MockStripeServer::start_live().await;
    let live_cfg = live_stripe.live_config(Some(TEST_RAILWAY_DOMAIN));
    let live_wh = WebhookServer::start(db.clone(), Some(live_cfg.clone())).await;

    let t = Utc::now().timestamp();

    // 1. Bind test_org in test mode and activate a test subscription.
    with_test_config(Some(test_cfg.clone()), async {
        manage(
            &db,
            test_org,
            "owner@sandbox.invalid",
            "checkout",
            &json!({"plan": "agency"}),
        )
        .await
    })
    .await
    .unwrap();
    let (code, body) = test_wh
        .post_event(&sub_event_with_mode(
            false,
            "evt_mix_test_act_1",
            "customer.subscription.created",
            t,
            "sub_mix_test_1",
            "cus_test_1",
            "active",
            TEST_AGENCY_PRICE,
            false,
            Some(test_org),
            Some("test"),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "applied");
    assert_eq!(
        org_plan_status(&db, test_org).await,
        ("agency".into(), "active".into())
    );

    // 2. Under live mode, test_org is strictly flagged as environment_mismatch and blocked.
    let status = with_test_config(Some(live_cfg.clone()), async {
        manage(
            &db,
            test_org,
            "owner@sandbox.invalid",
            "billing_status",
            &json!({}),
        )
        .await
    })
    .await
    .unwrap();
    assert_eq!(status["mode"], "live");
    assert_eq!(status["customer"], false);
    assert_eq!(status["customer_mode"], "test");
    assert_eq!(status["environment_mismatch"], true);
    assert_eq!(status["subscription_status"], Value::Null);
    assert_eq!(status["can_checkout"], false);
    assert_eq!(status["can_portal"], false);
    assert_eq!(status["checkout_blocked_reason"], "environment_mismatch");

    assert!(
        with_test_config(Some(live_cfg.clone()), async {
            manage(
                &db,
                test_org,
                "owner@sandbox.invalid",
                "checkout",
                &json!({"plan": "starter"}),
            )
            .await
        })
        .await
        .is_err()
    );
    assert!(
        with_test_config(Some(live_cfg.clone()), async {
            manage(&db, test_org, "owner@sandbox.invalid", "portal", &json!({})).await
        })
        .await
        .is_err()
    );
    assert!(live_stripe.calls().is_empty());

    // Live webhook referencing the test customer or replaying a test event ID is rejected.
    let (code, body) = live_wh
        .post_live_event(&sub_event_with_mode(
            true,
            "evt_mix_live_on_test_cus",
            "customer.subscription.updated",
            t + 5,
            "sub_mix_live_forged",
            "cus_test_1",
            "active",
            LIVE_STARTER_PRICE,
            false,
            Some(test_org),
            Some("live"),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "rejected_mode_mismatch");

    let (code, body) = live_wh
        .post_live_event(&sub_event_with_mode(
            true,
            "evt_mix_test_act_1",
            "customer.subscription.created",
            t,
            "sub_mix_live_replay",
            "cus_live_999",
            "active",
            LIVE_STARTER_PRICE,
            false,
            Some(live_org),
            Some("live"),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "rejected_mode_mismatch");

    // 3. Reverse direction: bind live_org in live mode, then verify test mode rejects it.
    with_test_config(Some(live_cfg.clone()), async {
        manage(
            &db,
            live_org,
            "owner@production.invalid",
            "checkout",
            &json!({"plan": "starter"}),
        )
        .await
    })
    .await
    .unwrap();
    let (code, body) = live_wh
        .post_live_event(&sub_event_with_mode(
            true,
            "evt_mix_live_act_1",
            "customer.subscription.created",
            t + 10,
            "sub_mix_live_1",
            "cus_live_1",
            "active",
            LIVE_STARTER_PRICE,
            false,
            Some(live_org),
            Some("live"),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "applied");

    let rev_status = with_test_config(Some(test_cfg.clone()), async {
        manage(
            &db,
            live_org,
            "owner@production.invalid",
            "billing_status",
            &json!({}),
        )
        .await
    })
    .await
    .unwrap();
    assert_eq!(rev_status["mode"], "test");
    assert_eq!(rev_status["customer"], false);
    assert_eq!(rev_status["customer_mode"], "live");
    assert_eq!(rev_status["environment_mismatch"], true);
    assert_eq!(rev_status["can_checkout"], false);
    assert_eq!(rev_status["can_portal"], false);
    assert_eq!(
        rev_status["checkout_blocked_reason"],
        "environment_mismatch"
    );

    assert!(
        with_test_config(Some(test_cfg.clone()), async {
            manage(
                &db,
                live_org,
                "owner@production.invalid",
                "portal",
                &json!({}),
            )
            .await
        })
        .await
        .is_err()
    );
    let (code, body) = test_wh
        .post_event(&sub_event_with_mode(
            false,
            "evt_mix_test_on_live_cus",
            "customer.subscription.deleted",
            t + 20,
            "sub_mix_live_1",
            "cus_live_1",
            "canceled",
            TEST_STARTER_PRICE,
            false,
            Some(live_org),
            Some("test"),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "rejected_mode_mismatch");
    assert_eq!(
        org_plan_status(&db, live_org).await,
        ("starter".into(), "active".into())
    );

    // 4. Untracked/old paid organization without a subscription in this mode cannot start checkout.
    let untracked = with_test_config(Some(live_cfg.clone()), async {
        manage(
            &db,
            legacy_paid_org,
            "owner@untracked.invalid",
            "billing_status",
            &json!({}),
        )
        .await
    })
    .await
    .unwrap();
    assert_eq!(untracked["can_checkout"], false);
    assert_eq!(untracked["checkout_blocked_reason"], "untracked_paid_plan");
    assert!(
        with_test_config(Some(live_cfg.clone()), async {
            manage(
                &db,
                legacy_paid_org,
                "owner@untracked.invalid",
                "checkout",
                &json!({"plan": "starter"}),
            )
            .await
        })
        .await
        .is_err()
    );

    // 5. Remote paginated subscription guard catches an active subscription on page 2
    //    and refuses mismatched livemode subscription entries.
    sqlx::query(
        "INSERT INTO stripe_customers(organization_id, stripe_customer_id, stripe_mode) \
         VALUES ($1, 'cus_live_page_1', 'live')",
    )
    .bind(paginated_org)
    .execute(&db)
    .await
    .unwrap();
    live_stripe.set_remote_subscription_pages(
        "cus_live_page_1",
        vec![
            vec![json!({"id": "sub_live_old_1", "status": "canceled", "livemode": true})],
            vec![json!({"id": "sub_live_cur_2", "status": "active", "livemode": true})],
        ],
    );
    assert!(
        with_test_config(Some(live_cfg.clone()), async {
            manage(
                &db,
                paginated_org,
                "owner@paginated.invalid",
                "checkout",
                &json!({"plan": "starter"}),
            )
            .await
        })
        .await
        .is_err()
    );
    live_stripe.set_remote_subscription_pages(
        "cus_live_page_1",
        vec![vec![
            json!({"id": "sub_wrong_mode", "status": "canceled", "livemode": false}),
        ]],
    );
    assert!(
        with_test_config(Some(live_cfg), async {
            manage(
                &db,
                paginated_org,
                "owner@paginated.invalid",
                "checkout",
                &json!({"plan": "starter"}),
            )
            .await
        })
        .await
        .is_err()
    );

    // 6. PostgreSQL 0034 schema constraints independently block cross-mode rows.
    let bad_fk = sqlx::query(
        "INSERT INTO stripe_subscriptions( \
            stripe_subscription_id, organization_id, stripe_customer_id, \
            stripe_price_id, plan, status, stripe_mode \
         ) VALUES ('sub_bad_fk_1', $1, 'cus_test_1', $2, 'starter', 'active', 'live')",
    )
    .bind(test_org)
    .bind(LIVE_STARTER_PRICE)
    .execute(&db)
    .await;
    assert!(bad_fk.is_err());

    let bad_cs = sqlx::query(
        "INSERT INTO stripe_checkout_sessions( \
            stripe_session_id, organization_id, stripe_customer_id, plan, \
            stripe_price_id, checkout_url, status, expires_at, stripe_mode \
         ) VALUES ( \
            'cs_test_bad_live_1', $1, 'cus_live_1', 'starter', \
            $2, 'https://checkout.stripe.com/c/pay/cs_test_bad_live_1', \
            'open', now() + interval '1 hour', 'live' \
         )",
    )
    .bind(live_org)
    .bind(LIVE_STARTER_PRICE)
    .execute(&db)
    .await;
    assert!(bad_cs.is_err());
}

#[sqlx::test]
async fn failures_pause_resume_cancellation_reactivation_and_incomplete_expiry(db: PgPool) {
    let org_id = create_org(
        &db,
        "Resilient Org",
        "direct",
        Some("owner@resilient.invalid"),
        "trial",
        "trialing",
    )
    .await;
    let (ws_id, _) = create_member(
        &db,
        org_id,
        "Resilient HQ",
        "owner@resilient.invalid",
        "owner",
        true,
    )
    .await;

    let stripe = MockStripeServer::start().await;
    let cfg = stripe.config(Some(TEST_RAILWAY_DOMAIN));
    let wh = WebhookServer::start(db.clone(), Some(cfg.clone())).await;

    // 1. Upstream Stripe API errors (429, 502 HTML, 401) fail cleanly without leaking raw text.
    stripe.state.lock().unwrap().force_http_error = Some((502, "<html>bad gateway</html>".into()));
    let err_502 = with_test_config(Some(cfg.clone()), async {
        manage(
            &db,
            org_id,
            "owner@resilient.invalid",
            "checkout",
            &json!({"plan": "starter"}),
        )
        .await
    })
    .await
    .unwrap_err()
    .to_string();
    assert!(err_502.contains("temporarily unavailable"));
    assert!(!err_502.contains("<html>"));

    stripe.state.lock().unwrap().force_http_error = Some((429, "rate limited".into()));
    let err_429 = with_test_config(Some(cfg.clone()), async {
        manage(
            &db,
            org_id,
            "owner@resilient.invalid",
            "checkout",
            &json!({"plan": "starter"}),
        )
        .await
    })
    .await
    .unwrap_err()
    .to_string();
    assert!(err_429.contains("rate limit"));
    stripe.state.lock().unwrap().force_http_error = None;

    // 2. Start checkout, then simulate async_payment_failed closing the open checkout session.
    let first = with_test_config(Some(cfg.clone()), async {
        manage(
            &db,
            org_id,
            "owner@resilient.invalid",
            "checkout",
            &json!({"plan": "starter"}),
        )
        .await
    })
    .await
    .unwrap();
    assert!(first["url"].as_str().unwrap().contains("cs_test_session_1"));

    let t = Utc::now().timestamp();
    let (code, body) = wh
        .post_event(&json!({
            "id": "evt_async_fail_1",
            "type": "checkout.session.async_payment_failed",
            "created": t,
            "livemode": false,
            "data": {
                "object": {
                    "id": "cs_test_session_1",
                    "customer": "cus_test_1",
                    "client_reference_id": org_id.to_string(),
                    "livemode": false,
                }
            }
        }))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "applied");
    assert_eq!(
        org_plan_status(&db, org_id).await,
        ("trial".into(), "trialing".into())
    );

    // 3. Abandoned initial subscription: incomplete -> deleted(incomplete_expired) preserves trial!
    let (code, body) = wh
        .post_event(&sub_event(
            "evt_inc_open_1",
            "customer.subscription.created",
            t + 1,
            "sub_inc_1",
            "cus_test_1",
            "incomplete",
            TEST_STARTER_PRICE,
            false,
            Some(org_id),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "ignored_incomplete");
    let st_inc = with_test_config(Some(cfg.clone()), async {
        manage(
            &db,
            org_id,
            "owner@resilient.invalid",
            "billing_status",
            &json!({}),
        )
        .await
    })
    .await
    .unwrap();
    assert_eq!(st_inc["subscription_status"], "incomplete");
    assert_eq!(st_inc["can_checkout"], false);
    assert_eq!(st_inc["portal_required"], true);

    let (code, body) = wh
        .post_event(&sub_event(
            "evt_inc_exp_1",
            "customer.subscription.deleted",
            t + 2,
            "sub_inc_1",
            "cus_test_1",
            "incomplete_expired",
            TEST_STARTER_PRICE,
            false,
            Some(org_id),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "ignored_incomplete");
    // Trial must NOT be overwritten to canceled.
    assert_eq!(
        org_plan_status(&db, org_id).await,
        ("trial".into(), "trialing".into())
    );
    assert!(subscription_active(&db, ws_id).await);
    let st_after_exp = with_test_config(Some(cfg.clone()), async {
        manage(
            &db,
            org_id,
            "owner@resilient.invalid",
            "billing_status",
            &json!({}),
        )
        .await
    })
    .await
    .unwrap();
    assert_eq!(st_after_exp["can_checkout"], true);

    // 4. Multi-item or tampered quantity subscription is rejected as untrusted price.
    let mut bad_qty = sub_event(
        "evt_bad_qty_1",
        "customer.subscription.created",
        t + 3,
        "sub_bad_qty_1",
        "cus_test_1",
        "active",
        TEST_STARTER_PRICE,
        false,
        Some(org_id),
    );
    bad_qty["data"]["object"]["items"]["data"][0]["quantity"] = json!(2);
    let (code, body) = wh.post_event(&bad_qty).await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "rejected_untrusted_price");

    let mut multi_item = sub_event(
        "evt_multi_item_1",
        "customer.subscription.created",
        t + 4,
        "sub_multi_1",
        "cus_test_1",
        "active",
        TEST_STARTER_PRICE,
        false,
        Some(org_id),
    );
    multi_item["data"]["object"]["items"]["data"]
        .as_array_mut()
        .unwrap()
        .push(json!({"price": {"id": TEST_STARTER_PRICE}}));
    let (code, body) = wh.post_event(&multi_item).await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "rejected_untrusted_price");

    // invoice.paid with billing_reason=subscription_create never grants initial access.
    let (code, body) = wh
        .post_event(&json!({
            "id": "evt_inv_paid_create_1",
            "type": "invoice.paid",
            "created": t + 5,
            "livemode": false,
            "data": {
                "object": {
                    "id": "in_create_1",
                    "customer": "cus_test_1",
                    "subscription": "sub_res_1",
                    "billing_reason": "subscription_create",
                    "status": "paid",
                    "paid": true,
                    "livemode": false,
                }
            }
        }))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "ignored_event");
    assert_eq!(
        org_plan_status(&db, org_id).await,
        ("trial".into(), "trialing".into())
    );

    // 5. Activate real subscription, then test SCA action_required and invoice.paid recovery.
    let (code, body) = wh
        .post_event(&sub_event(
            "evt_res_act_1",
            "customer.subscription.created",
            t + 10,
            "sub_res_1",
            "cus_test_1",
            "active",
            TEST_STARTER_PRICE,
            false,
            Some(org_id),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "applied");
    assert!(subscription_active(&db, ws_id).await);

    // invoice.paid on already-active subscription is safely ignored.
    let (code, body) = wh
        .post_event(&json!({
            "id": "evt_inv_paid_noop",
            "type": "invoice.paid",
            "created": t + 11,
            "livemode": false,
            "data": {
                "object": {
                    "id": "in_noop_1",
                    "customer": "cus_test_1",
                    "parent": {"subscription_details": {"subscription": "sub_res_1"}},
                    "billing_reason": "subscription_cycle",
                    "status": "paid",
                    "paid": true,
                    "livemode": false,
                }
            }
        }))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "ignored_event");

    // invoice.payment_action_required moves active subscription to past_due.
    let (code, body) = wh
        .post_event(&json!({
            "id": "evt_inv_sca_1",
            "type": "invoice.payment_action_required",
            "created": t + 15,
            "livemode": false,
            "data": {
                "object": {
                    "id": "in_sca_1",
                    "customer": "cus_test_1",
                    "parent": {"subscription_details": {"subscription": "sub_res_1"}},
                    "billing_reason": "subscription_cycle",
                    "livemode": false,
                }
            }
        }))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "applied");
    assert_eq!(
        org_plan_status(&db, org_id).await,
        ("starter".into(), "past_due".into())
    );
    assert!(!subscription_active(&db, ws_id).await);

    // invoice.paid recovers past_due -> active.
    let (code, body) = wh
        .post_event(&json!({
            "id": "evt_inv_paid_rec_1",
            "type": "invoice.paid",
            "created": t + 20,
            "livemode": false,
            "data": {
                "object": {
                    "id": "in_sca_1",
                    "customer": "cus_test_1",
                    "parent": {"subscription_details": {"subscription": "sub_res_1"}},
                    "billing_reason": "subscription_cycle",
                    "status": "paid",
                    "paid": true,
                    "livemode": false,
                }
            }
        }))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "applied");
    assert_eq!(
        org_plan_status(&db, org_id).await,
        ("starter".into(), "active".into())
    );
    assert!(subscription_active(&db, ws_id).await);

    // invoice.paid never reactivates a subscription whose stored price is no longer trusted.
    sqlx::query(
        "INSERT INTO stripe_subscriptions( \
            stripe_subscription_id, organization_id, stripe_customer_id, \
            stripe_price_id, plan, status, last_event_created, stripe_mode \
         ) VALUES ( \
            'sub_retired_pd_1', $1, 'cus_test_1', 'price_retired_old_01', \
            'starter', 'past_due', $2, 'test' \
         )",
    )
    .bind(org_id)
    .bind(t + 1)
    .execute(&db)
    .await
    .unwrap();
    let (code, body) = wh
        .post_event(&json!({
            "id": "evt_inv_retired_price_1",
            "type": "invoice.paid",
            "created": t + 22,
            "livemode": false,
            "data": {
                "object": {
                    "id": "in_retired_1",
                    "customer": "cus_test_1",
                    "subscription": "sub_retired_pd_1",
                    "billing_reason": "subscription_cycle",
                    "status": "paid",
                    "paid": true,
                    "livemode": false,
                }
            }
        }))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "rejected_untrusted_price");
    sqlx::query(
        "DELETE FROM stripe_subscriptions WHERE stripe_subscription_id = 'sub_retired_pd_1'",
    )
    .execute(&db)
    .await
    .unwrap();

    // 6. Pause and resume events.
    let (code, body) = wh
        .post_event(&sub_event(
            "evt_sub_pause_1",
            "customer.subscription.paused",
            t + 25,
            "sub_res_1",
            "cus_test_1",
            "paused",
            TEST_STARTER_PRICE,
            false,
            Some(org_id),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "applied");
    assert_eq!(
        org_plan_status(&db, org_id).await,
        ("starter".into(), "past_due".into())
    );
    assert!(!subscription_active(&db, ws_id).await);

    let (code, body) = wh
        .post_event(&sub_event(
            "evt_sub_resume_1",
            "customer.subscription.resumed",
            t + 30,
            "sub_res_1",
            "cus_test_1",
            "active",
            TEST_STARTER_PRICE,
            false,
            Some(org_id),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "applied");
    assert_eq!(
        org_plan_status(&db, org_id).await,
        ("starter".into(), "active".into())
    );
    assert!(subscription_active(&db, ws_id).await);

    // 7. Scheduled cancel, before-period-end reactivation, final cancel, and resubscription.
    let (code, body) = wh
        .post_event(&sub_event(
            "evt_sched_cancel_1",
            "customer.subscription.updated",
            t + 35,
            "sub_res_1",
            "cus_test_1",
            "active",
            TEST_STARTER_PRICE,
            true,
            Some(org_id),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "applied");
    let st_cancel_pend = with_test_config(Some(cfg.clone()), async {
        manage(
            &db,
            org_id,
            "owner@resilient.invalid",
            "billing_status",
            &json!({}),
        )
        .await
    })
    .await
    .unwrap();
    assert_eq!(st_cancel_pend["cancel_at_period_end"], true);
    assert_eq!(st_cancel_pend["can_checkout"], false);
    assert_eq!(st_cancel_pend["can_portal"], true);

    let (code, body) = wh
        .post_event(&sub_event(
            "evt_sched_reactivate_1",
            "customer.subscription.updated",
            t + 40,
            "sub_res_1",
            "cus_test_1",
            "active",
            TEST_STARTER_PRICE,
            false,
            Some(org_id),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "applied");
    let st_reactivated = with_test_config(Some(cfg.clone()), async {
        manage(
            &db,
            org_id,
            "owner@resilient.invalid",
            "billing_status",
            &json!({}),
        )
        .await
    })
    .await
    .unwrap();
    assert_eq!(st_reactivated["cancel_at_period_end"], false);

    let (code, body) = wh
        .post_event(&sub_event(
            "evt_final_cancel_1",
            "customer.subscription.deleted",
            t + 50,
            "sub_res_1",
            "cus_test_1",
            "canceled",
            TEST_STARTER_PRICE,
            true,
            Some(org_id),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "applied");
    assert_eq!(
        org_plan_status(&db, org_id).await,
        ("starter".into(), "canceled".into())
    );
    assert!(!subscription_active(&db, ws_id).await);

    // Late invoice.paid can never resurrect a canceled subscription.
    let (code, body) = wh
        .post_event(&json!({
            "id": "evt_inv_zombie_paid",
            "type": "invoice.paid",
            "created": t + 60,
            "livemode": false,
            "data": {
                "object": {
                    "id": "in_zombie_1",
                    "customer": "cus_test_1",
                    "subscription": "sub_res_1",
                    "billing_reason": "subscription_cycle",
                    "status": "paid",
                    "paid": true,
                    "livemode": false,
                }
            }
        }))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "stale");
    assert!(!subscription_active(&db, ws_id).await);

    // Resubscribe after final cancellation.
    let resub = with_test_config(Some(cfg), async {
        manage(
            &db,
            org_id,
            "owner@resilient.invalid",
            "checkout",
            &json!({"plan": "agency"}),
        )
        .await
    })
    .await
    .unwrap();
    assert!(resub["url"].as_str().unwrap().contains("cs_test_session_2"));
    let (code, body) = wh
        .post_event(&sub_event(
            "evt_resub_act_2",
            "customer.subscription.created",
            t + 70,
            "sub_res_2",
            "cus_test_1",
            "active",
            TEST_AGENCY_PRICE,
            false,
            Some(org_id),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "applied");
    assert_eq!(
        org_plan_status(&db, org_id).await,
        ("agency".into(), "active".into())
    );
    assert!(subscription_active(&db, ws_id).await);
}

#[sqlx::test]
async fn over_limit_downgrade_and_recovery_transitions(db: PgPool) {
    let org_id = create_org(
        &db,
        "Overlimit Agency",
        "agency",
        Some("owner@overlimit.invalid"),
        "trial",
        "trialing",
    )
    .await;
    let (ws1, owner_actor_id) = create_member(
        &db,
        org_id,
        "Client Alpha",
        "owner@overlimit.invalid",
        "owner",
        true,
    )
    .await;
    let (ws2, _) = create_member(
        &db,
        org_id,
        "Client Beta",
        "owner@overlimit.invalid",
        "owner",
        true,
    )
    .await;
    let (ws3, _) = create_member(
        &db,
        org_id,
        "Client Gamma",
        "owner@overlimit.invalid",
        "owner",
        true,
    )
    .await;

    // Add 5 extra distinct seats on ws1 (6 active seats total; Starter cap is 5).
    for i in 1..=5 {
        add_workspace_member(
            &db,
            ws1,
            &format!("seat{i}@overlimit.invalid"),
            "operator",
            true,
        )
        .await;
    }
    // Add contacts across client workspaces to confirm preservation across downgrade.
    sqlx::query(
        "INSERT INTO contacts(workspace_id, name, email) \
         VALUES ($1, 'Contact One', 'c1@overlimit.invalid'), \
                ($2, 'Contact Two', 'c2@overlimit.invalid')",
    )
    .bind(ws1)
    .bind(ws2)
    .execute(&db)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO stripe_customers(organization_id, stripe_customer_id, stripe_mode) \
         VALUES ($1, 'cus_over_1', 'test')",
    )
    .bind(org_id)
    .execute(&db)
    .await
    .unwrap();

    let stripe = MockStripeServer::start().await;
    let cfg = stripe.config(Some(TEST_RAILWAY_DOMAIN));
    let wh = WebhookServer::start(db.clone(), Some(cfg.clone())).await;
    let owner_actor = load_actor(&db, owner_actor_id).await;
    let worker = crate::crm::WorkerHealth::new();
    let t = Utc::now().timestamp();

    // Activate Agency plan: 3 workspaces <= 50, 6 seats <= 250, 2 contacts <= 250_000.
    let (code, body) = wh
        .post_event(&sub_event(
            "evt_over_agency_1",
            "customer.subscription.created",
            t,
            "sub_over_1",
            "cus_over_1",
            "active",
            TEST_AGENCY_PRICE,
            false,
            Some(org_id),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "applied");

    let agency_status = with_test_config(Some(cfg.clone()), async {
        manage(
            &db,
            org_id,
            "owner@overlimit.invalid",
            "billing_status",
            &json!({}),
        )
        .await
    })
    .await
    .unwrap();
    assert_eq!(agency_status["over_limit"]["any"], false);
    assert_eq!(
        agency_status["plans"]["starter"]["fits_current_usage"],
        false
    );
    assert_eq!(
        agency_status["plans"]["starter"]["exceeded_resources"],
        json!(["workspaces", "seats"])
    );
    assert_eq!(agency_status["plans"]["agency"]["fits_current_usage"], true);

    // Downgrade Agency -> Starter via webhook: existing records survive, new growth is blocked.
    let (code, body) = wh
        .post_event(&sub_event(
            "evt_over_starter_2",
            "customer.subscription.updated",
            t + 10,
            "sub_over_1",
            "cus_over_1",
            "active",
            TEST_STARTER_PRICE,
            false,
            Some(org_id),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "applied");
    assert_eq!(
        org_plan_status(&db, org_id).await,
        ("starter".into(), "active".into())
    );

    let starter_status = with_test_config(Some(cfg.clone()), async {
        manage(
            &db,
            org_id,
            "owner@overlimit.invalid",
            "billing_status",
            &json!({}),
        )
        .await
    })
    .await
    .unwrap();
    assert_eq!(starter_status["over_limit"]["any"], true);
    assert_eq!(starter_status["over_limit"]["workspaces"]["used"], 3);
    assert_eq!(starter_status["over_limit"]["workspaces"]["limit"], 1);
    assert_eq!(starter_status["over_limit"]["workspaces"]["exceeded"], true);
    assert_eq!(starter_status["over_limit"]["workspaces"]["excess"], 2);
    assert_eq!(starter_status["over_limit"]["seats"]["used"], 6);
    assert_eq!(starter_status["over_limit"]["seats"]["limit"], 5);
    assert_eq!(starter_status["over_limit"]["seats"]["exceeded"], true);
    assert_eq!(starter_status["over_limit"]["seats"]["excess"], 1);
    assert_eq!(starter_status["over_limit"]["contacts"]["used"], 2);
    assert_eq!(starter_status["over_limit"]["contacts"]["exceeded"], false);

    // Creating a new workspace is blocked while over Starter's 1-workspace cap.
    assert!(
        crate::tenants::manage(
            &db,
            &owner_actor,
            "create_workspace",
            &json!({"name": "Client Delta", "request_id": Uuid::new_v4()}),
            &worker,
        )
        .await
        .is_err()
    );
    // Inviting a 7th seat is blocked while over Starter's 5-seat cap.
    assert!(
        crate::tenant_access::manage(
            &db,
            &owner_actor,
            "invite",
            &json!({"email": "seat6@overlimit.invalid", "role": "operator"}),
        )
        .await
        .is_err()
    );

    // Revoking excess seats succeeds while over limit and clears the seats over-limit flag.
    for email in ["seat4@overlimit.invalid", "seat5@overlimit.invalid"] {
        crate::tenant_access::manage(&db, &owner_actor, "revoke", &json!({"email": email}))
            .await
            .unwrap();
    }
    let trimmed_status = with_test_config(Some(cfg.clone()), async {
        manage(
            &db,
            org_id,
            "owner@overlimit.invalid",
            "billing_status",
            &json!({}),
        )
        .await
    })
    .await
    .unwrap();
    assert_eq!(trimmed_status["over_limit"]["seats"]["used"], 4);
    assert_eq!(trimmed_status["over_limit"]["seats"]["exceeded"], false);
    assert_eq!(trimmed_status["over_limit"]["workspaces"]["exceeded"], true);
    assert_eq!(trimmed_status["over_limit"]["any"], true);

    // Now that seats are below Starter's 5-seat cap, inviting a 5th active seat succeeds.
    crate::tenant_access::manage(
        &db,
        &owner_actor,
        "invite",
        &json!({"email": "seat6@overlimit.invalid", "role": "operator"}),
    )
    .await
    .unwrap();

    // Upgrading back to Agency clears workspace over-limit and restores workspace creation.
    let (code, body) = wh
        .post_event(&sub_event(
            "evt_over_agency_3",
            "customer.subscription.updated",
            t + 20,
            "sub_over_1",
            "cus_over_1",
            "active",
            TEST_AGENCY_PRICE,
            false,
            Some(org_id),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "applied");
    let upgraded_status = with_test_config(Some(cfg.clone()), async {
        manage(
            &db,
            org_id,
            "owner@overlimit.invalid",
            "billing_status",
            &json!({}),
        )
        .await
    })
    .await
    .unwrap();
    assert_eq!(upgraded_status["over_limit"]["any"], false);

    crate::tenants::manage(
        &db,
        &owner_actor,
        "create_workspace",
        &json!({"name": "Client Delta", "request_id": Uuid::new_v4()}),
        &worker,
    )
    .await
    .unwrap();

    // Cancellation stops regular writes across all client workspaces while keeping safety stops.
    let (code, body) = wh
        .post_event(&sub_event(
            "evt_over_cancel_4",
            "customer.subscription.deleted",
            t + 30,
            "sub_over_1",
            "cus_over_1",
            "canceled",
            TEST_AGENCY_PRICE,
            false,
            Some(org_id),
        ))
        .await;
    assert_eq!(code, 200);
    assert_eq!(body["outcome"], "applied");
    assert!(!subscription_active(&db, ws1).await);
    assert!(!subscription_active(&db, ws3).await);
    assert!(
        crate::tenants::authorize_command(&db, &owner_actor, "contact_create", &json!({}))
            .await
            .is_err()
    );
    assert!(
        crate::tenants::authorize_command(
            &db,
            &owner_actor,
            "contact_update",
            &json!({"suppressed": true}),
        )
        .await
        .is_ok()
    );

    // Resubscription checkout for Starter surfaces the over-limit warning in the response.
    let resub_starter = with_test_config(Some(cfg), async {
        manage(
            &db,
            org_id,
            "owner@overlimit.invalid",
            "checkout",
            &json!({"plan": "starter"}),
        )
        .await
    })
    .await
    .unwrap();
    assert_eq!(resub_starter["plan"], "starter");
    assert_eq!(resub_starter["over_limit"]["any"], true);
    assert_eq!(resub_starter["over_limit"]["workspaces"]["used"], 4);
    assert_eq!(resub_starter["over_limit"]["workspaces"]["limit"], 1);
    assert_eq!(resub_starter["over_limit"]["workspaces"]["excess"], 3);
}

#[test]
fn over_limit_boundary_math_matches_plan_limits() {
    let exact_starter = OrgUsageRow {
        workspaces: 1,
        seats: 5,
        contacts: 10_000,
    };
    let summary = over_limit_summary(exact_starter, "starter");
    assert_eq!(summary["any"], false);
    assert_eq!(summary["workspaces"]["exceeded"], false);
    assert_eq!(summary["seats"]["exceeded"], false);
    assert_eq!(summary["contacts"]["exceeded"], false);

    let fit_starter = plan_fit_json(exact_starter, BillingPlan::Starter);
    assert_eq!(fit_starter["fits_current_usage"], true);
    assert_eq!(fit_starter["exceeded_resources"], json!([]));

    let over_all_starter = OrgUsageRow {
        workspaces: 2,
        seats: 6,
        contacts: 10_001,
    };
    let over_summary = over_limit_summary(over_all_starter, "starter");
    assert_eq!(over_summary["any"], true);
    assert_eq!(over_summary["workspaces"]["excess"], 1);
    assert_eq!(over_summary["seats"]["excess"], 1);
    assert_eq!(over_summary["contacts"]["excess"], 1);

    let unfit_starter = plan_fit_json(over_all_starter, BillingPlan::Starter);
    assert_eq!(unfit_starter["fits_current_usage"], false);
    assert_eq!(
        unfit_starter["exceeded_resources"],
        json!(["workspaces", "seats", "contacts"])
    );

    let fit_agency = plan_fit_json(over_all_starter, BillingPlan::Agency);
    assert_eq!(fit_agency["fits_current_usage"], true);
    assert_eq!(fit_agency["exceeded_resources"], json!([]));

    let over_agency = OrgUsageRow {
        workspaces: 51,
        seats: 251,
        contacts: 250_001,
    };
    let unfit_agency = plan_fit_json(over_agency, BillingPlan::Agency);
    assert_eq!(unfit_agency["fits_current_usage"], false);
    assert_eq!(
        unfit_agency["exceeded_resources"],
        json!(["workspaces", "seats", "contacts"])
    );
}
