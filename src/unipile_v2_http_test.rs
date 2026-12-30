//! Disposable loopback contract tests for Unipile V2 HTTP account lifecycle, strict production
//! host pinning (`https://api.unipile.com`), provider identity & scope normalization
//! (`linkedin`, `google`, `outlook`, `imap`), V1 preservation, and V2 hosted callback mapping.

use super::v2::{
    V2AuthLinkTarget, V2AuthProviders, V2CreateAuthLinkRequest, V2ListAccountsQuery,
    create_auth_link, evaluate_oauth_scopes, extract_v2_callback_state, list_accounts_filtered,
    map_v2_hosted_callback_json, map_v2_hosted_redirect_query,
};
use super::*;
use crate::unipile::{
    AccountStatus, account_type_matches_channel, normalize_remote_account,
    verify_remote_account_identity,
};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use std::collections::{BTreeMap, HashMap};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

const TEST_V2_KEY: &str = "fictional-unipile-v2-test-key";
const TEST_V2_WEBHOOK_SECRET: &str = "fictional-unipile-v2-webhook-secret";

#[derive(Default)]
struct MockV2State {
    accounts: BTreeMap<String, Value>,
    account_error_responses: HashMap<String, (StatusCode, Value)>,
    delete_responses: HashMap<String, (StatusCode, Value)>,
    redirect_accounts: BTreeSet<String>,
    requests: Vec<(String, String, BTreeMap<String, String>, Value)>,
}

struct MockUnipileV2 {
    base_url: String,
    state: Arc<Mutex<MockV2State>>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for MockUnipileV2 {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl MockUnipileV2 {
    async fn start() -> Self {
        let state = Arc::new(Mutex::new(MockV2State::default()));
        let app = Router::new()
            .route("/v2/auth/link", post(mock_v2_create_auth_link))
            .route("/v2/accounts", get(mock_v2_list_accounts))
            .route("/v2/accounts/{id}", get(mock_v2_get_account))
            .route("/v2/accounts/{id}", delete(mock_v2_delete_account))
            // Also mount V1 routes on the same mock server to prove V1/V2 path isolation.
            .route("/api/v1/accounts/{id}", get(mock_v1_get_account))
            .route("/api/v1/accounts", get(mock_v1_list_accounts))
            .route("/api/v1/accounts/{id}", delete(mock_v1_delete_account))
            .route("/api/v1/hosted/accounts/link", post(mock_v1_hosted_link))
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
        let cfg = UnipileConfig::loopback_for_testing_v2(
            &self.base_url,
            TEST_V2_KEY,
            Some(TEST_V2_WEBHOOK_SECRET.to_owned()),
        )
        .unwrap();
        UnipileClient::new(cfg).unwrap()
    }

    fn v2_scoped_client(&self, scope_id: &str) -> UnipileClient {
        let cfg = UnipileConfig::loopback_for_testing_v2(
            &self.base_url,
            TEST_V2_KEY,
            Some(TEST_V2_WEBHOOK_SECRET.to_owned()),
        )
        .unwrap()
        .with_account_scope_id(scope_id)
        .unwrap();
        UnipileClient::new(cfg).unwrap()
    }

    fn v1_client(&self) -> UnipileClient {
        let cfg = UnipileConfig::loopback_for_testing(
            &self.base_url,
            TEST_V2_KEY,
            Some(TEST_V2_WEBHOOK_SECRET.to_owned()),
        )
        .unwrap();
        UnipileClient::new(cfg).unwrap()
    }

    fn insert_account(&self, id: &str, acct: Value) {
        self.state
            .lock()
            .unwrap()
            .accounts
            .insert(id.to_owned(), acct);
    }

    fn requests(&self) -> Vec<(String, String, BTreeMap<String, String>, Value)> {
        self.state.lock().unwrap().requests.clone()
    }
}

fn check_api_key(headers: &HeaderMap) -> Option<Response> {
    let ok = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == TEST_V2_KEY);
    if ok {
        None
    } else {
        Some(
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({
                    "object": "Error",
                    "type": "api/missing_authorization",
                    "status": 401,
                    "title": "Unauthorized",
                    "detail": "Missing or invalid API key",
                    "req_id": "req_auth_fail"
                })),
            )
                .into_response(),
        )
    }
}

async fn mock_v2_create_auth_link(
    State(state): State<Arc<Mutex<MockV2State>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Some(err) = check_api_key(&headers) {
        return err;
    }
    state.lock().unwrap().requests.push((
        "POST".into(),
        "/v2/auth/link".into(),
        BTreeMap::new(),
        body.clone(),
    ));
    let obj = body.as_object().unwrap();
    // Enforce Unipile V2 OpenAPI additionalProperties:false + mutual exclusivity on the mock server.
    let allowed_create = [
        "expires_on",
        "redirect_uri",
        "providers",
        "state",
        "domain",
        "config",
        "account_scope_id",
    ];
    let allowed_reconnect = [
        "expires_on",
        "redirect_uri",
        "account_id",
        "state",
        "domain",
        "config",
    ];
    let has_providers = obj.contains_key("providers");
    let has_account_id = obj.contains_key("account_id");
    if has_providers == has_account_id {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "object": "Error",
                "type": "api/invalid_parameters",
                "status": 400,
                "title": "Bad Request",
                "detail": "Exactly one of providers or account_id is required"
            })),
        )
            .into_response();
    }
    let allowed: &[&str] = if has_providers {
        &allowed_create
    } else {
        &allowed_reconnect
    };
    for key in obj.keys() {
        if !allowed.contains(&key.as_str()) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "object": "Error",
                    "type": "api/invalid_parameters",
                    "status": 400,
                    "title": "Bad Request",
                    "detail": format!("Unexpected property '{key}'")
                })),
            )
                .into_response();
        }
    }
    if !obj.contains_key("expires_on") || !obj.contains_key("redirect_uri") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "object": "Error",
                "type": "api/invalid_parameters",
                "status": 400,
                "title": "Bad Request",
                "detail": "expires_on and redirect_uri are required"
            })),
        )
            .into_response();
    }
    (
        StatusCode::OK,
        Json(json!({
            "object": "HostedAuthLink",
            "link": "https://auth.unipile.com/v2-fictional-session"
        })),
    )
        .into_response()
}

async fn mock_v2_list_accounts(
    State(state): State<Arc<Mutex<MockV2State>>>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    if let Some(err) = check_api_key(&headers) {
        return err;
    }
    let mut s = state.lock().unwrap();
    s.requests.push((
        "GET".into(),
        "/v2/accounts".into(),
        query.clone(),
        Value::Null,
    ));
    let scope_filter = query.get("account_scope_id").map(String::as_str);
    let provider_filter = query.get("provider").map(String::as_str);
    let status_filter = query.get("status").map(String::as_str);
    let offset: usize = query
        .get("offset")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let limit: usize = query
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(20);

    let filtered: Vec<Value> = s
        .accounts
        .values()
        .filter(|acct| match scope_filter {
            None => true,
            Some("none") => acct.get("account_scope_id").is_none_or(Value::is_null),
            Some(sc) => acct["account_scope_id"].as_str() == Some(sc),
        })
        .filter(|acct| provider_filter.is_none_or(|p| acct["provider"].as_str() == Some(p)))
        .filter(|acct| status_filter.is_none_or(|st| acct["status"].as_str() == Some(st)))
        .cloned()
        .collect();
    let total = filtered.len();
    let page: Vec<Value> = filtered.into_iter().skip(offset).take(limit).collect();
    let has_more = offset + page.len() < total;
    (
        StatusCode::OK,
        Json(json!({
            "object": "Accounts",
            "data": page,
            "has_more": has_more
        })),
    )
        .into_response()
}

async fn mock_v2_get_account(
    State(state): State<Arc<Mutex<MockV2State>>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Some(err) = check_api_key(&headers) {
        return err;
    }
    let mut s = state.lock().unwrap();
    s.requests.push((
        "GET".into(),
        format!("/v2/accounts/{id}"),
        BTreeMap::new(),
        Value::Null,
    ));
    if s.redirect_accounts.contains(&id) {
        return (
            StatusCode::FOUND,
            [("location", "https://evil.example.invalid/steal")],
            "",
        )
            .into_response();
    }
    if let Some((status, body)) = s.account_error_responses.get(&id).cloned() {
        return (status, Json(body)).into_response();
    }
    match s.accounts.get(&id).cloned() {
        Some(acct) => (StatusCode::OK, Json(acct)).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({
                "object": "Error",
                "type": "api/resource_not_found",
                "status": 404,
                "title": "Not Found",
                "detail": "Account not found"
            })),
        )
            .into_response(),
    }
}

async fn mock_v2_delete_account(
    State(state): State<Arc<Mutex<MockV2State>>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    if let Some(err) = check_api_key(&headers) {
        return err;
    }
    let mut s = state.lock().unwrap();
    s.requests.push((
        "DELETE".into(),
        format!("/v2/accounts/{id}"),
        query,
        Value::Null,
    ));
    if s.redirect_accounts.contains(&id) {
        return (
            StatusCode::TEMPORARY_REDIRECT,
            [("location", "https://evil.example.invalid/steal")],
            "",
        )
            .into_response();
    }
    if let Some((status, body)) = s.delete_responses.remove(&id) {
        return (status, Json(body)).into_response();
    }
    if s.accounts.remove(&id).is_some() {
        (StatusCode::OK, Json(json!({"success": true}))).into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(json!({
                "object": "Error",
                "type": "api/resource_not_found",
                "status": 404,
                "title": "Not Found",
                "detail": "Account already removed"
            })),
        )
            .into_response()
    }
}

async fn mock_v1_get_account(
    State(state): State<Arc<Mutex<MockV2State>>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Some(err) = check_api_key(&headers) {
        return err;
    }
    state.lock().unwrap().requests.push((
        "GET".into(),
        format!("/api/v1/accounts/{id}"),
        BTreeMap::new(),
        Value::Null,
    ));
    (
        StatusCode::OK,
        Json(json!({
            "object": "Account",
            "id": id,
            "type": "GOOGLE_OAUTH",
            "name": "v1@example.invalid",
            "sources": [{"id": "mb_v1", "status": "OK"}],
            "connection_params": {"mail": {"id": "mb_v1", "username": "v1@example.invalid"}}
        })),
    )
        .into_response()
}

async fn mock_v1_list_accounts(
    State(state): State<Arc<Mutex<MockV2State>>>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    if let Some(err) = check_api_key(&headers) {
        return err;
    }
    state.lock().unwrap().requests.push((
        "GET".into(),
        "/api/v1/accounts".into(),
        query,
        Value::Null,
    ));
    (StatusCode::OK, Json(json!({"items": [], "cursor": null}))).into_response()
}

async fn mock_v1_delete_account(
    State(state): State<Arc<Mutex<MockV2State>>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    if let Some(err) = check_api_key(&headers) {
        return err;
    }
    state.lock().unwrap().requests.push((
        "DELETE".into(),
        format!("/api/v1/accounts/{id}"),
        query,
        Value::Null,
    ));
    (StatusCode::OK, Json(json!({"object": "AccountDeleted"}))).into_response()
}

async fn mock_v1_hosted_link(
    State(state): State<Arc<Mutex<MockV2State>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Some(err) = check_api_key(&headers) {
        return err;
    }
    state.lock().unwrap().requests.push((
        "POST".into(),
        "/api/v1/hosted/accounts/link".into(),
        BTreeMap::new(),
        body,
    ));
    (
        StatusCode::OK,
        Json(json!({"url": "https://account.unipile.com/v1-fictional"})),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// 1. Config, Opt-in (`COMET_UNIPILE_V2=1`), Host Pinning, and Allowlist Isolation
// ---------------------------------------------------------------------------

#[test]
fn v2_opt_in_enforces_production_host_pinning_and_allowlist() {
    let ws = Uuid::new_v4();
    let allowlist = WorkspaceCredentialAllowlist::from_json(
        &json!({ws.to_string(): ["env:UNIPILE_V2_OWN"]}).to_string(),
    )
    .unwrap();

    // Unset or non-"1" values keep V1.
    for non_v2 in [
        None,
        Some(""),
        Some("0"),
        Some("false"),
        Some("true"),
        Some("2"),
    ] {
        assert!(
            !parse_unipile_v2_flag(non_v2),
            "unexpected v2 for {non_v2:?}"
        );
    }
    assert!(parse_unipile_v2_flag(Some("1")));
    assert!(parse_unipile_v2_flag(Some(" 1 ")));

    // Unauthorized aliases still perform ZERO env lookups even in V2 setups.
    let calls = AtomicUsize::new(0);
    assert!(
        UnipileConfig::from_workspace_credential_ref_with_lookup(
            ws,
            "env:UNIPILE_OTHER",
            &allowlist,
            DsnPolicy::ProductionHttpsOnly,
            |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                Some("1".into())
            },
        )
        .is_err()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Production V2 with COMET_UNIPILE_V2=1 defaults to https://api.unipile.com when <ALIAS>_DSN is omitted.
    let mut env_map: HashMap<String, String> = HashMap::new();
    env_map.insert(UNIPILE_V2_ENV.to_owned(), "1".to_owned());
    env_map.insert(
        "UNIPILE_V2_OWN_API_KEY".to_owned(),
        "fictional-secret-v2-key".to_owned(),
    );
    env_map.insert(
        "UNIPILE_V2_OWN_ACCOUNT_SCOPE_ID".to_owned(),
        "scope_own_01".to_owned(),
    );
    let cfg = UnipileConfig::from_workspace_credential_ref_with_lookup(
        ws,
        "env:UNIPILE_V2_OWN",
        &allowlist,
        DsnPolicy::ProductionHttpsOnly,
        |k| env_map.get(k).cloned(),
    )
    .unwrap();
    assert!(cfg.is_v2());
    assert_eq!(cfg.dsn_base(), UNIPILE_V2_PRODUCTION_DSN);
    assert_eq!(cfg.account_scope_id(), Some("scope_own_01"));
    let dbg = format!("{cfg:?}");
    assert!(!dbg.contains("fictional-secret-v2-key"));
    assert!(dbg.contains("[REDACTED]"));

    let client = UnipileClient::new(cfg).unwrap();
    assert!(client.is_v2());

    // Explicit https://api.unipile.com (and normalized :443 / trailing slash) is accepted in V2 production.
    for valid_v2 in [
        "https://api.unipile.com",
        "https://api.unipile.com/",
        "https://api.unipile.com:443",
        "https://API.UNIPILE.COM",
    ] {
        env_map.insert("UNIPILE_V2_OWN_DSN".to_owned(), valid_v2.to_owned());
        let ok_cfg = UnipileConfig::from_workspace_credential_ref_with_lookup(
            ws,
            "env:UNIPILE_V2_OWN",
            &allowlist,
            DsnPolicy::ProductionHttpsOnly,
            |k| env_map.get(k).cloned(),
        )
        .unwrap();
        assert_eq!(ok_cfg.dsn_base(), "https://api.unipile.com");
    }

    // Production V2 MUST refuse forwarding credentials to ANY other host/port — including V1 *.unipile.com DSNs!
    for forbidden_v2_prod_dsn in [
        "https://api12.unipile.com:13421",
        "https://api12.unipile.com",
        "https://sub.api.unipile.com",
        "https://api.unipile.com:8443",
        "https://api.unipile.com/v2",
        "http://api.unipile.com",
        "https://user:pass@api.unipile.com",
        "https://api.unipile.com?x=1",
        "https://api.unipile.com.evil.invalid",
        "https://127.0.0.1:4317",
    ] {
        env_map.insert(
            "UNIPILE_V2_OWN_DSN".to_owned(),
            forbidden_v2_prod_dsn.to_owned(),
        );
        assert!(
            UnipileConfig::from_workspace_credential_ref_with_lookup(
                ws,
                "env:UNIPILE_V2_OWN",
                &allowlist,
                DsnPolicy::ProductionHttpsOnly,
                |k| env_map.get(k).cloned(),
            )
            .is_err(),
            "V2 production must reject {forbidden_v2_prod_dsn}"
        );
    }

    // Calling .with_v2(true) on a V1 production config MUST also reject non-api.unipile.com hosts.
    let mut v1_map: HashMap<String, String> = HashMap::new();
    v1_map.insert("UNIPILE_V2_OWN_API_KEY".into(), "fictional-v1-key".into());
    v1_map.insert(
        "UNIPILE_V2_OWN_DSN".into(),
        "https://api12.unipile.com:13421".into(),
    );
    let v1_cfg = UnipileConfig::from_workspace_credential_ref_with_lookup(
        ws,
        "env:UNIPILE_V2_OWN",
        &allowlist,
        DsnPolicy::ProductionHttpsOnly,
        |k| v1_map.get(k).cloned(),
    )
    .unwrap();
    assert!(!v1_cfg.is_v2());
    assert!(v1_cfg.with_v2(true).is_err());

    // Loopback V2 policy rejects production https://api.unipile.com and requires an explicit loopback DSN.
    assert!(
        UnipileConfig::loopback_for_testing_v2("https://api.unipile.com", "key", None).is_err()
    );
    assert!(
        UnipileConfig::new_v2(
            None,
            "key".into(),
            None,
            None,
            None,
            DsnPolicy::LoopbackHttpOnly
        )
        .is_err()
    );
    let lb_cfg =
        UnipileConfig::loopback_for_testing_v2("http://127.0.0.1:19999", "key", None).unwrap();
    assert!(lb_cfg.is_v2());
    assert!(lb_cfg.is_loopback());

    // Forbidden alias suffix _ACCOUNT_SCOPE_ID is rejected.
    assert!(parse_unipile_credential_alias("env:UNIPILE_MAIN_ACCOUNT_SCOPE_ID").is_err());
}

// ---------------------------------------------------------------------------
// 2. Hosted Auth Create / Reconnect (`POST /v2/auth/link`) & V1 Preservation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn v2_hosted_auth_create_reconnect_and_v1_isolation() {
    let mock = MockUnipileV2::start().await;
    let v2 = mock.v2_scoped_client("scope_ws_1");
    let v1 = mock.v1_client();
    assert!(v2.is_v2());
    assert!(!v1.is_v2());

    // Create email hosted auth link: maps V1 uppercase GOOGLE/OUTLOOK/MAIL -> lowercase google/outlook/imap,
    // maps name -> state, normalizes expires_on to ISO 8601 UTC millis, sends redirect_uri + account_scope_id,
    // and omits all V1 fields.
    let create_req = HostedAuthLinkRequest {
        flow_type: "create".into(),
        providers: Some(vec!["GOOGLE".into(), "OUTLOOK".into(), "MAIL".into()]),
        reconnect_account: None,
        api_url: mock.base_url.clone(),
        expires_on: "2027-01-01T12:30:00+00:00".into(),
        name: "uni_state_create_token_0123456789abcdef".into(),
        notify_url: Some("http://127.0.0.1:4317/webhooks/unipile/hosted-auth".into()),
        success_redirect_url: Some("http://127.0.0.1:4317/auth/callback".into()),
        failure_redirect_url: None,
    };
    let resp = v2.create_hosted_auth_link(&create_req).await.unwrap();
    assert_eq!(
        resp.resolved_url(),
        Some("https://auth.unipile.com/v2-fictional-session")
    );

    let reqs = mock.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].0, "POST");
    assert_eq!(reqs[0].1, "/v2/auth/link");
    assert_eq!(
        reqs[0].3,
        json!({
            "expires_on": "2027-01-01T12:30:00.000Z",
            "redirect_uri": "http://127.0.0.1:4317/auth/callback",
            "providers": ["google", "outlook", "imap"],
            "state": "uni_state_create_token_0123456789abcdef",
            "account_scope_id": "scope_ws_1"
        })
    );

    // Reconnect link: sends account_id + state + redirect_uri, omits providers and account_scope_id.
    let reconnect_req = HostedAuthLinkRequest {
        flow_type: "reconnect".into(),
        providers: None,
        reconnect_account: Some("acc_li_01".into()),
        api_url: mock.base_url.clone(),
        expires_on: "2027-01-01T13:00:00Z".into(),
        name: "uni_state_reconn_token_0123456789abcdef".into(),
        notify_url: None,
        success_redirect_url: Some("http://127.0.0.1:4317/auth/callback".into()),
        failure_redirect_url: None,
    };
    let reconn_resp = v2.create_hosted_auth_link(&reconnect_req).await.unwrap();
    assert_eq!(
        reconn_resp.resolved_url(),
        Some("https://auth.unipile.com/v2-fictional-session")
    );
    let reqs = mock.requests();
    assert_eq!(
        reqs[1].3,
        json!({
            "expires_on": "2027-01-01T13:00:00.000Z",
            "redirect_uri": "http://127.0.0.1:4317/auth/callback",
            "account_id": "acc_li_01",
            "state": "uni_state_reconn_token_0123456789abcdef"
        })
    );

    // Missing redirect_uri fails closed before making an HTTP request.
    let missing_redirect = HostedAuthLinkRequest {
        success_redirect_url: None,
        failure_redirect_url: None,
        ..create_req.clone()
    };
    let err = v2
        .create_hosted_auth_link(&missing_redirect)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        ProviderCallError::Permanent {
            http_status: 400,
            ..
        }
    ));
    assert_eq!(mock.requests().len(), 2);

    // Mixing providers and reconnect_account fails closed client-side.
    let mixed = HostedAuthLinkRequest {
        reconnect_account: Some("acc_li_01".into()),
        ..create_req.clone()
    };
    assert!(v2.create_hosted_auth_link(&mixed).await.is_err());
    assert_eq!(mock.requests().len(), 2);

    // Native V2 create_auth_link supports wildcard selector "*:EMAILS" and provider config.
    let native_req = V2CreateAuthLinkRequest {
        target: V2AuthLinkTarget::Create {
            providers: V2AuthProviders::Single("*:EMAILS".into()),
            account_scope_id: None,
        },
        expires_on: "2027-01-01T14:00:00Z".into(),
        redirect_uri: "http://127.0.0.1:4317/auth/callback".into(),
        state: Some("uni_native_state_token_0123456789abcdef".into()),
        domain: None,
        config: Some(json!({
            "google": { "oauth_scope": ["openid", "email", "https://www.googleapis.com/auth/gmail.modify"] }
        })),
    };
    create_auth_link(&v2, &native_req).await.unwrap();
    let reqs = mock.requests();
    assert_eq!(reqs[2].3["providers"], json!("*:EMAILS"));
    assert_eq!(reqs[2].3["account_scope_id"], json!("scope_ws_1"));

    // Existing V1 client still calls /api/v1/... endpoints unchanged.
    let v1_resp = v1.create_hosted_auth_link(&create_req).await.unwrap();
    assert_eq!(
        v1_resp.resolved_url(),
        Some("https://account.unipile.com/v1-fictional")
    );
    let v1_acct = v1.get_account("acc_v1_only").await.unwrap();
    assert_eq!(v1_acct.account_type, "GOOGLE_OAUTH");
    let v1_list = v1.list_accounts(10, Some("cur_1")).await.unwrap();
    assert!(v1_list.items.is_empty());
    assert_eq!(
        v1.delete_account("acc_v1_only", true).await.unwrap(),
        DeleteAccountOutcome::Deleted
    );
    let reqs = mock.requests();
    assert_eq!(reqs[3].1, "/api/v1/hosted/accounts/link");
    assert_eq!(reqs[4].1, "/api/v1/accounts/acc_v1_only");
    assert_eq!(reqs[5].1, "/api/v1/accounts");
    assert_eq!(reqs[5].2.get("cursor").map(String::as_str), Some("cur_1"));
    assert_eq!(reqs[6].1, "/api/v1/accounts/acc_v1_only");
    assert_eq!(
        reqs[6].2.get("provider_session_revoke").map(String::as_str),
        Some("true")
    );
}

// ---------------------------------------------------------------------------
// 3. Authoritative Provider Identity & Scopes (`linkedin`, `google`, `outlook`, `imap`)
//    with ZERO extra provider calls beyond `GET /v2/accounts/{id}`
// ---------------------------------------------------------------------------

#[tokio::test]
async fn v2_get_account_normalizes_linkedin_google_outlook_imap_without_extra_calls() {
    let mock = MockUnipileV2::start().await;

    // 1. LinkedIn with ACo id and Sales Navigator running in metadata.products_connection_status.
    mock.insert_account(
        "acc_li_aco",
        json!({
            "object": "Account",
            "id": "acc_li_aco",
            "application_id": "app_test",
            "account_scope_id": "scope_own",
            "provider": "linkedin",
            "user_id": "ACoFictionalOwner01",
            "name": "Spoofed Display Name",
            "status": "running",
            "is_locked": false,
            "created_at": "2026-12-01T00:00:00.000Z",
            "metadata": {
                "connection_method": "unilogin",
                "products_connection_status": {
                    "classic": "running",
                    "sales_navigator": "running"
                }
            }
        }),
    );

    // 2. LinkedIn Classic with ACw id (no premium product).
    mock.insert_account(
        "acc_li_acw",
        json!({
            "object": "Account",
            "id": "acc_li_acw",
            "application_id": "app_test",
            "account_scope_id": "scope_own",
            "provider": "linkedin",
            "user_id": "ACwFictionalOwner02",
            "name": "Classic Owner",
            "status": "running",
            "is_locked": false,
            "created_at": "2026-12-01T00:00:00.000Z",
            "metadata": {
                "products_connection_status": {
                    "classic": "running"
                }
            }
        }),
    );

    // 3. Google with exact mailbox user_id + full Gmail OAuth scopes + products_connection_status.
    mock.insert_account(
        "acc_google_ok",
        json!({
            "object": "Account",
            "id": "acc_google_ok",
            "application_id": "app_test",
            "account_scope_id": "scope_own",
            "provider": "google",
            "user_id": "alice@example.invalid",
            "name": "Alice Display",
            "status": "running",
            "is_locked": false,
            "oauth_scope": "openid,email,https://www.googleapis.com/auth/gmail.modify",
            "created_at": "2026-12-01T00:00:00.000Z",
            "metadata": {
                "products_connection_status": {
                    "gmail": "running",
                    "calendar": "running"
                }
            }
        }),
    );

    // 4. Outlook with exact mailbox user_id + Mail.ReadWrite + Mail.Send OAuth scopes.
    mock.insert_account(
        "acc_outlook_ok",
        json!({
            "object": "Account",
            "id": "acc_outlook_ok",
            "application_id": "app_test",
            "account_scope_id": "scope_own",
            "provider": "outlook",
            "user_id": "outlook-real@example.invalid",
            "name": "Outlook Display",
            "status": "running",
            "is_locked": false,
            "oauth_scope": "User.Read,Mail.ReadWrite,Mail.Send",
            "created_at": "2026-12-01T00:00:00.000Z",
            "metadata": {
                "products_connection_status": {
                    "mail": "running"
                }
            }
        }),
    );

    // 5. IMAP with authoritative email user_id and initial_sync metadata.
    mock.insert_account(
        "acc_imap_ok",
        json!({
            "object": "Account",
            "id": "acc_imap_ok",
            "application_id": "app_test",
            "account_scope_id": "scope_own",
            "provider": "imap",
            "user_id": "imap-desk@example.invalid",
            "name": "IMAP Desk",
            "status": "running",
            "is_locked": false,
            "created_at": "2026-12-01T00:00:00.000Z",
            "metadata": {},
            "initial_sync": {
                "status": "completed",
                "started_at": "2026-12-01T00:00:05.000Z"
            }
        }),
    );

    let client = mock.v2_scoped_client("scope_own");

    // Verify LinkedIn ACo normalization + Comet identity verification & capability extraction.
    let li_aco = client.get_account("acc_li_aco").await.unwrap();
    assert_eq!(li_aco.account_type, "LINKEDIN");
    assert!(account_type_matches_channel(
        "linkedin",
        &li_aco.account_type
    ));
    assert_eq!(
        verify_remote_account_identity("linkedin", "ACoFictionalOwner01", &li_aco).unwrap(),
        "ACoFictionalOwner01"
    );
    // Display name must never satisfy LinkedIn handle verification.
    assert!(verify_remote_account_identity("linkedin", "Spoofed Display Name", &li_aco).is_err());
    let (li_status, li_raw, li_caps) = normalize_remote_account(&li_aco);
    assert_eq!(li_status, AccountStatus::Ok);
    assert_eq!(li_raw, "OK");
    assert_eq!(li_caps["inmail_supported"], json!(true));
    assert_eq!(
        li_aco.connection_params["v2"]["account_scope_id"],
        json!("scope_own")
    );
    assert_eq!(
        li_aco.connection_params["v2"]["products_connection_status"]["sales_navigator"],
        json!("running")
    );

    // Verify LinkedIn ACw classic normalization (inmail_supported = false).
    let li_acw = client.get_account("acc_li_acw").await.unwrap();
    assert_eq!(
        verify_remote_account_identity("linkedin", "ACwFictionalOwner02", &li_acw).unwrap(),
        "ACwFictionalOwner02"
    );
    let (acw_status, _, acw_caps) = normalize_remote_account(&li_acw);
    assert_eq!(acw_status, AccountStatus::Ok);
    assert_eq!(acw_caps["inmail_supported"], json!(false));

    // Verify Google normalization.
    let g = client.get_account("acc_google_ok").await.unwrap();
    assert_eq!(g.account_type, "GOOGLE");
    assert!(account_type_matches_channel("email", &g.account_type));
    assert_eq!(
        verify_remote_account_identity("email", "alice@example.invalid", &g).unwrap(),
        "alice@example.invalid"
    );
    let (g_status, _, g_caps) = normalize_remote_account(&g);
    assert_eq!(g_status, AccountStatus::Ok);
    assert_eq!(g_caps["provider_flavor"], json!("google_oauth"));
    assert_eq!(
        g.connection_params["v2"]["oauth_capabilities"]["can_send_email"],
        json!(true)
    );
    assert_eq!(
        g.connection_params["v2"]["oauth_capabilities"]["can_read_email"],
        json!(true)
    );

    // Verify Outlook normalization.
    let o = client.get_account("acc_outlook_ok").await.unwrap();
    assert_eq!(o.account_type, "OUTLOOK");
    assert!(account_type_matches_channel("email", &o.account_type));
    assert_eq!(
        verify_remote_account_identity("email", "outlook-real@example.invalid", &o).unwrap(),
        "outlook-real@example.invalid"
    );
    let (o_status, _, o_caps) = normalize_remote_account(&o);
    assert_eq!(o_status, AccountStatus::Ok);
    assert_eq!(o_caps["provider_flavor"], json!("outlook"));
    assert_eq!(
        o.connection_params["v2"]["oauth_capabilities"]["can_send_email"],
        json!(true)
    );

    // Verify IMAP normalization.
    let imap = client.get_account("acc_imap_ok").await.unwrap();
    assert_eq!(imap.account_type, "IMAP");
    assert!(account_type_matches_channel("email", &imap.account_type));
    assert_eq!(
        verify_remote_account_identity("email", "imap-desk@example.invalid", &imap).unwrap(),
        "imap-desk@example.invalid"
    );
    let (imap_status, _, imap_caps) = normalize_remote_account(&imap);
    assert_eq!(imap_status, AccountStatus::Ok);
    assert_eq!(imap_caps["provider_flavor"], json!("imap"));
    assert_eq!(
        imap.connection_params["v2"]["initial_sync"]["status"],
        json!("completed")
    );

    // Confirm exactly 5 HTTP calls total (1 GET /v2/accounts/{id} per account; ZERO extra calls).
    assert_eq!(mock.requests().len(), 5);
    assert!(
        mock.requests()
            .iter()
            .all(|(m, p, _, _)| m == "GET" && p.starts_with("/v2/accounts/"))
    );

    // Verify OAuth scope evaluation edge cases (Outlook Mail.Send alone is insufficient without Mail.ReadWrite).
    let outlook_missing_rw = evaluate_oauth_scopes("outlook", Some("User.Read,Mail.Send"));
    assert!(outlook_missing_rw.evaluated);
    assert!(!outlook_missing_rw.can_send_email);
    assert_eq!(
        outlook_missing_rw.missing_send_scopes,
        vec!["Mail.ReadWrite"]
    );

    let google_readonly = evaluate_oauth_scopes(
        "google",
        Some("openid email https://www.googleapis.com/auth/gmail.readonly"),
    );
    assert!(google_readonly.evaluated);
    assert!(!google_readonly.can_send_email);
    assert!(google_readonly.can_read_email);
    assert!(google_readonly.can_list_senders);
}

// ---------------------------------------------------------------------------
// 4. Fail-Closed Identity Spoofing, Scope Mismatch, Locked / Partial / Degraded Statuses,
//    Redirects, and V2 RFC 7807 Error Classification
// ---------------------------------------------------------------------------

#[tokio::test]
async fn v2_fail_closed_identity_scope_status_errors_and_redirect_refusal() {
    let mock = MockUnipileV2::start().await;

    // 1. Non-email user_id with spoofed email display name MUST fail closed (never trust display name).
    for (id, provider, uid) in [
        ("acc_imap_spoof", "imap", "opaque_imap_login_99"),
        ("acc_google_spoof", "google", "108234567890"),
        ("acc_outlook_spoof", "outlook", "9b1deb4d-3b7d-4bad-9bdd"),
    ] {
        mock.insert_account(
            id,
            json!({
                "object": "Account",
                "id": id,
                "provider": provider,
                "user_id": uid,
                "name": "victim@example.invalid",
                "status": "running",
                "is_locked": false,
                "metadata": {}
            }),
        );
    }

    // 2. Locked account (status="running" BUT is_locked=true) -> AccountStatus::Restricted.
    mock.insert_account(
        "acc_locked",
        json!({
            "object": "Account",
            "id": "acc_locked",
            "provider": "linkedin",
            "user_id": "ACoLocked01",
            "status": "running",
            "is_locked": true,
            "metadata": {
                "products_connection_status": { "classic": "running" }
            }
        }),
    );

    // 3. Partial LinkedIn account: classic running, sales_navigator disconnected -> CredentialsRequired & inmail_supported=false.
    mock.insert_account(
        "acc_partial",
        json!({
            "object": "Account",
            "id": "acc_partial",
            "provider": "linkedin",
            "user_id": "ACoPartial01",
            "status": "partial",
            "is_locked": false,
            "metadata": {
                "products_connection_status": {
                    "classic": "running",
                    "sales_navigator": "disconnected"
                }
            }
        }),
    );

    // 4. Disconnected account (V2 "disconnected" = credentials required) & Degraded Google account.
    mock.insert_account(
        "acc_disconnected",
        json!({
            "object": "Account",
            "id": "acc_disconnected",
            "provider": "google",
            "user_id": "reauth@example.invalid",
            "status": "disconnected",
            "is_locked": false,
            "metadata": {}
        }),
    );
    mock.insert_account(
        "acc_degraded",
        json!({
            "object": "Account",
            "id": "acc_degraded",
            "provider": "google",
            "user_id": "degraded@example.invalid",
            "status": "degraded",
            "is_locked": false,
            "metadata": {
                "products_connection_status": {
                    "gmail": "running",
                    "calendar": "errored"
                }
            }
        }),
    );

    // 5. Foreign scope account.
    mock.insert_account(
        "acc_foreign_scope",
        json!({
            "object": "Account",
            "id": "acc_foreign_scope",
            "account_scope_id": "scope_foreign",
            "provider": "google",
            "user_id": "other@example.invalid",
            "status": "running",
            "is_locked": false,
            "metadata": {}
        }),
    );

    // 6. V2 RFC 7807 error responses.
    {
        let mut s = mock.state.lock().unwrap();
        s.redirect_accounts.insert("acc_redirect".into());
        s.account_error_responses.insert(
            "acc_err_expired_key".into(),
            (
                StatusCode::UNAUTHORIZED,
                json!({
                    "object": "Error",
                    "type": "api/expired_authorization",
                    "status": 401,
                    "detail": "API key expired"
                }),
            ),
        );
        s.account_error_responses.insert(
            "acc_err_provider_auth".into(),
            (
                StatusCode::UNAUTHORIZED,
                json!({
                    "object": "Error",
                    "type": "provider/invalid_authorization",
                    "status": 401,
                    "detail": "Session requires re-authentication"
                }),
            ),
        );
        s.account_error_responses.insert(
            "acc_err_locked_sub".into(),
            (
                StatusCode::FORBIDDEN,
                json!({
                    "object": "Error",
                    "type": "api/inactive_subscription",
                    "status": 403,
                    "detail": "Organization subscription inactive"
                }),
            ),
        );
        s.account_error_responses.insert(
            "acc_err_429".into(),
            (
                StatusCode::TOO_MANY_REQUESTS,
                json!({
                    "object": "Error",
                    "type": "api/too_many_requests",
                    "status": 429,
                    "detail": "Rate limit exceeded"
                }),
            ),
        );
    }

    let client = mock.v2_client();

    for spoof_id in ["acc_imap_spoof", "acc_google_spoof", "acc_outlook_spoof"] {
        let acct = client.get_account(spoof_id).await.unwrap();
        assert!(
            verify_remote_account_identity("email", "victim@example.invalid", &acct).is_err(),
            "{spoof_id} must not trust display name"
        );
    }

    let locked = client.get_account("acc_locked").await.unwrap();
    let (locked_st, locked_raw, _) = normalize_remote_account(&locked);
    assert_eq!(locked_st, AccountStatus::Restricted);
    assert_eq!(locked_raw, "LOCKED");

    let partial = client.get_account("acc_partial").await.unwrap();
    let (partial_st, partial_raw, partial_caps) = normalize_remote_account(&partial);
    assert_eq!(partial_st, AccountStatus::CredentialsRequired);
    assert_eq!(partial_raw, "CREDENTIALS");
    assert_eq!(partial_caps["inmail_supported"], json!(false));

    let disc = client.get_account("acc_disconnected").await.unwrap();
    let (disc_st, disc_raw, _) = normalize_remote_account(&disc);
    assert_eq!(disc_st, AccountStatus::CredentialsRequired);
    assert_eq!(disc_raw, "CREDENTIALS");

    let deg = client.get_account("acc_degraded").await.unwrap();
    let (deg_st, deg_raw, _) = normalize_remote_account(&deg);
    assert_eq!(deg_st, AccountStatus::Stopped);
    assert_eq!(deg_raw, "ERROR");

    // Scoped client rejects foreign scope account fail-closed.
    let scoped = mock.v2_scoped_client("scope_own");
    let scope_err = scoped.get_account("acc_foreign_scope").await.unwrap_err();
    assert!(matches!(
        scope_err,
        ProviderCallError::Permanent { http_status: 403, ref code, .. }
            if code == "api/scope_mismatch"
    ));

    // Redirects on GET and DELETE are refused.
    let get_redir = client.get_account("acc_redirect").await.unwrap_err();
    assert!(matches!(
        get_redir,
        ProviderCallError::Permanent { ref code, .. } if code == "http/unexpected_redirect"
    ));
    let del_redir = client
        .delete_account("acc_redirect", true)
        .await
        .unwrap_err();
    assert!(matches!(
        del_redir,
        ProviderCallError::Permanent { ref code, .. } if code == "http/unexpected_redirect"
    ));

    // Verify V2 RFC 7807 error classification.
    assert!(matches!(
        client.get_account("acc_err_expired_key").await.unwrap_err(),
        ProviderCallError::Permanent { http_status: 401, ref code, .. }
            if code == "api/expired_authorization"
    ));
    assert!(matches!(
        client
            .get_account("acc_err_provider_auth")
            .await
            .unwrap_err(),
        ProviderCallError::Disconnected {
            account_status: AccountStatus::CredentialsRequired,
            http_status: 401,
            ..
        }
    ));
    assert!(matches!(
        client.get_account("acc_err_locked_sub").await.unwrap_err(),
        ProviderCallError::Disconnected {
            account_status: AccountStatus::Restricted,
            http_status: 403,
            ..
        }
    ));
    assert!(matches!(
        client.get_account("acc_err_429").await.unwrap_err(),
        ProviderCallError::Throttled {
            http_status: 429,
            ..
        }
    ));
}

// ---------------------------------------------------------------------------
// 5. Account List Pagination (`GET /v2/accounts`) & Disconnect (`DELETE /v2/accounts/{id}`)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn v2_list_accounts_pagination_scope_filter_and_delete() {
    let mock = MockUnipileV2::start().await;
    for (id, scope, provider, uid) in [
        ("acc_1", Some("scope_a"), "google", "a1@example.invalid"),
        ("acc_2", Some("scope_a"), "outlook", "a2@example.invalid"),
        ("acc_3", Some("scope_a"), "imap", "a3@example.invalid"),
        ("acc_4", Some("scope_b"), "linkedin", "ACoOther04"),
        ("acc_5", None, "google", "unscoped@example.invalid"),
    ] {
        mock.insert_account(
            id,
            json!({
                "object": "Account",
                "id": id,
                "account_scope_id": scope,
                "provider": provider,
                "user_id": uid,
                "status": "running",
                "is_locked": false,
                "metadata": {}
            }),
        );
    }

    let scoped = mock.v2_scoped_client("scope_a");
    let page1 = scoped.list_accounts(2, None).await.unwrap();
    assert_eq!(page1.items.len(), 2);
    assert_eq!(page1.items[0].id, "acc_1");
    assert_eq!(page1.items[1].id, "acc_2");
    assert_eq!(page1.cursor.as_deref(), Some("2"));

    let page2 = scoped
        .list_accounts(2, page1.cursor.as_deref())
        .await
        .unwrap();
    assert_eq!(page2.items.len(), 1);
    assert_eq!(page2.items[0].id, "acc_3");
    assert_eq!(page2.cursor, None);

    // Invalid non-numeric cursor fails closed.
    assert!(
        scoped
            .list_accounts(2, Some("not_an_offset"))
            .await
            .is_err()
    );

    // Unscoped client filtering by account_scope_id="none" returns only unscoped accounts.
    let unscoped_client = mock.v2_client();
    let none_page = list_accounts_filtered(
        &unscoped_client,
        &V2ListAccountsQuery {
            account_scope_id: Some("none".into()),
            ..V2ListAccountsQuery::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(none_page.items.len(), 1);
    assert_eq!(none_page.items[0].id, "acc_5");

    // V2 delete sends DELETE /v2/accounts/{id} with NO query params and handles 200 success=true, 404 AlreadyAbsent, and 200 success=false.
    assert_eq!(
        unscoped_client.delete_account("acc_1", true).await.unwrap(),
        DeleteAccountOutcome::Deleted
    );
    assert_eq!(
        unscoped_client
            .delete_account("acc_1", false)
            .await
            .unwrap(),
        DeleteAccountOutcome::AlreadyAbsent
    );
    let del_req = mock
        .requests()
        .into_iter()
        .find(|(m, p, _, _)| m == "DELETE" && p == "/v2/accounts/acc_1")
        .unwrap();
    assert!(
        del_req.2.is_empty(),
        "V2 DELETE /v2/accounts/{{id}} must not send V1 query parameters"
    );

    mock.state
        .lock()
        .unwrap()
        .delete_responses
        .insert("acc_2".into(), (StatusCode::OK, json!({"success": false})));
    let unconfirmed = unscoped_client
        .delete_account("acc_2", true)
        .await
        .unwrap_err();
    assert!(matches!(
        unconfirmed,
        ProviderCallError::Uncertain { ref code, .. } if code == "provider/delete_not_confirmed"
    ));
}

// ---------------------------------------------------------------------------
// 6. V2 Hosted Callback Mapping (`state` / `external_id` -> existing `name` / `state`)
// ---------------------------------------------------------------------------

#[test]
fn v2_hosted_callback_maps_state_and_external_id_to_existing_name() {
    // 1. Official V2 `account.add` webhook event with `payload.state`.
    let add_event = json!({
        "id": "evt_add_01",
        "account_id": "acc_li_new",
        "account_provider": "linkedin",
        "account_scope_id": "scope_own",
        "type": "account.add",
        "payload": {
            "state": "uni_tok_add_0123456789abcdef0123456789",
            "account": {
                "object": "Account",
                "id": "acc_li_new",
                "provider": "linkedin",
                "user_id": "ACwNewOwner01",
                "status": "running",
                "is_locked": false,
                "metadata": {
                    "products_connection_status": { "classic": "running" }
                }
            }
        }
    });
    let mapped_add = map_v2_hosted_callback_json(&add_event).unwrap();
    assert_eq!(mapped_add.status, "CREATION_SUCCESS");
    assert_eq!(mapped_add.account_id.as_deref(), Some("acc_li_new"));
    assert_eq!(mapped_add.name, "uni_tok_add_0123456789abcdef0123456789");
    assert_eq!(mapped_add.state(), "uni_tok_add_0123456789abcdef0123456789");
    assert_eq!(mapped_add.provider_type.as_deref(), Some("LINKEDIN"));
    assert_eq!(mapped_add.account_scope_id.as_deref(), Some("scope_own"));
    assert_eq!(mapped_add.event_id.as_deref(), Some("evt_add_01"));
    let embedded = mapped_add.account.as_ref().unwrap();
    assert_eq!(
        verify_remote_account_identity("linkedin", "ACwNewOwner01", embedded).unwrap(),
        "ACwNewOwner01"
    );
    assert!(!format!("{mapped_add:?}").contains("uni_tok_add_"));

    // 2. V2 `account.reconnect` webhook carrying `external_id` -> mapped to `name` / `state`.
    let reconn_event = json!({
        "id": "evt_reconn_02",
        "type": "account.reconnect",
        "payload": {
            "external_id": "uni_tok_reconn_fedcba9876543210fedcba",
            "account": {
                "object": "Account",
                "id": "acc_google_02",
                "provider": "google",
                "user_id": "owner@example.invalid",
                "status": "running",
                "is_locked": false,
                "metadata": {}
            }
        }
    });
    let mapped_reconn = map_v2_hosted_callback_json(&reconn_event).unwrap();
    assert_eq!(mapped_reconn.status, "RECONNECTED");
    let (st, aid, name) = mapped_reconn.to_notify_fields().unwrap();
    assert_eq!(st, "RECONNECTED");
    assert_eq!(aid, "acc_google_02");
    assert_eq!(name, "uni_tok_reconn_fedcba9876543210fedcba");
    assert_eq!(
        extract_v2_callback_state(&reconn_event),
        Some("uni_tok_reconn_fedcba9876543210fedcba")
    );

    // 3. Flat callback carrying `external_id`.
    let flat = json!({
        "status": "CREATION_SUCCESS",
        "account_id": "acc_imap_03",
        "provider": "imap",
        "external_id": "uni_tok_flat_external_id_0123456789ab"
    });
    let mapped_flat = map_v2_hosted_callback_json(&flat).unwrap();
    assert_eq!(mapped_flat.name, "uni_tok_flat_external_id_0123456789ab");
    assert_eq!(mapped_flat.provider_type.as_deref(), Some("IMAP"));

    // 4. V2 `redirect_uri` success query params (`?account_id=...&provider=...&state=...` and `external_id=...`).
    let mapped_q = map_v2_hosted_redirect_query(
        "?account_id=acc_outlook_04&provider=outlook&state=uni_tok_q_0123456789abcdef0123456789",
    )
    .unwrap();
    assert_eq!(mapped_q.status, "CREATION_SUCCESS");
    assert_eq!(mapped_q.account_id.as_deref(), Some("acc_outlook_04"));
    assert_eq!(mapped_q.provider_type.as_deref(), Some("OUTLOOK"));
    assert_eq!(mapped_q.name, "uni_tok_q_0123456789abcdef0123456789");

    let mapped_q_ext = map_v2_hosted_redirect_query(
        "account_id=acc_li_05&provider=linkedin&external_id=uni_tok_ext_0123456789abcdef0123456",
    )
    .unwrap();
    assert_eq!(mapped_q_ext.name, "uni_tok_ext_0123456789abcdef0123456");

    // 5. V2 `redirect_uri` error query params map to CREATION_FAIL with error_type/error_detail.
    let mapped_err = map_v2_hosted_redirect_query(
        "?error_type=api%2Falready_exists&error_title=Duplicate&state=uni_tok_err_0123456789abcdef012345",
    )
    .unwrap();
    assert_eq!(mapped_err.status, "CREATION_FAIL");
    assert_eq!(mapped_err.error_type.as_deref(), Some("api/already_exists"));
    assert_eq!(mapped_err.error_detail.as_deref(), Some("Duplicate"));
    assert_eq!(mapped_err.name, "uni_tok_err_0123456789abcdef012345");

    // 6. Conflicting duplicate query params or missing state fail closed.
    assert!(map_v2_hosted_redirect_query("?account_id=acc_1&state=tok_a&state=tok_b").is_err());
    assert!(map_v2_hosted_redirect_query("?account_id=acc_1&provider=google").is_err());
}

// ---------------------------------------------------------------------------
// 7. Self-Service Dedicated Scoped Config, Host Pinning & Allowlist Isolation
// ---------------------------------------------------------------------------

#[test]
fn self_service_config_opt_in_validation_host_pinning_and_allowlist_isolation() {
    let ws_ent = uuid::Uuid::new_v4();
    let lookup_from = |pairs: &[(&str, &str)]| {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |k: &str| map.get(k).cloned()
    };

    // 1. Default off returns Ok(None).
    assert!(
        SelfServiceUnipileConfig::from_lookup(DsnPolicy::ProductionHttpsOnly, lookup_from(&[]))
            .unwrap()
            .is_none()
    );

    // 2. Invalid flag fails closed; enabled without COMET_UNIPILE_V2=1 fails closed.
    assert!(
        SelfServiceUnipileConfig::from_lookup(
            DsnPolicy::ProductionHttpsOnly,
            lookup_from(&[(crate::live::SELF_SERVICE_MAILBOXES_ENV, "true")]),
        )
        .is_err()
    );
    assert!(
        SelfServiceUnipileConfig::from_lookup(
            DsnPolicy::ProductionHttpsOnly,
            lookup_from(&[
                (crate::live::SELF_SERVICE_MAILBOXES_ENV, "enabled"),
                (SELF_SERVICE_API_KEY_ENV, "fictional-ss-key-01"),
                (SELF_SERVICE_ACCOUNT_SCOPE_ID_ENV, "scope_self_service_01"),
            ]),
        )
        .is_err()
    );

    // 3. Requires dedicated API key and validated `scope_*` account_scope_id.
    assert!(
        SelfServiceUnipileConfig::from_lookup(
            DsnPolicy::ProductionHttpsOnly,
            lookup_from(&[
                (UNIPILE_V2_ENV, "1"),
                (crate::live::SELF_SERVICE_MAILBOXES_ENV, "enabled"),
                (SELF_SERVICE_ACCOUNT_SCOPE_ID_ENV, "scope_self_service_01"),
            ]),
        )
        .is_err()
    );
    assert!(
        SelfServiceUnipileConfig::from_lookup(
            DsnPolicy::ProductionHttpsOnly,
            lookup_from(&[
                (UNIPILE_V2_ENV, "1"),
                (crate::live::SELF_SERVICE_MAILBOXES_ENV, "enabled"),
                (SELF_SERVICE_API_KEY_ENV, "fictional-ss-key-01"),
                (SELF_SERVICE_ACCOUNT_SCOPE_ID_ENV, "not_a_scope"),
            ]),
        )
        .is_err()
    );

    // 4. Production defaults to https://api.unipile.com, rejects V1 shards and loopback, redacts secrets.
    let prod = SelfServiceUnipileConfig::from_lookup(
        DsnPolicy::ProductionHttpsOnly,
        lookup_from(&[
            (UNIPILE_V2_ENV, "1"),
            (crate::live::SELF_SERVICE_MAILBOXES_ENV, "enabled"),
            (SELF_SERVICE_API_KEY_ENV, "fictional-ss-prod-secret-key"),
            (SELF_SERVICE_ACCOUNT_SCOPE_ID_ENV, "scope_self_service_prod"),
            (
                "COMET_UNIPILE_HOSTED_AUTH_SECRET",
                "fictional-ss-webhook-secret-01",
            ),
        ]),
    )
    .unwrap()
    .unwrap();
    assert_eq!(prod.account_scope_id(), "scope_self_service_prod");
    assert_eq!(prod.unipile_config().dsn_base(), UNIPILE_V2_PRODUCTION_DSN);
    assert!(prod.unipile_config().is_v2());
    let dbg = format!("{prod:?}");
    assert!(!dbg.contains("fictional-ss-prod-secret-key"));
    assert!(!dbg.contains("fictional-ss-webhook-secret-01"));

    assert!(
        SelfServiceUnipileConfig::from_lookup(
            DsnPolicy::ProductionHttpsOnly,
            lookup_from(&[
                (UNIPILE_V2_ENV, "1"),
                (crate::live::SELF_SERVICE_MAILBOXES_ENV, "enabled"),
                (SELF_SERVICE_API_KEY_ENV, "fictional-ss-key-01"),
                (SELF_SERVICE_ACCOUNT_SCOPE_ID_ENV, "scope_self_service_01"),
                (SELF_SERVICE_DSN_ENV, "https://api12.unipile.com:14234"),
            ]),
        )
        .is_err()
    );
    assert!(
        SelfServiceUnipileConfig::from_lookup(
            DsnPolicy::LoopbackHttpOnly,
            lookup_from(&[
                (UNIPILE_V2_ENV, "1"),
                (crate::live::SELF_SERVICE_MAILBOXES_ENV, "enabled"),
                (SELF_SERVICE_API_KEY_ENV, "fictional-ss-key-01"),
                (SELF_SERVICE_ACCOUNT_SCOPE_ID_ENV, "scope_self_service_01"),
            ]),
        )
        .is_err()
    );

    // 5. Reserved env:UNIPILE_SELF_SERVICE can never appear in COMET_UNIPILE_WORKSPACE_ALLOWLIST.
    let bad_allowlist = json!({ ws_ent.to_string(): [SELF_SERVICE_CREDENTIAL_REF] }).to_string();
    assert!(WorkspaceCredentialAllowlist::from_json(&bad_allowlist).is_err());

    // 6. Self-service key and scope MUST be disjoint from any allowlisted alias key or scope.
    let ent_allowlist = json!({ ws_ent.to_string(): ["env:UNIPILE_ENT_A"] }).to_string();
    let reused_key = SelfServiceUnipileConfig::from_lookup(
        DsnPolicy::ProductionHttpsOnly,
        lookup_from(&[
            (UNIPILE_V2_ENV, "1"),
            (crate::live::SELF_SERVICE_MAILBOXES_ENV, "enabled"),
            (SELF_SERVICE_API_KEY_ENV, "fictional-shared-key-oops"),
            (SELF_SERVICE_ACCOUNT_SCOPE_ID_ENV, "scope_self_service_01"),
            (WORKSPACE_ALLOWLIST_ENV, &ent_allowlist),
            ("UNIPILE_ENT_A_API_KEY", "fictional-shared-key-oops"),
            ("UNIPILE_ENT_A_ACCOUNT_SCOPE_ID", "scope_ent_a"),
        ]),
    );
    assert!(reused_key.is_err());

    let reused_scope = SelfServiceUnipileConfig::from_lookup(
        DsnPolicy::ProductionHttpsOnly,
        lookup_from(&[
            (UNIPILE_V2_ENV, "1"),
            (crate::live::SELF_SERVICE_MAILBOXES_ENV, "enabled"),
            (SELF_SERVICE_API_KEY_ENV, "fictional-ss-key-distinct"),
            (SELF_SERVICE_ACCOUNT_SCOPE_ID_ENV, "scope_ent_a"),
            (WORKSPACE_ALLOWLIST_ENV, &ent_allowlist),
            ("UNIPILE_ENT_A_API_KEY", "fictional-ent-key-distinct"),
            ("UNIPILE_ENT_A_ACCOUNT_SCOPE_ID", "scope_ent_a"),
        ]),
    );
    assert!(reused_scope.is_err());

    // Distinct key and scope alongside an enterprise allowlist succeeds.
    let disjoint = SelfServiceUnipileConfig::from_lookup(
        DsnPolicy::ProductionHttpsOnly,
        lookup_from(&[
            (UNIPILE_V2_ENV, "1"),
            (crate::live::SELF_SERVICE_MAILBOXES_ENV, "enabled"),
            (SELF_SERVICE_API_KEY_ENV, "fictional-ss-key-distinct"),
            (SELF_SERVICE_ACCOUNT_SCOPE_ID_ENV, "scope_self_service_02"),
            (WORKSPACE_ALLOWLIST_ENV, &ent_allowlist),
            ("UNIPILE_ENT_A_API_KEY", "fictional-ent-key-distinct"),
            ("UNIPILE_ENT_A_ACCOUNT_SCOPE_ID", "scope_ent_a"),
        ]),
    )
    .unwrap()
    .unwrap();
    assert_eq!(disjoint.account_scope_id(), "scope_self_service_02");
}
