//! Unit, configuration fail-closed, validation, error-classification, and real loopback
//! HTTP contract tests for `src/resend.rs`.
//!
//! All fixtures are strictly fictional (RFC 2606 `.example.invalid` domains and synthetic
//! API keys). No external network endpoints are contacted.

use super::*;
use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

const FICTIONAL_API_KEY: &str = "re_fictional_test_key_0123456789abcdef";
const FICTIONAL_FROM: &str = "newsletter@comet.example.invalid";
const FICTIONAL_TO: &str = "subscriber@reader.example.invalid";
const FICTIONAL_UNSUB_URL: &str =
    "https://comet.example.invalid/unsubscribe/one-click?token=fictional_tok_01";
const FICTIONAL_DELIVERY_UUID: &str = "11111111-2222-4333-8444-555555555555";
const FICTIONAL_RESEND_ID: &str = "49a3999c-0ce1-4ea6-ab68-afcd6dc2e794";

fn valid_env_map() -> HashMap<String, String> {
    HashMap::from([
        (DELIVERY_ENV.to_owned(), "enabled".to_owned()),
        (API_KEY_ENV.to_owned(), FICTIONAL_API_KEY.to_owned()),
        (FROM_ENV.to_owned(), FICTIONAL_FROM.to_owned()),
    ])
}

fn valid_message() -> Message {
    Message {
        from: FICTIONAL_FROM.to_owned(),
        to: FICTIONAL_TO.to_owned(),
        subject: "Comet Monthly Digest — Fictional Edition".to_owned(),
        text: "Hello subscriber,\n\nHere is the plain-text edition.".to_owned(),
        html: "<!doctype html><html><body><p>Here is the HTML edition.</p></body></html>"
            .to_owned(),
        unsubscribe_url: FICTIONAL_UNSUB_URL.to_owned(),
        delivery_id: Uuid::parse_str(FICTIONAL_DELIVERY_UUID).unwrap(),
    }
}

// ---------------------------------------------------------------------------
// Configuration, fail-closed gating, endpoint pinning & secret redaction
// ---------------------------------------------------------------------------

#[tokio::test]
async fn default_runtime_environment_is_disabled_and_fails_closed() {
    assert!(!configured());
    let outcome = send(&valid_message()).await;
    assert!(
        matches!(outcome, Outcome::Paused(_)),
        "expected Paused when unconfigured/disabled, got {outcome:?}"
    );
}

#[test]
fn config_requires_exact_delivery_flag_api_key_and_bare_from() {
    let base = valid_env_map();
    let cfg = ResendConfig::from_lookup(|k| base.get(k).cloned()).unwrap();
    assert_eq!(cfg.endpoint.as_str(), "https://api.resend.com/");
    assert_eq!(
        cfg.send_url().unwrap().as_str(),
        "https://api.resend.com/emails"
    );
    assert_eq!(cfg.from, FICTIONAL_FROM);

    // Uppercase COMET_RESEND_FROM normalizes to lowercase consistently with broadcast `from`.
    let mut upper_from_env = base.clone();
    upper_from_env.insert(
        FROM_ENV.to_owned(),
        "NewsLetter@Comet.Example.Invalid".to_owned(),
    );
    let upper_cfg = ResendConfig::from_lookup(|k| upper_from_env.get(k).cloned()).unwrap();
    assert_eq!(upper_cfg.from, FICTIONAL_FROM);

    // Non-exact COMET_RESEND_DELIVERY values fail closed.
    for bad_flag in [
        "", "0", "1", "true", "yes", "ENABLED", "enabled ", " enabled", "disabled",
    ] {
        let mut env = base.clone();
        env.insert(DELIVERY_ENV.to_owned(), bad_flag.to_owned());
        assert!(
            ResendConfig::from_lookup(|k| env.get(k).cloned()).is_err(),
            "expected rejection for {DELIVERY_ENV}={bad_flag:?}"
        );
    }

    // Missing any required variable fails closed.
    for required_key in [DELIVERY_ENV, API_KEY_ENV, FROM_ENV] {
        let mut env = base.clone();
        env.remove(required_key);
        assert!(
            ResendConfig::from_lookup(|k| env.get(k).cloned()).is_err(),
            "expected failure when {required_key} is missing"
        );
    }

    // Invalid COMET_RESEND_API_KEY values fail closed.
    let overlong_key = "a".repeat(MAX_API_KEY_BYTES + 1);
    for bad_key in [
        "",
        "   ",
        "re_",
        "unrelated_token_format",
        "Bearer",
        "Bearer re_fictional_1234",
        " re_fictional_1234",
        "re_fictional_1234 ",
        "re_fictional 1234",
        "re_fictional\r\nX-Injected: 1",
        "re_fictional\n1234",
        overlong_key.as_str(),
    ] {
        let mut env = base.clone();
        env.insert(API_KEY_ENV.to_owned(), bad_key.to_owned());
        assert!(
            ResendConfig::from_lookup(|k| env.get(k).cloned()).is_err(),
            "expected rejection for {API_KEY_ENV}={bad_key:?}"
        );
    }

    // Invalid COMET_RESEND_FROM values fail closed (must be bare email).
    for bad_from in [
        "",
        "comet.example.invalid",
        "*@comet.example.invalid",
        "Comet <newsletter@comet.example.invalid>",
        " newsletter@comet.example.invalid ",
        "a@example.invalid,b@example.invalid",
        "newsletter@127.0.0.1",
        "newsletter@comet.example.invalid\r\nBcc: evil@example.invalid",
    ] {
        let mut env = base.clone();
        env.insert(FROM_ENV.to_owned(), bad_from.to_owned());
        assert!(
            ResendConfig::from_lookup(|k| env.get(k).cloned()).is_err(),
            "expected rejection for {FROM_ENV}={bad_from:?}"
        );
    }

    // Loopback test constructor refuses non-loopback, HTTPS, or path/credential URLs.
    for non_loopback in [
        "https://api.resend.com",
        "http://api.resend.com:80",
        "http://example.invalid:8080",
        "http://127.0.0.1",
        "http://127.0.0.1:8080/emails",
        "http://user:pass@127.0.0.1:8080",
    ] {
        assert!(
            ResendConfig::loopback_for_testing(non_loopback, FICTIONAL_API_KEY, FICTIONAL_FROM)
                .is_err(),
            "expected loopback validator to reject {non_loopback:?}"
        );
    }
}

#[test]
fn debug_formatting_redacts_api_key() {
    let base = valid_env_map();
    let cfg = ResendConfig::from_lookup(|k| base.get(k).cloned()).unwrap();
    let cfg_debug = format!("{cfg:?}");
    assert!(!cfg_debug.contains(FICTIONAL_API_KEY));
    assert!(cfg_debug.contains("[REDACTED]"));

    let key_debug = format!("{:?}", cfg.api_key);
    assert_eq!(key_debug, "[REDACTED]");
    assert!(!key_debug.contains(FICTIONAL_API_KEY));
}

#[test]
fn header_tag_idempotency_key_and_uuid_id_validators() {
    let unsub_hdr = format!("<{FICTIONAL_UNSUB_URL}>");
    assert!(
        validate_message_headers(&[
            (LIST_UNSUBSCRIBE_HEADER_NAME, unsub_hdr.as_str()),
            (ONE_CLICK_HEADER_NAME, ONE_CLICK_HEADER_VALUE),
        ])
        .is_ok()
    );
    assert!(
        validate_message_headers(&[
            ("List-Unsubscribe", unsub_hdr.as_str()),
            ("list-unsubscribe", unsub_hdr.as_str()),
        ])
        .is_err()
    );
    assert!(validate_message_headers(&[("Bad Header", "ok")]).is_err());
    assert!(validate_message_headers(&[("X-Test", "line1\r\nline2")]).is_err());
    let overlong_hdr = "a".repeat(MAX_MESSAGE_HEADER_COMBINED_BYTES);
    assert!(validate_message_headers(&[("X-Long", overlong_hdr.as_str())]).is_err());

    assert!(validate_email_tag(DELIVERY_ID_TAG_NAME, FICTIONAL_DELIVERY_UUID).is_ok());
    assert!(validate_email_tag("", "ok").is_err());
    assert!(validate_email_tag(DELIVERY_ID_TAG_NAME, "has space").is_err());
    assert!(validate_email_tag(DELIVERY_ID_TAG_NAME, &"a".repeat(MAX_TAG_BYTES + 1)).is_err());

    let id1 = Uuid::parse_str(FICTIONAL_DELIVERY_UUID).unwrap();
    let id2 = Uuid::parse_str("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee").unwrap();
    assert_eq!(
        delivery_idempotency_key(id1).unwrap(),
        format!("comet-delivery/{FICTIONAL_DELIVERY_UUID}")
    );
    assert_eq!(
        delivery_idempotency_key(id1).unwrap(),
        delivery_idempotency_key(id1).unwrap()
    );
    assert_ne!(
        delivery_idempotency_key(id1).unwrap(),
        delivery_idempotency_key(id2).unwrap()
    );
    assert!(delivery_idempotency_key(Uuid::nil()).is_err());

    // Strict UUID response ID validation.
    assert_eq!(
        parse_resend_message_id(FICTIONAL_RESEND_ID).as_deref(),
        Some(FICTIONAL_RESEND_ID)
    );
    assert_eq!(
        parse_resend_message_id(&FICTIONAL_RESEND_ID.to_ascii_uppercase()).as_deref(),
        Some(FICTIONAL_RESEND_ID)
    );
    for bad_id in [
        "",
        "   ",
        "00000000-0000-0000-0000-000000000000",
        "49a3999c0ce14ea6ab68afcd6dc2e794",
        "{49a3999c-0ce1-4ea6-ab68-afcd6dc2e794}",
        "urn:uuid:49a3999c-0ce1-4ea6-ab68-afcd6dc2e794",
        " 49a3999c-0ce1-4ea6-ab68-afcd6dc2e794",
        "49a3999c-0ce1-4ea6-ab68-afcd6dc2e794 ",
        "0100019f-fictional-ses-msg-001",
        "not-a-uuid",
    ] {
        assert!(
            parse_resend_message_id(bad_id).is_none(),
            "expected non-UUID or nil id {bad_id:?} to be rejected"
        );
    }
}

// ---------------------------------------------------------------------------
// Loopback mock Resend server
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct RecordedRequest {
    headers: BTreeMap<String, String>,
    body_bytes: Vec<u8>,
    body_json: Value,
    auth_verified: bool,
}

#[derive(Clone)]
enum MockReply {
    Json {
        status: StatusCode,
        body: Value,
    },
    Raw {
        status: StatusCode,
        body: Vec<u8>,
    },
    Redirect {
        status: StatusCode,
        location: String,
    },
    Delay {
        duration: Duration,
    },
}

struct MockResendState {
    expected_api_key: String,
    reply: MockReply,
    requests: Vec<RecordedRequest>,
    hit_count: Arc<AtomicUsize>,
    redirect_target_hits: Arc<AtomicUsize>,
}

struct MockResendServer {
    base_url: String,
    state: Arc<Mutex<MockResendState>>,
    hit_count: Arc<AtomicUsize>,
    redirect_target_hits: Arc<AtomicUsize>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for MockResendServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl MockResendServer {
    async fn start(reply: MockReply) -> Self {
        Self::start_with_key(FICTIONAL_API_KEY, reply).await
    }

    async fn start_with_key(expected_api_key: &str, reply: MockReply) -> Self {
        let hit_count = Arc::new(AtomicUsize::new(0));
        let redirect_target_hits = Arc::new(AtomicUsize::new(0));
        let state = Arc::new(Mutex::new(MockResendState {
            expected_api_key: expected_api_key.to_owned(),
            reply,
            requests: Vec::new(),
            hit_count: hit_count.clone(),
            redirect_target_hits: redirect_target_hits.clone(),
        }));
        let app = Router::new()
            .route(RESEND_SEND_EMAIL_PATH, post(mock_resend_send_email))
            .route("/redirected-target", post(mock_redirect_target))
            .with_state(state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            base_url: format!("http://{addr}"),
            state,
            hit_count,
            redirect_target_hits,
            handle,
        }
    }

    fn config(&self) -> ResendConfig {
        self.config_with_timeout(Duration::from_secs(5))
    }

    fn config_with_timeout(&self, timeout: Duration) -> ResendConfig {
        ResendConfig::loopback_for_testing(&self.base_url, FICTIONAL_API_KEY, FICTIONAL_FROM)
            .unwrap()
            .with_request_timeout(timeout)
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.state.lock().unwrap().requests.clone()
    }

    fn hits(&self) -> usize {
        self.hit_count.load(Ordering::SeqCst)
    }

    fn redirect_hits(&self) -> usize {
        self.redirect_target_hits.load(Ordering::SeqCst)
    }
}

async fn mock_resend_send_email(
    State(state): State<Arc<Mutex<MockResendState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let reply = {
        let mut s = state.lock().unwrap();
        s.hit_count.fetch_add(1, Ordering::SeqCst);
        let expected_auth = format!("Bearer {}", s.expected_api_key);
        let auth_verified = headers.get("authorization").and_then(|v| v.to_str().ok())
            == Some(expected_auth.as_str());
        let header_map: BTreeMap<String, String> = headers
            .iter()
            .filter_map(|(k, v)| Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned())))
            .collect();
        let body_json = serde_json::from_slice(&body).unwrap_or(Value::Null);
        s.requests.push(RecordedRequest {
            headers: header_map,
            body_bytes: body.to_vec(),
            body_json,
            auth_verified,
        });
        s.reply.clone()
    };

    match reply {
        MockReply::Json { status, body } => (status, Json(body)).into_response(),
        MockReply::Raw { status, body } => (status, body).into_response(),
        MockReply::Redirect { status, location } => {
            let mut resp = status.into_response();
            resp.headers_mut().insert(
                reqwest::header::LOCATION,
                HeaderValue::from_str(&location).unwrap(),
            );
            resp
        }
        MockReply::Delay { duration } => {
            tokio::time::sleep(duration).await;
            (StatusCode::OK, Json(json!({"id": FICTIONAL_RESEND_ID}))).into_response()
        }
    }
}

async fn mock_redirect_target(State(state): State<Arc<Mutex<MockResendState>>>) -> Response {
    state
        .lock()
        .unwrap()
        .redirect_target_hits
        .fetch_add(1, Ordering::SeqCst);
    (StatusCode::OK, Json(json!({"id": FICTIONAL_RESEND_ID}))).into_response()
}

// ---------------------------------------------------------------------------
// End-to-end loopback transport contract tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn loopback_send_succeeds_with_bearer_idempotency_multipart_headers_and_tags() {
    let server = MockResendServer::start(MockReply::Json {
        status: StatusCode::OK,
        body: json!({"id": FICTIONAL_RESEND_ID}),
    })
    .await;
    let cfg = server.config();
    let msg = valid_message();

    let (first, second) = with_test_config(Ok(cfg.clone()), async {
        assert!(configured());
        let o1 = send(&msg).await;
        let o2 = send(&msg).await;
        (o1, o2)
    })
    .await;

    assert_eq!(first, Outcome::Accepted(FICTIONAL_RESEND_ID.to_owned()));
    assert_eq!(second, Outcome::Accepted(FICTIONAL_RESEND_ID.to_owned()));

    let mut other_msg = valid_message();
    other_msg.delivery_id = Uuid::parse_str("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee").unwrap();
    let third = send_with_config(&cfg, &other_msg).await;
    assert_eq!(third, Outcome::Accepted(FICTIONAL_RESEND_ID.to_owned()));
    assert_eq!(server.hits(), 3);

    let reqs = server.requests();
    assert_eq!(reqs.len(), 3);
    let req = &reqs[0];
    assert!(req.auth_verified, "Bearer authorization header must match");
    assert_eq!(
        req.headers.get("content-type").map(String::as_str),
        Some("application/json")
    );
    assert_eq!(
        req.headers.get("accept").map(String::as_str),
        Some("application/json")
    );
    let expected_idem = format!("comet-delivery/{FICTIONAL_DELIVERY_UUID}");
    assert_eq!(
        req.headers.get("idempotency-key").map(String::as_str),
        Some(expected_idem.as_str())
    );
    // Repeated delivery uses identical idempotency key and byte-identical JSON payload.
    assert_eq!(
        reqs[0].headers.get("idempotency-key"),
        reqs[1].headers.get("idempotency-key")
    );
    assert_eq!(reqs[0].body_bytes, reqs[1].body_bytes);
    // Distinct delivery_id produces a distinct idempotency key.
    assert_ne!(
        reqs[0].headers.get("idempotency-key"),
        reqs[2].headers.get("idempotency-key")
    );

    assert_eq!(req.body_json["from"], FICTIONAL_FROM);
    assert_eq!(req.body_json["to"], json!([FICTIONAL_TO]));
    assert!(req.body_json.get("cc").is_none());
    assert!(req.body_json.get("bcc").is_none());
    assert_eq!(req.body_json["subject"], msg.subject);
    assert_eq!(req.body_json["text"], msg.text);
    assert_eq!(req.body_json["html"], msg.html);
    assert_eq!(
        req.body_json["headers"],
        json!({
            "List-Unsubscribe": format!("<{FICTIONAL_UNSUB_URL}>"),
            "List-Unsubscribe-Post": "List-Unsubscribe=One-Click"
        })
    );
    assert_eq!(
        req.body_json["tags"],
        json!([
            {
                "name": "comet_delivery_id",
                "value": FICTIONAL_DELIVERY_UUID
            }
        ])
    );
}

#[tokio::test]
async fn uppercase_from_and_to_normalize_lowercase_and_send() {
    let server = MockResendServer::start(MockReply::Json {
        status: StatusCode::OK,
        body: json!({"id": FICTIONAL_RESEND_ID.to_ascii_uppercase()}),
    })
    .await;

    let cfg_from_upper = ResendConfig::loopback_for_testing(
        &server.base_url,
        FICTIONAL_API_KEY,
        "NewsLetter@COMET.Example.Invalid",
    )
    .unwrap();
    assert_eq!(cfg_from_upper.from, FICTIONAL_FROM);

    let mut msg = valid_message();
    msg.from = "NEWSLETTER@COMET.EXAMPLE.INVALID".to_owned();
    msg.to = "Subscriber@Reader.Example.Invalid".to_owned();

    assert_eq!(
        send_with_config(&cfg_from_upper, &msg).await,
        Outcome::Accepted(FICTIONAL_RESEND_ID.to_owned())
    );
    let reqs = server.requests();
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].auth_verified);
    assert_eq!(reqs[0].body_json["from"], FICTIONAL_FROM);
    assert_eq!(reqs[0].body_json["to"], json!([FICTIONAL_TO]));
}

#[tokio::test]
async fn message_and_header_validation_rejects_before_any_network_call() {
    let server = MockResendServer::start(MockReply::Json {
        status: StatusCode::OK,
        body: json!({"id": FICTIONAL_RESEND_ID}),
    })
    .await;
    let cfg = server.config();

    let mut invalid_cases: Vec<(&str, Message)> = Vec::new();

    for (label, from) in [
        ("different_from", "other@comet.example.invalid"),
        (
            "display_name_spoof",
            "Comet <newsletter@comet.example.invalid>",
        ),
        ("padded_from", " newsletter@comet.example.invalid "),
        ("empty_from", ""),
    ] {
        let mut m = valid_message();
        m.from = from.to_owned();
        invalid_cases.push((label, m));
    }

    for (label, to) in [
        ("multiple_comma", "a@example.invalid,b@example.invalid"),
        ("multiple_semicolon", "a@example.invalid;b@example.invalid"),
        (
            "display_name_to",
            "Reader <subscriber@reader.example.invalid>",
        ),
        (
            "crlf_to",
            "subscriber@reader.example.invalid\r\nBcc: evil@example.invalid",
        ),
        ("wildcard_to", "*@reader.example.invalid"),
        ("ip_literal_to", "subscriber@127.0.0.1"),
        ("empty_to", ""),
    ] {
        let mut m = valid_message();
        m.to = to.to_owned();
        invalid_cases.push((label, m));
    }

    for (label, subject) in [
        ("empty_subject", String::new()),
        ("blank_subject", "   ".to_owned()),
        (
            "crlf_subject",
            "Hello\r\nBcc: evil@example.invalid".to_owned(),
        ),
        ("lf_subject", "Hello\nWorld".to_owned()),
        ("nul_subject", "Hello\0World".to_owned()),
        ("unicode_line_sep_subject", "Hello\u{2028}World".to_owned()),
        ("overlong_subject", "x".repeat(MAX_SUBJECT_BYTES + 1)),
    ] {
        let mut m = valid_message();
        m.subject = subject;
        invalid_cases.push((label, m));
    }

    {
        let mut m = valid_message();
        m.text = "   ".to_owned();
        invalid_cases.push(("empty_text", m));
    }
    {
        let mut m = valid_message();
        m.html = String::new();
        invalid_cases.push(("empty_html", m));
    }
    {
        let mut m = valid_message();
        m.text = "hello\0world".to_owned();
        invalid_cases.push(("nul_text", m));
    }
    {
        let mut m = valid_message();
        m.html = "<p>hello\0</p>".to_owned();
        invalid_cases.push(("nul_html", m));
    }
    {
        let mut m = valid_message();
        m.text = "x".repeat(MAX_BODY_PART_BYTES + 1);
        invalid_cases.push(("overlong_text", m));
    }
    {
        let mut m = valid_message();
        m.html = "x".repeat(MAX_BODY_PART_BYTES + 1);
        invalid_cases.push(("overlong_html", m));
    }

    let overlong_unsub = format!(
        "https://comet.example.invalid/unsubscribe?token={}",
        "a".repeat(950)
    );
    for (label, url) in [
        ("empty_unsub", String::new()),
        (
            "http_unsub",
            "http://comet.example.invalid/unsub".to_owned(),
        ),
        (
            "mailto_unsub",
            "mailto:unsub@comet.example.invalid".to_owned(),
        ),
        (
            "angle_bracket_injection",
            "https://comet.example.invalid/unsub>,<https://evil.example.invalid".to_owned(),
        ),
        (
            "crlf_unsub",
            "https://comet.example.invalid/unsub\r\nX-Injected: 1".to_owned(),
        ),
        (
            "userinfo_unsub",
            "https://user:pass@comet.example.invalid/unsub".to_owned(),
        ),
        (
            "fragment_unsub",
            "https://comet.example.invalid/unsub#frag".to_owned(),
        ),
        ("localhost_unsub", "https://localhost/unsub".to_owned()),
        ("ip_unsub", "https://127.0.0.1/unsub".to_owned()),
        ("overlong_unsub", overlong_unsub),
    ] {
        let mut m = valid_message();
        m.unsubscribe_url = url;
        invalid_cases.push((label, m));
    }

    {
        let mut m = valid_message();
        m.delivery_id = Uuid::nil();
        invalid_cases.push(("nil_delivery_id", m));
    }

    for (label, msg) in invalid_cases {
        let outcome = send_with_config(&cfg, &msg).await;
        assert!(
            matches!(outcome, Outcome::Rejected(_)),
            "case {label} should be Rejected, got {outcome:?}"
        );
        if let Outcome::Rejected(reason) = outcome {
            assert!(!reason.contains(FICTIONAL_API_KEY));
            assert!(!reason.contains(FICTIONAL_TO));
            assert!(!reason.contains("fictional_tok_01"));
        }
    }
    assert_eq!(
        server.hits(),
        0,
        "invalid messages must never trigger an HTTP request"
    );
}

#[tokio::test]
async fn redirects_are_disabled_and_return_unknown() {
    for status in [
        StatusCode::MOVED_PERMANENTLY,
        StatusCode::FOUND,
        StatusCode::TEMPORARY_REDIRECT,
        StatusCode::PERMANENT_REDIRECT,
    ] {
        let server = MockResendServer::start(MockReply::Redirect {
            status,
            location: "/redirected-target".to_owned(),
        })
        .await;
        let outcome = send_with_config(&server.config(), &valid_message()).await;
        assert_eq!(outcome, Outcome::Unknown, "status {status} must be Unknown");
        assert_eq!(server.hits(), 1);
        assert_eq!(
            server.redirect_hits(),
            0,
            "redirect target must never be contacted"
        );
    }
}

#[tokio::test]
async fn account_quotas_pause_unsent_deliveries_instead_of_exhausting_retries() {
    for name in ["daily_quota_exceeded", "monthly_quota_exceeded"] {
        let server = MockResendServer::start(MockReply::Json {
            status: StatusCode::TOO_MANY_REQUESTS,
            body: json!({"name":name,"statusCode":429,"message":"Quota reached."}),
        })
        .await;
        assert_eq!(
            send_with_config(&server.config(), &valid_message()).await,
            Outcome::Paused("Resend sending quota exceeded".into())
        );
        assert_eq!(server.hits(), 1);
    }
}

#[tokio::test]
async fn temporary_rate_limits_throttle_without_transport_retries() {
    for body in [
        json!({"statusCode": 429, "name": "rate_limit_exceeded", "message": "Too many requests."}),
        json!({}),
    ] {
        let server = MockResendServer::start(MockReply::Json {
            status: StatusCode::TOO_MANY_REQUESTS,
            body,
        })
        .await;
        assert_eq!(
            send_with_config(&server.config(), &valid_message()).await,
            Outcome::Throttled
        );
        assert_eq!(server.hits(), 1);
    }
}

#[tokio::test]
async fn conservative_error_classification_paused_vs_rejected_redacts_pii_and_secrets() {
    let sentinel = "ARBITRARY_SENTINEL_DO_NOT_ECHO";
    let secret_and_pii_owned =
        format!("{sentinel} {FICTIONAL_API_KEY} {FICTIONAL_TO} {FICTIONAL_FROM}");
    let secret_and_pii = secret_and_pii_owned.as_str();

    // Account, credential, domain/sandbox, sender, config, and unclassified 400/422 -> Paused.
    for (status, body) in [
        (
            StatusCode::UNAUTHORIZED,
            json!({"name": "missing_api_key", "message": secret_and_pii}),
        ),
        (
            StatusCode::UNAUTHORIZED,
            json!({"name": "validation_error", "message": format!("API key is invalid: {secret_and_pii}")}),
        ),
        (
            StatusCode::FORBIDDEN,
            json!({"name": "restricted_api_key", "message": secret_and_pii}),
        ),
        (
            StatusCode::FORBIDDEN,
            json!({"name": "validation_error", "message": format!("The comet.example.invalid domain is not verified. {secret_and_pii}")}),
        ),
        (
            StatusCode::FORBIDDEN,
            json!({"name": "validation_error", "message": format!("You can only send testing emails to your own email address ({FICTIONAL_FROM}). To send emails to other recipients, please verify a domain. {secret_and_pii}")}),
        ),
        (
            StatusCode::FORBIDDEN,
            json!({"name": "validation_error", "message": format!("Recipient {FICTIONAL_TO} blocked {sentinel}")}),
        ),
        (
            StatusCode::PAYMENT_REQUIRED,
            json!({"message": secret_and_pii}),
        ),
        (
            StatusCode::NOT_FOUND,
            json!({"name": "not_found", "message": secret_and_pii}),
        ),
        (
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"name": "method_not_allowed", "message": secret_and_pii}),
        ),
        (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            json!({"message": secret_and_pii}),
        ),
        (
            StatusCode::BAD_REQUEST,
            json!({"name": "invalid_from_address", "message": secret_and_pii}),
        ),
        (
            StatusCode::BAD_REQUEST,
            json!({"name": "invalid_idempotency_key", "message": secret_and_pii}),
        ),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"name": "missing_required_field", "message": secret_and_pii}),
        ),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"name": "validation_error", "message": format!("The comet.example.invalid domain is not verified. {secret_and_pii}")}),
        ),
        (
            StatusCode::BAD_REQUEST,
            json!({"name": "validation_error", "message": format!("You can only send testing emails to your own email address ({FICTIONAL_FROM}). To send emails to other recipients, please verify a domain. {secret_and_pii}")}),
        ),
        (
            StatusCode::BAD_REQUEST,
            json!({"name": "validation_error", "message": format!("The `from` field is invalid: {secret_and_pii}")}),
        ),
        (
            StatusCode::BAD_REQUEST,
            json!({"name": "validation_error", "message": format!("Your account has been suspended: {secret_and_pii}")}),
        ),
        // Unclassified 400 and 422 pause conservatively rather than failing individual recipients.
        (
            StatusCode::BAD_REQUEST,
            json!({"name": "validation_error", "message": format!("Unrecognized policy failure {secret_and_pii}")}),
        ),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"name": "validation_error", "message": secret_and_pii}),
        ),
    ] {
        let server = MockResendServer::start(MockReply::Json { status, body }).await;
        let outcome = send_with_config(&server.config(), &valid_message()).await;
        match outcome {
            Outcome::Paused(reason) => {
                assert!(!reason.contains(sentinel), "leaked body sentinel: {reason}");
                assert!(
                    !reason.contains(FICTIONAL_API_KEY),
                    "leaked API key: {reason}"
                );
                assert!(!reason.contains(FICTIONAL_TO), "leaked recipient: {reason}");
                assert!(!reason.contains(FICTIONAL_FROM), "leaked sender: {reason}");
            }
            other => panic!("expected Paused for status={status}, got {other:?}"),
        }
        assert_eq!(server.hits(), 1);
    }

    // Raw non-JSON 400/422 bodies also pause conservatively without echoing raw bytes.
    for status in [StatusCode::BAD_REQUEST, StatusCode::UNPROCESSABLE_ENTITY] {
        let server = MockResendServer::start(MockReply::Raw {
            status,
            body: format!("<html>{secret_and_pii}</html>").into_bytes(),
        })
        .await;
        match send_with_config(&server.config(), &valid_message()).await {
            Outcome::Paused(reason) => {
                assert!(!reason.contains(sentinel));
                assert!(!reason.contains(FICTIONAL_API_KEY));
                assert!(!reason.contains(FICTIONAL_TO));
                assert!(!reason.contains(FICTIONAL_FROM));
            }
            other => panic!("expected Paused for raw status={status}, got {other:?}"),
        }
        assert_eq!(server.hits(), 1);
    }

    // Individual recipient and message-content rejections -> Rejected without leaking PII/secrets.
    for (status, body) in [
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"name": "validation_error", "message": format!("Invalid `to` field for {FICTIONAL_TO}: {secret_and_pii}")}),
        ),
        (
            StatusCode::BAD_REQUEST,
            json!({"name": "validation_error", "message": format!("Recipient {FICTIONAL_TO} is on the suppression list ({secret_and_pii})")}),
        ),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"name": "validation_error", "message": format!("The `subject` field is invalid ({secret_and_pii})")}),
        ),
        (
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({"message": secret_and_pii}),
        ),
    ] {
        let server = MockResendServer::start(MockReply::Json { status, body }).await;
        let outcome = send_with_config(&server.config(), &valid_message()).await;
        match outcome {
            Outcome::Rejected(reason) => {
                assert!(!reason.contains(sentinel), "leaked body sentinel: {reason}");
                assert!(
                    !reason.contains(FICTIONAL_API_KEY),
                    "leaked API key: {reason}"
                );
                assert!(!reason.contains(FICTIONAL_TO), "leaked recipient: {reason}");
                assert!(!reason.contains(FICTIONAL_FROM), "leaked sender: {reason}");
            }
            other => panic!("expected Rejected for status={status}, got {other:?}"),
        }
        assert_eq!(server.hits(), 1);
    }
}

#[tokio::test]
async fn ambiguous_responses_conflicts_non_uuid_ids_timeouts_and_body_caps_return_unknown() {
    // 5xx, 408, and 409 idempotency conflicts -> Unknown, 1 hit (no retry).
    for (status, body) in [
        (
            StatusCode::CONFLICT,
            json!({"name": "concurrent_idempotent_requests", "message": "Request in progress"}),
        ),
        (
            StatusCode::CONFLICT,
            json!({"name": "invalid_idempotent_request", "message": "Different payload"}),
        ),
        (StatusCode::REQUEST_TIMEOUT, json!({"message": "Timeout"})),
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"name": "application_error", "message": "Internal error"}),
        ),
        (StatusCode::BAD_GATEWAY, json!({"message": "Bad gateway"})),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"message": "Unavailable"}),
        ),
        (
            StatusCode::GATEWAY_TIMEOUT,
            json!({"message": "Gateway timeout"}),
        ),
    ] {
        let server = MockResendServer::start(MockReply::Json { status, body }).await;
        assert_eq!(
            send_with_config(&server.config(), &valid_message()).await,
            Outcome::Unknown,
            "status {status} must be Unknown"
        );
        assert_eq!(server.hits(), 1, "must never retry on {status}");
    }

    // 200 OK with missing, blank, nil, or non-UUID `id` -> Unknown.
    for body in [
        json!({}),
        json!({"id": null}),
        json!({"id": "   "}),
        json!({"id": "00000000-0000-0000-0000-000000000000"}),
        json!({"id": "0100019f-fictional-ses-msg-001"}),
        json!({"id": "49a3999c0ce14ea6ab68afcd6dc2e794"}),
        json!({"id": "{49a3999c-0ce1-4ea6-ab68-afcd6dc2e794}"}),
    ] {
        let server = MockResendServer::start(MockReply::Json {
            status: StatusCode::OK,
            body,
        })
        .await;
        assert_eq!(
            send_with_config(&server.config(), &valid_message()).await,
            Outcome::Unknown
        );
        assert_eq!(server.hits(), 1);
    }

    // 200 OK with malformed JSON -> Unknown.
    let s_bad_json = MockResendServer::start(MockReply::Raw {
        status: StatusCode::OK,
        body: b"not-json".to_vec(),
    })
    .await;
    assert_eq!(
        send_with_config(&s_bad_json.config(), &valid_message()).await,
        Outcome::Unknown
    );
    assert_eq!(s_bad_json.hits(), 1);

    // Oversized 200 OK response body (> 64 KiB cap) -> Unknown.
    let s_oversized = MockResendServer::start(MockReply::Raw {
        status: StatusCode::OK,
        body: vec![b'x'; MAX_RESPONSE_BODY_BYTES + 128],
    })
    .await;
    assert_eq!(
        send_with_config(&s_oversized.config(), &valid_message()).await,
        Outcome::Unknown
    );
    assert_eq!(s_oversized.hits(), 1);

    // Request timeout -> Unknown, 1 hit (no retry).
    let s_slow = MockResendServer::start(MockReply::Delay {
        duration: Duration::from_millis(400),
    })
    .await;
    let fast_cfg = s_slow.config_with_timeout(Duration::from_millis(80));
    assert_eq!(
        send_with_config(&fast_cfg, &valid_message()).await,
        Outcome::Unknown
    );
    assert_eq!(s_slow.hits(), 1);

    // Abrupt TCP drop without HTTP response -> Unknown, 1 attempt (no retry).
    let drop_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let drop_addr = drop_listener.local_addr().unwrap();
    let drop_accepts = Arc::new(AtomicUsize::new(0));
    let drop_accepts_task = drop_accepts.clone();
    let drop_task = tokio::spawn(async move {
        while let Ok((stream, _)) = drop_listener.accept().await {
            drop_accepts_task.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    let drop_cfg = ResendConfig::loopback_for_testing(
        &format!("http://{drop_addr}"),
        FICTIONAL_API_KEY,
        FICTIONAL_FROM,
    )
    .unwrap()
    .with_request_timeout(Duration::from_secs(2));
    assert_eq!(
        send_with_config(&drop_cfg, &valid_message()).await,
        Outcome::Unknown
    );
    drop_task.abort();
    assert_eq!(
        drop_accepts.load(Ordering::SeqCst),
        1,
        "abrupt connection drop must not be retried"
    );

    // Unreachable loopback port -> Unknown.
    let dead_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_addr = dead_listener.local_addr().unwrap();
    drop(dead_listener);
    let dead_cfg = ResendConfig::loopback_for_testing(
        &format!("http://{dead_addr}"),
        FICTIONAL_API_KEY,
        FICTIONAL_FROM,
    )
    .unwrap()
    .with_request_timeout(Duration::from_secs(2));
    assert_eq!(
        send_with_config(&dead_cfg, &valid_message()).await,
        Outcome::Unknown
    );
}

#[tokio::test]
async fn send_login_uses_harksome_sender_label_and_branded_html() {
    let server = MockResendServer::start(MockReply::Json {
        status: StatusCode::OK,
        body: json!({"id": FICTIONAL_RESEND_ID}),
    })
    .await;
    let cfg = server.config();
    let link = "https://harksome.example.invalid/#login=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    assert!(send_login(&cfg, "owner@example.invalid", link).await);

    let reqs = server.requests();
    assert_eq!(reqs.len(), 1);
    let req = &reqs[0];
    assert!(req.auth_verified);
    assert!(
        req.headers
            .get("user-agent")
            .is_some_and(|ua| ua.starts_with("Harksome/"))
    );
    assert!(
        req.headers
            .get("idempotency-key")
            .is_some_and(|k| k.starts_with("comet-login/"))
    );
    assert_eq!(
        req.body_json["from"],
        format!("Harksome <{FICTIONAL_FROM}>")
    );
    assert_eq!(req.body_json["to"], json!(["owner@example.invalid"]));
    assert_eq!(req.body_json["subject"], "Sign in to Harksome");
    let text = req.body_json["text"].as_str().unwrap();
    let html = req.body_json["html"].as_str().unwrap();
    assert!(text.contains("Open your Harksome workspace"));
    assert!(text.contains(link));
    assert!(!text.contains("Comet"));
    assert!(html.contains("Sign in to Harksome"));
    assert!(html.contains("Open Harksome"));
    assert!(html.contains(link));
    assert!(html.contains("https://harksome.example.invalid/brand/apple-touch-icon.png"));
    assert!(html.contains("#FF542B"));
    assert!(html.contains("#B63310"));
    assert!(html.contains("#FFF2DF"));
    assert!(html.contains("#171719"));
    assert!(!html.contains("Comet"));
}

// ---------------------------------------------------------------------------
// Multi-tenant routing config, secret-ref validation & two-tenant loopback tests
// ---------------------------------------------------------------------------

const FICTIONAL_TENANT_A_KEY: &str = "re_fictional_tenant_a_key_0001";
const FICTIONAL_TENANT_B_KEY: &str = "re_fictional_tenant_b_key_0002";
const FICTIONAL_TENANT_A_WEBHOOK: &str = "whsec_n0wqjht9A2X0qcHoLWswdKXhydL4tAdj";
const FICTIONAL_TENANT_B_WEBHOOK: &str = "whsec_PI8abpLUC3XhWow/YLkk134qQci1A59tSnwukfCzhlQ=";
const FICTIONAL_TENANT_A_DOMAINS_KEY: &str = "re_fictional_tenant_a_domains_0001";
const FICTIONAL_RESEND_ID_B: &str = "8f1e6c24-31b5-4c9a-9e0d-2b7a6f4c1e88";

#[test]
fn secret_env_ref_validation_enforces_server_only_resend_namespace() {
    assert_eq!(
        parse_secret_env_ref("api_key_ref", "env:COMET_RESEND_KEY_TENANT_A").unwrap(),
        "COMET_RESEND_KEY_TENANT_A"
    );
    assert_eq!(
        parse_secret_env_ref("webhook_secret_ref", "env:RESEND_WEBHOOK_TENANT_B").unwrap(),
        "RESEND_WEBHOOK_TENANT_B"
    );

    for bad in [
        "",
        "re_fictional_raw_secret_key",
        "whsec_n0wqjht9A2X0qcHoLWswdKXhydL4tAdj",
        "COMET_RESEND_KEY_A",
        "env:",
        "env:COMET_RESEND_",
        "env:RESEND_",
        "env:COMET_RESEND_API_KEY",
        "env:COMET_RESEND_DOMAINS_KEY",
        "env:COMET_RESEND_WEBHOOK_SECRET",
        "env:COMET_RESEND_TENANTS",
        "env:COMET_RESEND_DELIVERY",
        "env:COMET_RESEND_FROM",
        "env:DATABASE_URL",
        "env:COMET_STRIPE_TEST_KEY",
        "env:comet_resend_lowercase",
        " env:COMET_RESEND_KEY_A",
        "env:COMET_RESEND_KEY_A ",
        "env:COMET_RESEND_KEY\nX",
    ] {
        let err = parse_secret_env_ref("api_key_ref", bad).unwrap_err();
        assert!(
            !err.contains("re_fictional_raw_secret_key")
                && !err.contains("n0wqjht9A2X0qcHoLWswdKXhydL4tAdj"),
            "error must not echo secret: {err}"
        );
    }
}

#[test]
fn multi_tenant_registry_validates_defaults_redacts_secrets_and_rejects_collisions() {
    let ws_a = Uuid::new_v4();
    let ws_b = Uuid::new_v4();
    let ws_c = Uuid::new_v4();

    let tenants_json = json!({
        ws_a.to_string(): {
            "enabled": true,
            "api_key_ref": "env:COMET_RESEND_KEY_A",
            "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_A",
            "domains_key_ref": "env:COMET_RESEND_DOMAINS_A",
            "from": "News@Mail.TenantA.Example.Invalid",
            "domain": "mail.tenanta.example.invalid",
            "broadcasts_enabled": true,
            "test_recipient": "Owner@TenantA.Example.Invalid"
        },
        ws_b.to_string(): {
            "api_key_ref": "env:COMET_RESEND_KEY_B",
            "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_A",
            "domain": "mail.tenantb.example.invalid"
        }
    })
    .to_string();

    let env = HashMap::from([
        (
            FROM_ENV.to_owned(),
            "login@platform.example.invalid".to_owned(),
        ),
        (TENANTS_ENV.to_owned(), tenants_json),
        (
            "COMET_RESEND_KEY_A".to_owned(),
            FICTIONAL_TENANT_A_KEY.to_owned(),
        ),
        (
            "COMET_RESEND_WEBHOOK_A".to_owned(),
            FICTIONAL_TENANT_A_WEBHOOK.to_owned(),
        ),
        (
            "COMET_RESEND_DOMAINS_A".to_owned(),
            FICTIONAL_TENANT_A_DOMAINS_KEY.to_owned(),
        ),
        // Intentionally omit COMET_RESEND_KEY_B to verify per-tenant isolation of missing secrets.
    ]);

    let reg = ResolvedTenantRegistry::from_lookup(|k| env.get(k).cloned());
    assert!(!reg.invalid);
    assert_eq!(
        reg.platform_domain.as_deref(),
        Some("platform.example.invalid")
    );

    let route_a = reg.routes.get(&ws_a).unwrap();
    assert!(route_a.policy.enabled);
    assert!(route_a.policy.require_verified_domain);
    assert!(route_a.policy.broadcasts_enabled);
    assert_eq!(
        route_a.policy.from.as_deref(),
        Some("news@mail.tenanta.example.invalid")
    );
    assert_eq!(
        route_a.policy.domain.as_deref(),
        Some("mail.tenanta.example.invalid")
    );
    assert_eq!(
        route_a.policy.test_recipient.as_deref(),
        Some("owner@tenanta.example.invalid")
    );
    assert!(route_a.policy.credentials_ready());
    assert!(matches!(
        reg.domains_key_for_workspace(ws_a),
        DomainsKeyResolution::WorkspaceKey(ref k) if k == FICTIONAL_TENANT_A_DOMAINS_KEY
    ));

    // Tenant B defaults to disabled, broadcasts OFF, require_verified_domain=true, and fails
    // closed for its own missing API key without affecting Tenant A.
    let route_b = reg.routes.get(&ws_b).unwrap();
    assert!(!route_b.policy.enabled);
    assert!(!route_b.policy.broadcasts_enabled);
    assert!(route_b.policy.require_verified_domain);
    assert!(!route_b.policy.api_key_ready);
    assert!(route_b.policy.webhook_secret_ready);
    assert!(!route_b.policy.credentials_ready());
    assert!(matches!(
        reg.domains_key_for_workspace(ws_b),
        DomainsKeyResolution::UseGlobal
    ));
    assert!(!reg.routes.contains_key(&ws_c));

    // Debug output must redact every resolved secret.
    let dbg = format!("{reg:?}");
    assert!(!dbg.contains(FICTIONAL_TENANT_A_KEY));
    assert!(!dbg.contains(FICTIONAL_TENANT_A_WEBHOOK));
    assert!(!dbg.contains(FICTIONAL_TENANT_A_DOMAINS_KEY));
    assert!(dbg.contains("[REDACTED]"));

    // Fail-closed malformed/colliding configurations.
    let bad_configs = [
        // Not a JSON object / malformed JSON.
        "[]".to_owned(),
        "{bad json".to_owned(),
        // Unknown field rejected.
        json!({ws_a.to_string(): {
            "enabled": true,
            "api_key_ref": "env:COMET_RESEND_KEY_A",
            "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_A",
            "raw_api_key": "re_forbidden"
        }})
        .to_string(),
        // Duplicate workspace key in raw JSON.
        format!(
            r#"{{"{ws_a}":{{"api_key_ref":"env:COMET_RESEND_KEY_A","webhook_secret_ref":"env:COMET_RESEND_WEBHOOK_A"}},"{ws_a}":{{"api_key_ref":"env:COMET_RESEND_KEY_B","webhook_secret_ref":"env:COMET_RESEND_WEBHOOK_B"}}}}"#
        ),
        // Case-variant duplicate workspace key.
        format!(
            r#"{{"{ws_a}":{{"api_key_ref":"env:COMET_RESEND_KEY_A","webhook_secret_ref":"env:COMET_RESEND_WEBHOOK_A"}},"{upper}":{{"api_key_ref":"env:COMET_RESEND_KEY_B","webhook_secret_ref":"env:COMET_RESEND_WEBHOOK_B"}}}}"#,
            upper = ws_a.to_string().to_ascii_uppercase()
        ),
        // Nil workspace UUID.
        json!({Uuid::nil().to_string(): {
            "api_key_ref": "env:COMET_RESEND_KEY_A",
            "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_A"
        }})
        .to_string(),
        // Colliding domain across two tenants.
        json!({
            ws_a.to_string(): {
                "api_key_ref": "env:COMET_RESEND_KEY_A",
                "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_A",
                "domain": "shared.example.invalid"
            },
            ws_b.to_string(): {
                "api_key_ref": "env:COMET_RESEND_KEY_B",
                "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_B",
                "from": "news@shared.example.invalid"
            }
        })
        .to_string(),
        // Duplicate api_key_ref across two tenants.
        json!({
            ws_a.to_string(): {
                "api_key_ref": "env:COMET_RESEND_KEY_A",
                "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_A",
                "domain": "a.example.invalid"
            },
            ws_b.to_string(): {
                "api_key_ref": "env:COMET_RESEND_KEY_A",
                "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_B",
                "domain": "b.example.invalid"
            }
        })
        .to_string(),
        // Platform transactional domain claimed by tenant.
        json!({ws_a.to_string(): {
            "api_key_ref": "env:COMET_RESEND_KEY_A",
            "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_A",
            "from": "news@platform.example.invalid"
        }})
        .to_string(),
        // Mismatched from vs domain.
        json!({ws_a.to_string(): {
            "api_key_ref": "env:COMET_RESEND_KEY_A",
            "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_A",
            "from": "news@a.example.invalid",
            "domain": "b.example.invalid"
        }})
        .to_string(),
        // require_verified_domain=false without static from.
        json!({ws_a.to_string(): {
            "api_key_ref": "env:COMET_RESEND_KEY_A",
            "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_A",
            "require_verified_domain": false,
            "domain": "a.example.invalid"
        }})
        .to_string(),
        // Same env ref for api_key_ref and domains_key_ref.
        json!({ws_a.to_string(): {
            "api_key_ref": "env:COMET_RESEND_KEY_A",
            "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_A",
            "domains_key_ref": "env:COMET_RESEND_KEY_A"
        }})
        .to_string(),
        // Wildcard test_recipient rejected.
        json!({ws_a.to_string(): {
            "api_key_ref": "env:COMET_RESEND_KEY_A",
            "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_A",
            "test_recipient": "*@a.example.invalid"
        }})
        .to_string(),
    ];

    for bad_json in bad_configs {
        let mut bad_env = env.clone();
        bad_env.insert(TENANTS_ENV.to_owned(), bad_json.clone());
        let parsed = ResolvedTenantRegistry::from_lookup(|k| bad_env.get(k).cloned());
        assert!(parsed.invalid, "expected invalid registry for {bad_json}");
        assert!(parsed.routes.is_empty());
    }

    // Legacy COMET_NEWSLETTER_WORKSPACE colliding with COMET_RESEND_TENANTS fails closed.
    let mut legacy_collision = env.clone();
    legacy_collision.insert(NEWSLETTER_WORKSPACE_ENV.to_owned(), ws_a.to_string());
    let parsed_collision =
        ResolvedTenantRegistry::from_lookup(|k| legacy_collision.get(k).cloned());
    assert!(parsed_collision.invalid);
    assert!(parsed_collision.routes.is_empty());
}

#[tokio::test]
async fn two_tenant_loopback_routing_isolates_keys_senders_and_transactional_auth_mail() {
    let ws_a = Uuid::new_v4();
    let ws_b = Uuid::new_v4();
    let ws_disabled = Uuid::new_v4();
    let ws_missing_key = Uuid::new_v4();
    let ws_unknown = Uuid::new_v4();

    let server_a = MockResendServer::start_with_key(
        FICTIONAL_TENANT_A_KEY,
        MockReply::Json {
            status: StatusCode::OK,
            body: json!({"id": FICTIONAL_RESEND_ID}),
        },
    )
    .await;
    let server_b = MockResendServer::start_with_key(
        FICTIONAL_TENANT_B_KEY,
        MockReply::Json {
            status: StatusCode::OK,
            body: json!({"id": FICTIONAL_RESEND_ID_B}),
        },
    )
    .await;
    let platform_auth_server = MockResendServer::start_with_key(
        FICTIONAL_API_KEY,
        MockReply::Json {
            status: StatusCode::OK,
            body: json!({"id": FICTIONAL_RESEND_ID}),
        },
    )
    .await;

    let tenants_json = json!({
        ws_a.to_string(): {
            "enabled": true,
            "api_key_ref": "env:COMET_RESEND_KEY_A",
            "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_A",
            "from": "news@mail.a.example.invalid",
            "require_verified_domain": false
        },
        ws_b.to_string(): {
            "enabled": true,
            "api_key_ref": "env:COMET_RESEND_KEY_B",
            "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_B",
            "domain": "mail.b.example.invalid",
            "require_verified_domain": true
        },
        ws_disabled.to_string(): {
            "enabled": false,
            "api_key_ref": "env:COMET_RESEND_KEY_DISABLED",
            "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_A",
            "domain": "mail.disabled.example.invalid"
        },
        ws_missing_key.to_string(): {
            "enabled": true,
            "api_key_ref": "env:COMET_RESEND_KEY_MISSING",
            "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_A",
            "domain": "mail.missing.example.invalid"
        }
    })
    .to_string();

    let runtime = TestResendRuntime::from_env(&[
        (DELIVERY_ENV, "enabled"),
        (API_KEY_ENV, FICTIONAL_API_KEY),
        (FROM_ENV, "auth@platform.example.invalid"),
        (TENANTS_ENV, &tenants_json),
        ("COMET_RESEND_KEY_A", FICTIONAL_TENANT_A_KEY),
        ("COMET_RESEND_WEBHOOK_A", FICTIONAL_TENANT_A_WEBHOOK),
        ("COMET_RESEND_KEY_B", FICTIONAL_TENANT_B_KEY),
        ("COMET_RESEND_WEBHOOK_B", FICTIONAL_TENANT_B_WEBHOOK),
        ("COMET_RESEND_KEY_DISABLED", "re_fictional_disabled_key_003"),
    ])
    .with_endpoint(ws_a, &server_a.base_url)
    .with_endpoint(ws_b, &server_b.base_url);

    let msg_a = Message {
        from: "news@mail.a.example.invalid".to_owned(),
        to: "reader@example.invalid".to_owned(),
        subject: "Tenant A Edition".to_owned(),
        text: "Hello from Tenant A".to_owned(),
        html: "<p>Hello from Tenant A</p>".to_owned(),
        unsubscribe_url: FICTIONAL_UNSUB_URL.to_owned(),
        delivery_id: Uuid::new_v4(),
    };
    let msg_b = Message {
        from: "updates@mail.b.example.invalid".to_owned(),
        to: "reader@example.invalid".to_owned(),
        subject: "Tenant B Edition".to_owned(),
        text: "Hello from Tenant B".to_owned(),
        html: "<p>Hello from Tenant B</p>".to_owned(),
        unsubscribe_url: FICTIONAL_UNSUB_URL.to_owned(),
        delivery_id: Uuid::new_v4(),
    };

    with_test_runtime(runtime, async {
        assert!(configured_for_workspace(ws_a));
        assert!(configured_for_workspace(ws_b));
        assert!(!configured_for_workspace(ws_disabled));
        assert!(!configured_for_workspace(ws_missing_key));
        assert!(!configured_for_workspace(ws_unknown));

        // Tenant A routes strictly to Server A with Tenant A's key and workspace tag.
        assert_eq!(
            send_for_workspace(ws_a, &msg_a).await,
            Outcome::Accepted(FICTIONAL_RESEND_ID.to_owned())
        );
        // Tenant B routes strictly to Server B with Tenant B's key and workspace tag.
        assert_eq!(
            send_for_workspace(ws_b, &msg_b).await,
            Outcome::Accepted(FICTIONAL_RESEND_ID_B.to_owned())
        );

        // Cross-tenant sender spoofing or platform sender spoofing rejects before network call.
        let mut spoof_b_as_a = msg_b.clone();
        spoof_b_as_a.from = "news@mail.a.example.invalid".to_owned();
        assert!(matches!(
            send_for_workspace(ws_b, &spoof_b_as_a).await,
            Outcome::Rejected(_)
        ));
        let mut spoof_platform = msg_b.clone();
        spoof_platform.from = "auth@platform.example.invalid".to_owned();
        assert!(matches!(
            send_for_workspace(ws_b, &spoof_platform).await,
            Outcome::Rejected(_)
        ));

        // Unknown, disabled, and missing-key workspaces fail closed with Outcome::Paused.
        for bad_ws in [ws_unknown, ws_disabled, ws_missing_key] {
            let outcome = send_for_workspace(bad_ws, &msg_a).await;
            assert!(
                matches!(outcome, Outcome::Paused(_)),
                "expected Paused for workspace {bad_ws}, got {outcome:?}"
            );
            if let Outcome::Paused(reason) = outcome {
                assert!(!reason.contains(FICTIONAL_API_KEY));
                assert!(!reason.contains(FICTIONAL_TENANT_A_KEY));
                assert!(!reason.contains(FICTIONAL_TENANT_B_KEY));
            }
        }
    })
    .await;

    // Transactional login mail remains completely separate on the platform auth server.
    let auth_cfg = ResendConfig::loopback_for_testing(
        &platform_auth_server.base_url,
        FICTIONAL_API_KEY,
        "auth@platform.example.invalid",
    )
    .unwrap();
    assert!(
        send_login(
            &auth_cfg,
            "owner@platform.example.invalid",
            "https://harksome.example.invalid/#login=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        )
        .await
    );

    assert_eq!(server_a.hits(), 1);
    assert_eq!(server_b.hits(), 1);
    assert_eq!(platform_auth_server.hits(), 1);

    let req_a = &server_a.requests()[0];
    assert!(req_a.auth_verified);
    assert_eq!(req_a.body_json["from"], "news@mail.a.example.invalid");
    assert_eq!(
        req_a.body_json["tags"],
        json!([
            {"name": "comet_delivery_id", "value": msg_a.delivery_id.to_string()},
            {"name": "comet_workspace_id", "value": ws_a.to_string()}
        ])
    );

    let req_b = &server_b.requests()[0];
    assert!(req_b.auth_verified);
    assert_eq!(req_b.body_json["from"], "updates@mail.b.example.invalid");
    assert_eq!(
        req_b.body_json["tags"],
        json!([
            {"name": "comet_delivery_id", "value": msg_b.delivery_id.to_string()},
            {"name": "comet_workspace_id", "value": ws_b.to_string()}
        ])
    );

    let req_auth = &platform_auth_server.requests()[0];
    assert!(req_auth.auth_verified);
    assert_eq!(
        req_auth.body_json["from"],
        "Harksome <auth@platform.example.invalid>"
    );
    assert!(req_auth.body_json.get("tags").is_none());
}
