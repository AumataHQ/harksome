//! Authenticated Unipile inbound webhook ingestion, deduplication, association,
//! deterministic opt-out enforcement, and atomic dispatch guard updates.
//!
//! No model runs inside Comet and no outbound provider calls are made here.
//! Production ingress stays disabled and fails closed until explicitly configured.

use anyhow::{Context, Result, bail, ensure};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, PgConnection, PgPool, Row};
use std::collections::BTreeSet;
use std::env;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration as StdDuration;
use uuid::Uuid;

const MAX_BODY_BYTES: usize = 1_048_576;
const MAX_STORED_RAW_BYTES: usize = 32_768;
const MAX_STORED_RAW_STRING_BYTES: usize = 2_048;
const MAX_STORED_RAW_ARRAY_ITEMS: usize = 32;
const MAX_BODY_CHARS_BYTES: usize = 10_000;
const MAX_SUBJECT_BYTES: usize = 300;
const DEFAULT_MAX_SKEW_SECS: i64 = 300;
const MAX_ALLOWED_SKEW_SECS: i64 = 86_400;
const DEFAULT_RECONCILE_INTERVAL_MS: u64 = 5_000;
const MIN_RECONCILE_INTERVAL_MS: u64 = 50;
const MAX_RECONCILE_INTERVAL_MS: u64 = 3_600_000;
const RECONCILE_BATCH_LIMIT: i64 = 100;
const MIN_SECRET_LEN: usize = 16;
const SYSTEM_ACTOR_NAME: &str = "Unipile inbound";
const FALLBACK_SYSTEM_ACTOR_NAME: &str = "Unipile inbound (system)";

static INGRESS_ACTIVE: AtomicBool = AtomicBool::new(false);

pub fn set_ingestion_active(active: bool) {
    INGRESS_ACTIVE.store(active, Ordering::Relaxed);
}

pub fn ingestion_mode() -> &'static str {
    if INGRESS_ACTIVE.load(Ordering::Relaxed) {
        "unipile"
    } else {
        "not_connected"
    }
}

#[derive(Clone, Debug, Default)]
pub struct InboundConfig {
    pub enabled: bool,
    pub webhook_secret: Option<String>,
    pub auth_token: Option<String>,
    pub max_skew_secs: i64,
    pub reconcile_interval_ms: u64,
}

impl InboundConfig {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            webhook_secret: None,
            auth_token: None,
            max_skew_secs: DEFAULT_MAX_SKEW_SECS,
            reconcile_interval_ms: DEFAULT_RECONCILE_INTERVAL_MS,
        }
    }

    pub fn is_active(&self) -> bool {
        self.enabled && (self.webhook_secret.is_some() || self.auth_token.is_some())
    }

    pub fn from_env() -> Result<Self> {
        let enabled = env_opt("COMET_UNIPILE_WEBHOOK_ENABLED")?;
        let max_skew = env_opt("COMET_UNIPILE_WEBHOOK_MAX_SKEW_SECS")?;
        let reconcile_ms = env_opt("COMET_UNIPILE_RECONCILE_INTERVAL_MS")?;
        let webhook_secret = env_opt("COMET_UNIPILE_WEBHOOK_SECRET")?;
        let auth_token = env_opt("COMET_UNIPILE_WEBHOOK_AUTH")?;
        Self::parse_full_for_v2(
            enabled.as_deref(),
            max_skew.as_deref(),
            reconcile_ms.as_deref(),
            webhook_secret.as_deref(),
            auth_token.as_deref(),
            unipile_v2_enabled(),
        )
    }

    #[cfg(test)]
    pub(crate) fn parse(
        enabled_raw: Option<&str>,
        max_skew_raw: Option<&str>,
        webhook_secret_raw: Option<&str>,
        auth_token_raw: Option<&str>,
    ) -> Result<Self> {
        Self::parse_full(
            enabled_raw,
            max_skew_raw,
            None,
            webhook_secret_raw,
            auth_token_raw,
        )
    }

    #[cfg(test)]
    pub(crate) fn parse_full(
        enabled_raw: Option<&str>,
        max_skew_raw: Option<&str>,
        reconcile_ms_raw: Option<&str>,
        webhook_secret_raw: Option<&str>,
        auth_token_raw: Option<&str>,
    ) -> Result<Self> {
        Self::parse_full_for_v2(
            enabled_raw,
            max_skew_raw,
            reconcile_ms_raw,
            webhook_secret_raw,
            auth_token_raw,
            false,
        )
    }

    pub(crate) fn parse_full_for_v2(
        enabled_raw: Option<&str>,
        max_skew_raw: Option<&str>,
        reconcile_ms_raw: Option<&str>,
        webhook_secret_raw: Option<&str>,
        auth_token_raw: Option<&str>,
        v2_enabled: bool,
    ) -> Result<Self> {
        let enabled = match enabled_raw {
            Some(v) => match v.trim().to_ascii_lowercase().as_str() {
                "" | "0" | "false" => false,
                "1" | "true" => true,
                _ => bail!("COMET_UNIPILE_WEBHOOK_ENABLED must be 0, 1, true or false"),
            },
            None => false,
        };

        let max_skew_secs = match max_skew_raw {
            Some(v) if !v.trim().is_empty() => {
                let parsed: i64 = v
                    .trim()
                    .parse()
                    .context("COMET_UNIPILE_WEBHOOK_MAX_SKEW_SECS must be an integer")?;
                ensure!(
                    (1..=MAX_ALLOWED_SKEW_SECS).contains(&parsed),
                    "COMET_UNIPILE_WEBHOOK_MAX_SKEW_SECS must be between 1 and {MAX_ALLOWED_SKEW_SECS}"
                );
                parsed
            }
            _ => DEFAULT_MAX_SKEW_SECS,
        };

        let reconcile_interval_ms = match reconcile_ms_raw {
            Some(v) if !v.trim().is_empty() => {
                let parsed: u64 = v.trim().parse().context(
                    "COMET_UNIPILE_RECONCILE_INTERVAL_MS must be a non-negative integer",
                )?;
                ensure!(
                    parsed == 0
                        || (MIN_RECONCILE_INTERVAL_MS..=MAX_RECONCILE_INTERVAL_MS)
                            .contains(&parsed),
                    "COMET_UNIPILE_RECONCILE_INTERVAL_MS must be 0 or between {MIN_RECONCILE_INTERVAL_MS} and {MAX_RECONCILE_INTERVAL_MS}"
                );
                parsed
            }
            _ => DEFAULT_RECONCILE_INTERVAL_MS,
        };

        if !enabled {
            return Ok(Self {
                max_skew_secs,
                reconcile_interval_ms,
                ..Self::disabled()
            });
        }

        let webhook_secret = validate_secret("COMET_UNIPILE_WEBHOOK_SECRET", webhook_secret_raw)?;
        let auth_token = validate_secret("COMET_UNIPILE_WEBHOOK_AUTH", auth_token_raw)?;
        if v2_enabled {
            ensure!(
                webhook_secret.is_some(),
                "COMET_UNIPILE_V2=1 with COMET_UNIPILE_WEBHOOK_ENABLED=1 requires COMET_UNIPILE_WEBHOOK_SECRET for unipile-signature HMAC verification"
            );
        } else {
            ensure!(
                webhook_secret.is_some() || auth_token.is_some(),
                "COMET_UNIPILE_WEBHOOK_ENABLED=1 requires COMET_UNIPILE_WEBHOOK_SECRET and/or COMET_UNIPILE_WEBHOOK_AUTH"
            );
        }

        Ok(Self {
            enabled: true,
            webhook_secret,
            auth_token,
            max_skew_secs,
            reconcile_interval_ms,
        })
    }
}

/// Opt-in flag equivalent to `crate::live::v2()` (`COMET_UNIPILE_V2=1`).
fn unipile_v2_enabled() -> bool {
    env::var("COMET_UNIPILE_V2").ok().as_deref().map(str::trim) == Some("1")
}

fn env_opt(name: &str) -> Result<Option<String>> {
    match env::var(name) {
        Ok(v) => Ok(Some(v)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(e) => Err(e).with_context(|| format!("Invalid {name}")),
    }
}

fn validate_secret(name: &str, value: Option<&str>) -> Result<Option<String>> {
    match value {
        None | Some("") => Ok(None),
        Some(v) => {
            ensure!(
                v.len() >= MIN_SECRET_LEN && !v.bytes().any(|b| b == 0 || b == b'\r' || b == b'\n'),
                "{name} must be at least {MIN_SECRET_LEN} bytes and contain no control newlines or NUL"
            );
            Ok(Some(v.to_owned()))
        }
    }
}

struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Clone)]
struct InboundState {
    db: PgPool,
    config: InboundConfig,
    _reconciler: Option<Arc<AbortOnDrop>>,
}

/// Independently signed, account-filtered message.new callback. No second reconciler.
pub fn linkedin_router(db: PgPool) -> Result<Router> {
    let config = InboundConfig::parse_full_for_v2(
        env_opt("COMET_UNIPILE_LINKEDIN_ENABLED")?.as_deref(),
        None,
        None,
        env_opt("COMET_UNIPILE_LINKEDIN_SECRET")?.as_deref(),
        None,
        true,
    )?;
    ensure!(
        !config.is_active() || crate::live::v2(),
        "LinkedIn replies require Unipile v2"
    );
    Ok(Router::new()
        .route("/webhooks/unipile/linkedin", post(linkedin_handler))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(InboundState {
            db,
            config,
            _reconciler: None,
        }))
}

async fn linkedin_handler(
    State(state): State<InboundState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let now = Utc::now();
    if !state.config.is_active() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    if authenticate(&state.config, &headers, &body, now).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Ok(event) = serde_json::from_slice::<Value>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if event["type"] != "message.new"
        || !event["account_provider"]
            .as_str()
            .is_some_and(|p| p.eq_ignore_ascii_case("linkedin"))
    {
        return StatusCode::NO_CONTENT.into_response();
    }
    ingest_webhook(&state.db, &state.config, &headers, &body, now)
        .await
        .into_response()
}

pub fn router(db: PgPool, config: InboundConfig) -> Router {
    let reconciler = if config.is_active() && config.reconcile_interval_ms > 0 {
        let bg_db = db.clone();
        let interval = StdDuration::from_millis(config.reconcile_interval_ms);
        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                if reconcile_pending_accounts(&bg_db).await.is_err() {
                    eprintln!("unipile inbound reconciliation tick failed (details withheld)");
                }
            }
        });
        Some(Arc::new(AbortOnDrop(handle.abort_handle())))
    } else {
        None
    };

    Router::new()
        .route("/webhooks/unipile", post(webhook_handler))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(InboundState {
            db,
            config,
            _reconciler: reconciler,
        })
}

async fn webhook_handler(
    State(state): State<InboundState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let outcome = ingest_webhook(&state.db, &state.config, &headers, &body, Utc::now()).await;
    outcome.into_response()
}

/// Clear active opt-out dispatch guard rows when a human owner explicitly unsuppresses a contact.
pub async fn clear_opt_out_guard(
    t: &mut PgConnection,
    workspace_id: Uuid,
    contact_id: Uuid,
) -> Result<()> {
    sqlx::query(
        "UPDATE dispatch_guards SET active = false WHERE workspace_id = $1 AND contact_id = $2 AND reason = 'opt_out' AND active",
    )
    .bind(workspace_id)
    .bind(contact_id)
    .execute(t)
    .await?;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct WebhookResponse {
    pub status: StatusCode,
    pub body: Value,
}

impl IntoResponse for WebhookResponse {
    fn into_response(self) -> Response {
        (self.status, Json(self.body)).into_response()
    }
}

pub(crate) async fn ingest_webhook(
    db: &PgPool,
    config: &InboundConfig,
    headers: &HeaderMap,
    raw_body: &[u8],
    now: DateTime<Utc>,
) -> WebhookResponse {
    if !config.is_active() {
        return WebhookResponse {
            status: StatusCode::SERVICE_UNAVAILABLE,
            body: json!({"error": "Unipile webhook ingress is disabled"}),
        };
    }
    if raw_body.len() > MAX_BODY_BYTES {
        return WebhookResponse {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            body: json!({"error": "Payload too large"}),
        };
    }
    if let Err(reason) = authenticate(config, headers, raw_body, now) {
        let _ = reason;
        return WebhookResponse {
            status: StatusCode::UNAUTHORIZED,
            body: json!({"error": "Webhook authentication failed"}),
        };
    }

    let event = match parse_unipile_event(raw_body, now) {
        Ok(ev) => ev,
        Err(msg) => {
            return WebhookResponse {
                status: StatusCode::BAD_REQUEST,
                body: json!({"error": msg}),
            };
        }
    };

    // If an earlier authenticated webhook for this same provider_account_id was held in
    // `unmatched_account` before the account was mapped, flush those older pending rows first
    // (excluding this delivery's own dedup_key so an explicit replay returns `processed`).
    if reconcile_other_pending_for_provider_account(
        db,
        &event.provider_account_id,
        &event.dedup_key,
    )
    .await
    .is_err()
    {
        eprintln!("unipile inbound pre-flush failed (details withheld)");
    }

    match process_event(db, event).await {
        Ok(outcome) => WebhookResponse {
            status: StatusCode::OK,
            body: json!({"ok": true, "outcome": outcome.as_str()}),
        },
        Err(_) => {
            eprintln!("unipile inbound persistence failed (details withheld)");
            WebhookResponse {
                status: StatusCode::SERVICE_UNAVAILABLE,
                body: json!({"error": "Temporary persistence error"}),
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IngestOutcome {
    Processed,
    Duplicate,
    Unmatched,
    Ignored,
}

impl IngestOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Processed => "processed",
            Self::Duplicate => "duplicate",
            Self::Unmatched => "unmatched",
            Self::Ignored => "ignored",
        }
    }
}

fn single_header<'a>(
    headers: &'a HeaderMap,
    name: &str,
) -> std::result::Result<Option<&'a str>, &'static str> {
    let mut values = headers.get_all(name).iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err("duplicate auth header");
    }
    let text = first.to_str().map_err(|_| "non-utf8 header")?;
    Ok(Some(text))
}

/// Authenticate using every configured mechanism so enabling both HMAC and custom auth never downgrades.
fn authenticate(
    config: &InboundConfig,
    headers: &HeaderMap,
    raw_body: &[u8],
    now: DateTime<Utc>,
) -> std::result::Result<(), &'static str> {
    if !config.is_active() {
        return Err("disabled");
    }
    if let Some(secret) = config.webhook_secret.as_deref() {
        let sig = single_header(headers, "unipile-signature")?.ok_or("missing signature")?;
        verify_unipile_signature(secret.as_bytes(), sig, raw_body, now, config.max_skew_secs)?;
    }
    if let Some(expected_token) = config.auth_token.as_deref() {
        let supplied = single_header(headers, "unipile-auth")?.ok_or("missing auth header")?;
        if !constant_time_eq(supplied.as_bytes(), expected_token.as_bytes()) {
            return Err("invalid auth header");
        }
    }
    Ok(())
}

/// Verify Unipile's `unipile-signature: t=<unix_sec>,v0=<hex_hmac_sha256>` header
/// over `"{t}.{raw_body}"` with bounded timestamp skew.
fn verify_unipile_signature(
    secret: &[u8],
    header_value: &str,
    raw_body: &[u8],
    now: DateTime<Utc>,
    max_skew_secs: i64,
) -> std::result::Result<(), &'static str> {
    let mut timestamp_str: Option<&str> = None;
    let mut sig_hex: Option<&str> = None;

    for part in header_value.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err("empty signature component");
        }
        let (k, v) = part
            .split_once('=')
            .ok_or("malformed signature component")?;
        let (k, v) = (k.trim(), v.trim());
        if k == "t" {
            if timestamp_str.replace(v).is_some() {
                return Err("duplicate timestamp");
            }
        } else if k == "v0" && sig_hex.replace(v).is_some() {
            return Err("duplicate v0 signature");
        }
    }

    let t_str = timestamp_str.ok_or("missing timestamp")?;
    let v0_hex = sig_hex.ok_or("missing v0 signature")?;

    if !t_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err("non-numeric timestamp");
    }
    let ts: i64 = t_str.parse().map_err(|_| "invalid timestamp")?;
    let skew = now
        .timestamp()
        .checked_sub(ts)
        .ok_or("timestamp overflow")?
        .saturating_abs();
    if skew > max_skew_secs {
        return Err("timestamp outside skew window");
    }

    let supplied = decode_hex_32(v0_hex).ok_or("invalid signature hex")?;
    let expected = hmac_sha256(secret, &[t_str.as_bytes(), b".", raw_body]);
    if !constant_time_eq_32(&expected, &supplied) {
        return Err("signature mismatch");
    }
    Ok(())
}

/// RFC 2104 HMAC-SHA256 using `sha2::Sha256`.
pub(crate) fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        let hashed = Sha256::digest(key);
        block[..32].copy_from_slice(&hashed);
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= block[i];
        opad[i] ^= block[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    for part in parts {
        inner.update(part);
    }
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    outer.finalize().into()
}

fn constant_time_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= std::hint::black_box(a[i] ^ b[i]);
    }
    diff == 0
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let da: [u8; 32] = Sha256::digest(a).into();
    let db: [u8; 32] = Sha256::digest(b).into();
    let digest_eq = constant_time_eq_32(&da, &db);
    digest_eq && a.len() == b.len()
}

fn decode_hex_32(s: &str) -> Option<[u8; 32]> {
    let bytes = s.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        let hi = hex_nibble(bytes[i * 2])?;
        let lo = hex_nibble(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParsedKind {
    Message,
    Bounce,
    Ignored,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    Inbound,
    Outbound,
    Unknown,
}

#[derive(Debug)]
struct NormalizedEvent {
    provider_event_id: Option<String>,
    dedup_key: String,
    provider_account_id: String,
    account_scope_id: Option<String>,
    raw_event_type: String,
    kind: ParsedKind,
    declared_channel: Option<String>,
    provider_message_id: Option<String>,
    provider_thread_id: Option<String>,
    explicit_is_sender: Option<bool>,
    account_user_id: Option<String>,
    email_role: Option<String>,
    email_folders: Vec<String>,
    v2_upsert_folder: Option<String>,
    original_email_id: Option<String>,
    sender_candidates: Vec<String>,
    sender_display: String,
    recipient_candidates: Vec<String>,
    all_recipient_candidates: Vec<String>,
    subject: String,
    body: String,
    body_truncated: bool,
    occurred_at: DateTime<Utc>,
    opt_out_reason: Option<String>,
    bounce_meta: Option<Value>,
    raw_payload: Value,
}

fn parse_unipile_event(
    raw_body: &[u8],
    now: DateTime<Utc>,
) -> std::result::Result<NormalizedEvent, &'static str> {
    if raw_body.contains(&0) {
        return Err("Invalid NUL byte in payload");
    }
    let raw: Value = serde_json::from_slice(raw_body).map_err(|_| "Malformed JSON payload")?;
    if json_contains_nul(&raw) {
        return Err("Invalid NUL character in payload");
    }
    let raw_sha256 = hex_encode(&Sha256::digest(raw_body));
    parse_unipile_value(raw, raw_body.len(), &raw_sha256, now)
}

fn parse_unipile_value(
    raw: Value,
    raw_len: usize,
    raw_sha256: &str,
    now: DateTime<Utc>,
) -> std::result::Result<NormalizedEvent, &'static str> {
    let Some(root) = raw.as_object() else {
        return Err("Payload must be a JSON object");
    };

    // Never read workspace_id / workspace / tenant_id from the webhook payload.
    let provider_account_id = non_empty_str(root.get("account_id"), 256)
        .ok_or("Missing account_id")?
        .to_owned();

    let is_v2 = root.get("type").and_then(Value::as_str).is_some()
        && root.get("payload").and_then(Value::as_object).is_some();

    let (raw_event_type, body_obj, provider_event_id, top_created_at, top_provider) = if is_v2 {
        let event_type = non_empty_str(root.get("type"), 100)
            .ok_or("Invalid event type")?
            .to_owned();
        let payload = root
            .get("payload")
            .and_then(Value::as_object)
            .ok_or("Missing payload object")?;
        let event_id = non_empty_str(root.get("id"), 256).map(str::to_owned);
        let created_at = parse_optional_timestamp(root.get("created_at"))?;
        let provider = non_empty_str(root.get("account_provider"), 64);
        (event_type, payload, event_id, created_at, provider)
    } else {
        let event_type = non_empty_str(root.get("event"), 100)
            .ok_or("Missing event or type")?
            .to_owned();
        let event_id = non_empty_str(root.get("event_id"), 256)
            .or_else(|| non_empty_str(root.get("id"), 256))
            .map(str::to_owned);
        let provider = non_empty_str(root.get("account_type"), 64).or_else(|| {
            root.get("account_info")
                .and_then(|v| non_empty_str(v.get("type"), 64))
        });
        (event_type, root, event_id, None, provider)
    };

    let normalized_type = raw_event_type.to_ascii_lowercase();
    let kind = match normalized_type.as_str() {
        "message_received" | "message.new" | "mail_received" | "email.new" => ParsedKind::Message,
        "email.new.bounce" | "mail_bounced" | "email_bounced" => ParsedKind::Bounce,
        _ => ParsedKind::Ignored,
    };

    let is_email_event = matches!(
        normalized_type.as_str(),
        "mail_received"
            | "email.new"
            | "email.new.bounce"
            | "mail_bounced"
            | "email_bounced"
            | "mail_sent"
            | "email.sent"
            | "mail_moved"
            | "email.update"
            | "email.delete"
            | "email.draft.new"
            | "email.draft.delete"
            | "email.folder.create"
            | "email.folder.update"
            | "email.folder.delete"
    );

    // Official Unipile v2 `email.new` wraps the Email object at `payload.email` alongside
    // `payload.folder_id`. Preserve compatibility with flat `payload` objects used in tests/v1.
    let email_obj = if is_v2 && is_email_event {
        body_obj
            .get("email")
            .and_then(Value::as_object)
            .unwrap_or(body_obj)
    } else {
        body_obj
    };
    let v2_upsert_folder = if is_v2 && normalized_type == "email.new" {
        non_empty_str(body_obj.get("folder_id"), 128).map(|f| f.to_ascii_lowercase())
    } else {
        None
    };
    let account_scope_id = reconcile_consistent_scopes(&[
        non_empty_str(root.get("account_scope_id"), 128),
        non_empty_str(body_obj.get("account_scope_id"), 128),
        non_empty_str(email_obj.get("account_scope_id"), 128),
    ])?;

    let declared_channel = if is_email_event {
        Some("email".to_owned())
    } else {
        top_provider
            .or_else(|| non_empty_str(body_obj.get("account_type"), 64))
            .or_else(|| non_empty_str(body_obj.get("provider"), 64))
            .or_else(|| {
                body_obj
                    .get("account_info")
                    .and_then(|v| non_empty_str(v.get("type"), 64))
            })
            .and_then(map_provider_to_channel)
            .map(str::to_owned)
    };

    let occurred_at = parse_optional_timestamp(email_obj.get("timestamp"))?
        .or(parse_optional_timestamp(email_obj.get("date"))?)
        .or(parse_optional_timestamp(body_obj.get("timestamp"))?)
        .or(parse_optional_timestamp(body_obj.get("date"))?)
        .or(top_created_at)
        .unwrap_or(now);

    let original_email_id = if kind == ParsedKind::Bounce {
        non_empty_str(body_obj.get("email_id"), 512)
            .or_else(|| non_empty_str(email_obj.get("email_id"), 512))
            .map(str::to_owned)
    } else {
        None
    };

    let provider_message_id = match kind {
        ParsedKind::Bounce => non_empty_str(body_obj.get("bounce_id"), 512)
            .or_else(|| non_empty_str(body_obj.get("id"), 512))
            .or_else(|| non_empty_str(body_obj.get("email_id"), 512))
            .map(str::to_owned),
        _ if is_email_event => non_empty_str(email_obj.get("email_id"), 512)
            .or_else(|| non_empty_str(email_obj.get("id"), 512))
            .or_else(|| non_empty_str(email_obj.get("provider_id"), 512))
            .or_else(|| non_empty_str(email_obj.get("message_id"), 512))
            .or_else(|| non_empty_str(body_obj.get("email_id"), 512))
            .or_else(|| non_empty_str(body_obj.get("id"), 512))
            .map(str::to_owned),
        _ => non_empty_str(body_obj.get("message_id"), 512)
            .or_else(|| non_empty_str(body_obj.get("id"), 512))
            .or_else(|| non_empty_str(body_obj.get("provider_message_id"), 512))
            .map(str::to_owned),
    };

    let provider_thread_id = if is_email_event {
        non_empty_str(email_obj.get("thread_id"), 512)
            .or_else(|| non_empty_str(body_obj.get("thread_id"), 512))
            .or_else(|| {
                email_obj
                    .get("in_reply_to")
                    .or_else(|| body_obj.get("in_reply_to"))
                    .and_then(|v| {
                        non_empty_str(v.get("id"), 512)
                            .or_else(|| non_empty_str(v.get("message_id"), 512))
                            .or_else(|| non_empty_str(Some(v), 512))
                    })
            })
            .map(str::to_owned)
            .or_else(|| extract_header_thread_id(email_obj.get("headers")))
            .or_else(|| {
                non_empty_str(email_obj.get("message_id"), 512)
                    .or_else(|| non_empty_str(email_obj.get("email_id"), 512))
                    .or_else(|| non_empty_str(email_obj.get("id"), 512))
                    .or_else(|| non_empty_str(body_obj.get("email_id"), 512))
                    .or_else(|| non_empty_str(body_obj.get("id"), 512))
                    .map(str::to_owned)
            })
    } else {
        non_empty_str(body_obj.get("chat_id"), 512)
            .or_else(|| non_empty_str(body_obj.get("provider_chat_id"), 512))
            .or_else(|| non_empty_str(body_obj.get("thread_id"), 512))
            .map(str::to_owned)
    };

    let is_system_event = is_truthy_flag(body_obj.get("is_event"))
        || (!is_email_event && is_truthy_flag(body_obj.get("is_deleted")));
    let mut kind = kind;
    if is_system_event && kind == ParsedKind::Message {
        kind = ParsedKind::Ignored;
    }
    // Official v2 `email.new` is also emitted when moving an email into Trash or Spam;
    // ignore non-inbox trash/spam folder upserts so deletes never synthesize new replies.
    if kind == ParsedKind::Message
        && v2_upsert_folder
            .as_deref()
            .is_some_and(is_trash_or_spam_folder)
    {
        kind = ParsedKind::Ignored;
    }

    let account_user_id = body_obj
        .get("account_info")
        .and_then(|v| non_empty_str(v.get("user_id"), 512))
        .or_else(|| {
            root.get("account_info")
                .and_then(|v| non_empty_str(v.get("user_id"), 512))
        });

    let mut sender_candidates = Vec::new();
    let mut sender_display = String::new();
    if is_email_event {
        for source in [email_obj, body_obj] {
            collect_email_attendee(
                source.get("from_attendee"),
                &mut sender_candidates,
                &mut sender_display,
            );
            collect_email_attendee(
                source.get("from"),
                &mut sender_candidates,
                &mut sender_display,
            );
            collect_email_attendee(
                source.get("sender"),
                &mut sender_candidates,
                &mut sender_display,
            );
            if !sender_candidates.is_empty() {
                break;
            }
        }
    } else {
        if let Some(sid) = non_empty_str(body_obj.get("sender_id"), 512) {
            push_unique(&mut sender_candidates, sid);
            if sender_display.is_empty() {
                sender_display = sid.to_owned();
            }
        }
        if let Some(sender) = body_obj.get("sender") {
            for field in [
                "attendee_provider_id",
                "attendee_id",
                "public_identifier",
                "identifier",
                "handle",
                "profile_url",
                "id",
            ] {
                if let Some(val) = non_empty_str(sender.get(field), 512) {
                    push_unique(&mut sender_candidates, val);
                    if sender_display.is_empty() {
                        sender_display = val.to_owned();
                    }
                }
            }
            if let Some(phone) = sender
                .get("attendee_specifics")
                .and_then(|v| non_empty_str(v.get("phone_number"), 128))
            {
                push_unique(&mut sender_candidates, phone);
                if sender_display.is_empty() {
                    sender_display = phone.to_owned();
                }
            }
            if sender_display.is_empty()
                && let Some(name) = non_empty_str(sender.get("attendee_name"), 200)
                    .or_else(|| non_empty_str(sender.get("name"), 200))
            {
                sender_display = name.to_owned();
            }
        }
    }

    let mut recipient_candidates = Vec::new();
    for field in ["recipient", "bounced_recipient", "original_recipient"] {
        if let Some(val) = non_empty_str(body_obj.get(field), 512)
            && let Some(addr) = normalize_email_candidate(val)
        {
            push_unique(&mut recipient_candidates, &addr);
        }
    }
    // Official v2 `email.new.bounce` encodes bounced recipients in `addresses`
    // (comma-separated string per Unipile docs, or array of addresses).
    if let Some(addresses) = body_obj
        .get("addresses")
        .or_else(|| email_obj.get("addresses"))
    {
        collect_comma_separated_emails(addresses, &mut recipient_candidates);
    }
    for source in [email_obj, body_obj] {
        for array_field in ["to_attendees", "to", "recipients"] {
            if let Some(arr) = source.get(array_field).and_then(Value::as_array) {
                for item in arr {
                    let mut ignored_display = String::new();
                    collect_email_attendee(
                        Some(item),
                        &mut recipient_candidates,
                        &mut ignored_display,
                    );
                }
            }
        }
        if !recipient_candidates.is_empty() {
            break;
        }
    }
    let mut all_recipient_candidates = recipient_candidates.clone();
    for source in [email_obj, body_obj] {
        let mut found_extra = false;
        for array_field in ["cc_attendees", "cc", "bcc_attendees", "bcc"] {
            if let Some(arr) = source.get(array_field).and_then(Value::as_array) {
                found_extra = true;
                for item in arr {
                    let mut ignored_display = String::new();
                    collect_email_attendee(
                        Some(item),
                        &mut all_recipient_candidates,
                        &mut ignored_display,
                    );
                }
            }
        }
        if found_extra {
            break;
        }
    }

    let explicit_is_sender = parse_optional_flag(email_obj.get("is_sender"))
        .or_else(|| parse_optional_flag(body_obj.get("is_sender")))
        .or_else(|| parse_optional_flag(root.get("is_sender")));
    let email_role = non_empty_str(email_obj.get("role"), 64)
        .or_else(|| non_empty_str(body_obj.get("role"), 64))
        .or_else(|| non_empty_str(body_obj.get("folder_role"), 64))
        .map(|r| r.trim().to_ascii_lowercase());
    let mut email_folders = Vec::new();
    for source in [email_obj, body_obj] {
        if let Some(arr) = source.get("folders").and_then(Value::as_array) {
            for item in arr {
                if let Some(folder) = non_empty_str(Some(item), 128) {
                    push_unique(&mut email_folders, &folder.to_ascii_lowercase());
                }
            }
        }
        if let Some(folder) = non_empty_str(source.get("folder"), 128) {
            push_unique(&mut email_folders, &folder.to_ascii_lowercase());
        }
    }
    if let Some(ref f) = v2_upsert_folder {
        push_unique(&mut email_folders, f);
    }

    let raw_subject = non_empty_str(email_obj.get("subject"), 2000)
        .or_else(|| non_empty_str(body_obj.get("subject"), 2000))
        .unwrap_or("");
    let clean_subject = sanitize_subject(raw_subject);

    let raw_text = if is_email_event {
        non_empty_str(email_obj.get("body_plain"), MAX_BODY_BYTES)
            .or_else(|| non_empty_str(email_obj.get("text"), MAX_BODY_BYTES))
            .or_else(|| non_empty_str(email_obj.get("body"), MAX_BODY_BYTES))
            .or_else(|| non_empty_str(body_obj.get("body_plain"), MAX_BODY_BYTES))
            .or_else(|| non_empty_str(body_obj.get("text"), MAX_BODY_BYTES))
            .or_else(|| non_empty_str(body_obj.get("body"), MAX_BODY_BYTES))
            .or_else(|| non_empty_str(body_obj.get("reason"), MAX_BODY_BYTES))
            .or_else(|| non_empty_str(email_obj.get("snippet"), MAX_BODY_BYTES))
            .unwrap_or("")
    } else {
        non_empty_str(body_obj.get("text"), MAX_BODY_BYTES)
            .or_else(|| non_empty_str(body_obj.get("message"), MAX_BODY_BYTES))
            .or_else(|| non_empty_str(body_obj.get("body_plain"), MAX_BODY_BYTES))
            .or_else(|| non_empty_str(body_obj.get("body"), MAX_BODY_BYTES))
            .unwrap_or("")
    };
    let explicit_opt_out = is_truthy_flag(email_obj.get("opt_out"))
        || is_truthy_flag(email_obj.get("unsubscribed"))
        || is_truthy_flag(body_obj.get("opt_out"))
        || is_truthy_flag(body_obj.get("unsubscribed"))
        || is_truthy_flag(root.get("opt_out"));
    // Evaluate deterministic opt-out rules on the full unquoted text BEFORE truncating the stored body,
    // so large HTML emails (e.g. 300KB with <style> headers or quoted threads) still detect opt-outs reliably.
    let opt_out_reason = if kind == ParsedKind::Message {
        detect_opt_out(&clean_subject, raw_text, explicit_opt_out).map(str::to_owned)
    } else {
        None
    };
    let (body, body_truncated) = truncate_utf8(raw_text, MAX_BODY_CHARS_BYTES);

    let bounce_meta = if kind == ParsedKind::Bounce {
        Some(json!({
            "bounce_id": body_obj.get("bounce_id").and_then(Value::as_str),
            "bounce_type": body_obj.get("type").and_then(Value::as_str),
            "bounce_code": body_obj.get("code"),
            "bounce_reason": body_obj.get("reason").and_then(Value::as_str),
            "original_email_id": body_obj.get("email_id").and_then(Value::as_str),
        }))
    } else {
        None
    };

    let dedup_key = if let Some(evt_id) = &provider_event_id {
        format!("evt:{evt_id}")
    } else if let Some(msg_id) = &provider_message_id {
        format!("msg:{provider_account_id}:{normalized_type}:{msg_id}")
    } else {
        format!("sha256:{raw_sha256}")
    };

    let account_user_id = account_user_id.map(str::to_owned);
    let bounded_raw = bound_raw_payload(
        raw,
        raw_len,
        raw_sha256,
        &provider_account_id,
        &normalized_type,
    );

    Ok(NormalizedEvent {
        provider_event_id,
        dedup_key,
        provider_account_id,
        account_scope_id,
        raw_event_type: normalized_type,
        kind,
        declared_channel,
        provider_message_id,
        provider_thread_id,
        explicit_is_sender,
        account_user_id,
        email_role,
        email_folders,
        v2_upsert_folder,
        original_email_id,
        sender_candidates,
        sender_display,
        recipient_candidates,
        all_recipient_candidates,
        subject: clean_subject,
        body,
        body_truncated,
        occurred_at,
        opt_out_reason,
        bounce_meta,
        raw_payload: bounded_raw,
    })
}

/// Keep persisted raw webhook payloads strictly bounded for safe PostgreSQL storage
/// while preserving auditability (`_original_bytes` and `_raw_sha256`).
fn bound_raw_payload(
    raw: Value,
    original_len: usize,
    raw_sha256: &str,
    provider_account_id: &str,
    event_type: &str,
) -> Value {
    if original_len <= MAX_STORED_RAW_BYTES {
        return raw;
    }
    let mut compact = compact_json_value(raw, 0);
    if let Some(obj) = compact.as_object_mut() {
        obj.insert("_truncated".into(), json!(true));
        obj.insert("_original_bytes".into(), json!(original_len));
        obj.insert("_raw_sha256".into(), json!(raw_sha256));
    }
    if serde_json::to_vec(&compact).is_ok_and(|bytes| bytes.len() <= MAX_STORED_RAW_BYTES) {
        return compact;
    }
    json!({
        "_truncated": true,
        "_original_bytes": original_len,
        "_raw_sha256": raw_sha256,
        "account_id": provider_account_id,
        "event_type": event_type,
    })
}

fn compact_json_value(value: Value, depth: usize) -> Value {
    if depth >= 6 {
        return json!("[truncated]");
    }
    match value {
        Value::String(s) => {
            if s.len() <= MAX_STORED_RAW_STRING_BYTES {
                Value::String(s)
            } else {
                let (head, _) = truncate_utf8(&s, MAX_STORED_RAW_STRING_BYTES);
                Value::String(format!("{head}...[truncated]"))
            }
        }
        Value::Array(items) => {
            let total = items.len();
            let mut out: Vec<Value> = items
                .into_iter()
                .take(MAX_STORED_RAW_ARRAY_ITEMS)
                .map(|v| compact_json_value(v, depth + 1))
                .collect();
            if total > MAX_STORED_RAW_ARRAY_ITEMS {
                out.push(json!(format!(
                    "...[{} more items truncated]",
                    total - MAX_STORED_RAW_ARRAY_ITEMS
                )));
            }
            Value::Array(out)
        }
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map.into_iter().take(64) {
                out.insert(k, compact_json_value(v, depth + 1));
            }
            Value::Object(out)
        }
        other => other,
    }
}

fn non_empty_str(value: Option<&Value>, max_bytes: usize) -> Option<&str> {
    let s = value?.as_str()?.trim();
    if s.is_empty() || s.len() > max_bytes || s.contains('\0') {
        return None;
    }
    Some(s)
}

fn reconcile_consistent_scopes(
    candidates: &[Option<&str>],
) -> std::result::Result<Option<String>, &'static str> {
    let mut resolved: Option<&str> = None;
    for candidate in candidates.iter().flatten() {
        if let Some(prev) = resolved {
            if prev != *candidate {
                return Err("Conflicting account_scope_id values in payload");
            }
        } else {
            resolved = Some(*candidate);
        }
    }
    Ok(resolved.map(str::to_owned))
}

fn parse_optional_flag(value: Option<&Value>) -> Option<bool> {
    match value {
        Some(Value::Bool(b)) => Some(*b),
        Some(Value::Number(n)) => n.as_i64().map(|v| v != 0),
        _ => None,
    }
}

fn is_truthy_flag(value: Option<&Value>) -> bool {
    parse_optional_flag(value) == Some(true)
}

fn parse_optional_timestamp(
    value: Option<&Value>,
) -> std::result::Result<Option<DateTime<Utc>>, &'static str> {
    let Some(v) = value else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let parsed = DateTime::parse_from_rfc3339(trimmed)
            .map(|dt| dt.with_timezone(&Utc))
            .map_err(|_| "Invalid RFC 3339 timestamp")?;
        return Ok(Some(parsed));
    }
    if let Some(num) = v.as_i64() {
        // Distinguish Unix milliseconds (>= 10^12) from Unix seconds.
        let dt = if num.abs() >= 1_000_000_000_000 {
            DateTime::from_timestamp_millis(num)
        } else {
            DateTime::from_timestamp(num, 0)
        }
        .ok_or("Invalid Unix timestamp")?;
        return Ok(Some(dt));
    }
    Err("Invalid timestamp field")
}

fn map_provider_to_channel(provider: &str) -> Option<&'static str> {
    match provider.trim().to_ascii_uppercase().as_str() {
        "GOOGLE" | "GOOGLE_OAUTH" | "GMAIL" | "MICROSOFT" | "OUTLOOK" | "IMAP" | "MAIL"
        | "EMAIL" => Some("email"),
        "LINKEDIN" => Some("linkedin"),
        "WHATSAPP" => Some("whatsapp"),
        "SMS" | "MOBILE" | "GOOGLE_MESSAGES" => Some("sms"),
        _ => None,
    }
}

/// Derive a stable email thread identifier from V2 `headers` (`[{name, value}]`) following
/// Unipile V2's documented header precedence: `References`, `In-Reply-To`, then `Message-ID`.
fn extract_header_thread_id(headers: Option<&Value>) -> Option<String> {
    let arr = headers?.as_array()?;
    for target in ["references", "in-reply-to", "message-id"] {
        for item in arr {
            let Some(name) = non_empty_str(item.get("name"), 128) else {
                continue;
            };
            if !name.eq_ignore_ascii_case(target) {
                continue;
            }
            let Some(val) = non_empty_str(item.get("value"), 2048) else {
                continue;
            };
            if let Some(first) = val.split_whitespace().next()
                && !first.is_empty()
                && first.len() <= 512
            {
                return Some(first.to_owned());
            }
        }
    }
    None
}

/// Parse Unipile v2 `email.new.bounce` `addresses` (comma/semicolon-separated string or array).
fn collect_comma_separated_emails(value: &Value, out: &mut Vec<String>) {
    if let Some(s) = value.as_str() {
        for part in s.split([',', ';']) {
            if let Some(addr) = normalize_email_candidate(part) {
                push_unique(out, &addr);
            }
        }
        return;
    }
    if let Some(arr) = value.as_array() {
        for item in arr {
            let mut ignored = String::new();
            collect_email_attendee(Some(item), out, &mut ignored);
        }
    }
}

fn json_contains_nul(value: &Value) -> bool {
    match value {
        Value::String(s) => s.contains('\0'),
        Value::Array(items) => items.iter().any(json_contains_nul),
        Value::Object(map) => map
            .iter()
            .any(|(k, v)| k.contains('\0') || json_contains_nul(v)),
        _ => false,
    }
}

fn collect_email_attendee(value: Option<&Value>, out: &mut Vec<String>, display: &mut String) {
    let Some(v) = value else {
        return;
    };
    if let Some(items) = v.as_array() {
        for item in items {
            collect_email_attendee(Some(item), out, display);
        }
        return;
    }
    if let Some(s) = v.as_str() {
        if let Some(addr) = normalize_email_candidate(s) {
            push_unique(out, &addr);
            if display.is_empty() {
                *display = addr;
            }
        }
        return;
    }
    for field in ["identifier", "email", "address"] {
        if let Some(s) = non_empty_str(v.get(field), 512)
            && let Some(addr) = normalize_email_candidate(s)
        {
            push_unique(out, &addr);
            if display.is_empty() {
                *display = addr;
            }
        }
    }
}

fn normalize_email_candidate(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let candidate = if let (Some(start), Some(end)) = (trimmed.rfind('<'), trimmed.rfind('>'))
        && start < end
    {
        trimmed[start + 1..end].trim()
    } else {
        trimmed
    };
    let lower = candidate.to_ascii_lowercase();
    let mut parts = lower.split('@');
    let local = parts.next()?;
    let domain = parts.next()?;
    if parts.next().is_some()
        || local.is_empty()
        || !domain.contains('.')
        || lower.chars().any(char::is_whitespace)
    {
        return None;
    }
    Some(lower)
}

fn push_unique(list: &mut Vec<String>, value: &str) {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return;
    }
    if !list.iter().any(|existing| existing == trimmed) {
        list.push(trimmed.to_owned());
    }
}

fn sanitize_subject(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if matches!(c, '\r' | '\n' | '\0') {
                ' '
            } else {
                c
            }
        })
        .collect();
    let (out, _) = truncate_utf8(cleaned.trim(), MAX_SUBJECT_BYTES);
    out
}

fn truncate_utf8(s: &str, max_bytes: usize) -> (String, bool) {
    if s.len() <= max_bytes {
        return (s.to_owned(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    (s[..end].to_owned(), true)
}

/// Convert basic HTML email bodies into plain lines while stripping `<blockquote>` blocks,
/// so HTML-only replies still match opt-out rules without tripping on quoted outbound footers.
/// Convert basic HTML email bodies into plain lines while stripping `<blockquote>`, `<style>`,
/// `<script>`, and `<head>` blocks, so HTML-only replies match opt-out rules without tripping on
/// CSS or quoted outbound footers.
fn strip_html_preserving_lines(input: &str) -> String {
    if !input.contains('<') && !input.contains('&') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len().min(65_536));
    let bytes = input.as_bytes();
    let mut i = 0;
    let mut quote_depth: usize = 0;
    let mut skip_depth: usize = 0;
    while i < bytes.len() {
        if bytes[i] == b'<'
            && let Some(rel_end) = input[i..].find('>')
        {
            let tag_inner = input[i + 1..i + rel_end].trim();
            let first = tag_inner.as_bytes().first().copied();
            if first.is_some_and(|b| b.is_ascii_alphabetic() || b == b'/' || b == b'!') {
                let lower = tag_inner.to_ascii_lowercase();
                let closing = lower.starts_with('/');
                let name = lower
                    .trim_start_matches('/')
                    .split(|c: char| c.is_ascii_whitespace() || c == '/')
                    .next()
                    .unwrap_or("");
                if name == "blockquote" {
                    if closing {
                        quote_depth = quote_depth.saturating_sub(1);
                    } else {
                        quote_depth += 1;
                    }
                } else if matches!(name, "style" | "script" | "head") {
                    if closing {
                        skip_depth = skip_depth.saturating_sub(1);
                    } else {
                        skip_depth += 1;
                    }
                } else if quote_depth == 0
                    && skip_depth == 0
                    && matches!(name, "br" | "p" | "div" | "li" | "tr" | "hr")
                {
                    out.push('\n');
                }
                i += rel_end + 1;
                continue;
            }
        }
        if quote_depth == 0 && skip_depth == 0 && bytes[i] == b'&' {
            let rest = &input[i..];
            if let Some((replacement, len)) = decode_common_html_entity(rest) {
                out.push(replacement);
                i += len;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        if quote_depth == 0 && skip_depth == 0 {
            out.push(ch);
        }
        i += ch.len_utf8();
    }
    out
}

fn decode_common_html_entity(rest: &str) -> Option<(char, usize)> {
    let end = rest.find(';')?;
    if end > 10 {
        return None;
    }
    let entity = &rest[1..end];
    let ch = match entity.to_ascii_lowercase().as_str() {
        "apos" | "#39" | "#x27" | "rsquo" | "lsquo" | "#8217" | "#8216" | "#x2019" | "#x2018" => {
            '\''
        }
        "nbsp" | "#160" | "#xa0" => ' ',
        "ndash" | "mdash" | "#8211" | "#8212" => '-',
        "amp" => '&',
        "quot" => '"',
        _ => return None,
    };
    Some((ch, end + 1))
}

/// Extract fresh reply text while skipping quoted email history lines (`>`, `On ... wrote:`,
/// `-----Original Message-----`, HTML `<blockquote>`, etc.) so our own outbound unsubscribe footer
/// cannot trigger a false opt-out.
fn fresh_reply_text(body: &str) -> String {
    let normalized = strip_html_preserving_lines(body);
    let mut kept = Vec::new();
    let lines: Vec<&str> = normalized.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        let lower = trimmed.to_ascii_lowercase();
        if trimmed.starts_with('>') {
            i += 1;
            continue;
        }
        if lower == "-----original message-----"
            || lower.starts_with("-----original message")
            || lower.starts_with("________")
            || (lower.starts_with("on ") && lower.ends_with("wrote:"))
            || (lower.starts_with("from:")
                && lines.get(i + 1).is_some_and(|next| {
                    let nl = next.trim().to_ascii_lowercase();
                    nl.starts_with("sent:") || nl.starts_with("date:") || nl.starts_with("to:")
                }))
        {
            break;
        }
        kept.push(trimmed);
        i += 1;
    }
    kept.join("\n")
}

/// Deterministic, auditable opt-out rule matcher. No model runs inside Comet.
pub(crate) fn detect_opt_out(
    subject: &str,
    body: &str,
    explicit_opt_out: bool,
) -> Option<&'static str> {
    if explicit_opt_out {
        return Some("provider:explicit_opt_out");
    }

    let fresh = fresh_reply_text(body);
    let collapsed = collapse_ws_lower(&fresh);
    let stripped = collapsed
        .trim_matches(|c: char| !c.is_ascii_alphanumeric())
        .trim();

    // Standalone compliance keywords (CTIA/TCPA SMS/WhatsApp + direct unsubscribe replies).
    for (kw, reason) in [
        ("stop", "keyword:stop"),
        ("stopall", "keyword:stopall"),
        ("stop all", "keyword:stop_all"),
        ("unsubscribe", "keyword:unsubscribe"),
        ("optout", "keyword:opt_out"),
        ("opt-out", "keyword:opt_out"),
        ("opt out", "keyword:opt_out"),
        ("cancel", "keyword:cancel"),
        ("end", "keyword:end"),
        ("quit", "keyword:quit"),
        ("remove me", "keyword:remove_me"),
    ] {
        if stripped == kw {
            return Some(reason);
        }
    }

    // Subject-line explicit opt-out.
    let subj_collapsed = collapse_ws_lower(subject);
    let subj_stripped = subj_collapsed
        .trim_matches(|c: char| !c.is_ascii_alphanumeric())
        .trim();
    if matches!(
        subj_stripped,
        "unsubscribe" | "opt out" | "opt-out" | "optout" | "stop" | "do not contact"
    ) {
        return Some("subject:opt_out");
    }

    // Unambiguous opt-out phrases in fresh reply text (word-boundary matched).
    for (phrase, reason, allow_negation_guard) in [
        ("unsubscribe", "phrase:unsubscribe", true),
        ("opt out", "phrase:opt_out", true),
        ("opt-out", "phrase:opt_out", true),
        ("optout", "phrase:opt_out", true),
        ("do not contact", "phrase:do_not_contact", false),
        ("don't contact", "phrase:do_not_contact", false),
        ("dont contact", "phrase:do_not_contact", false),
        ("do not email", "phrase:do_not_email", false),
        ("don't email", "phrase:do_not_email", false),
        ("dont email", "phrase:do_not_email", false),
        ("do not message", "phrase:do_not_message", false),
        ("don't message", "phrase:do_not_message", false),
        ("dont message", "phrase:do_not_message", false),
        ("do not text", "phrase:do_not_text", false),
        ("don't text", "phrase:do_not_text", false),
        ("dont text", "phrase:do_not_text", false),
        ("stop emailing", "phrase:stop_emailing", false),
        ("stop messaging", "phrase:stop_messaging", false),
        ("stop texting", "phrase:stop_texting", false),
        ("stop contacting", "phrase:stop_contacting", false),
        ("stop reaching out", "phrase:stop_reaching_out", false),
        ("remove me from your list", "phrase:remove_from_list", false),
        ("remove me from this list", "phrase:remove_from_list", false),
        ("remove me from the list", "phrase:remove_from_list", false),
        (
            "remove me from your mailing list",
            "phrase:remove_from_list",
            false,
        ),
        ("take me off your list", "phrase:remove_from_list", false),
        ("take me off this list", "phrase:remove_from_list", false),
        ("take me off the list", "phrase:remove_from_list", false),
        (
            "take me off your mailing list",
            "phrase:remove_from_list",
            false,
        ),
        ("remove my email", "phrase:remove_my_address", false),
        ("remove my number", "phrase:remove_my_address", false),
        ("no further emails", "phrase:no_further_messages", false),
        ("no further messages", "phrase:no_further_messages", false),
        ("no more emails", "phrase:no_further_messages", false),
        ("no more messages", "phrase:no_further_messages", false),
        ("please remove me", "phrase:remove_me", false),
    ] {
        if contains_phrase_with_boundaries(&collapsed, phrase, allow_negation_guard) {
            return Some(reason);
        }
    }

    None
}

fn normalize_punctuation(ch: char) -> char {
    match ch {
        '\u{2018}' | '\u{2019}' | '\u{201B}' | '\u{02BC}' | '\u{2032}' | '\u{FF07}' | '`' => '\'',
        '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2212}' => '-',
        _ => ch,
    }
}

fn collapse_ws_lower(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_ws = true;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            let norm = normalize_punctuation(ch);
            for lower in norm.to_lowercase() {
                out.push(lower);
            }
            prev_ws = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn contains_phrase_with_boundaries(text: &str, phrase: &str, guard_negation: bool) -> bool {
    let mut search_from = 0;
    while let Some(rel) = text[search_from..].find(phrase) {
        let start = search_from + rel;
        let end = start + phrase.len();
        let before_ok = text[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric());
        let after_ok = text[end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric());
        if before_ok && after_ok {
            if guard_negation {
                let prefix = text[..start].trim_end();
                let negated = prefix.ends_with("don't")
                    || prefix.ends_with("dont")
                    || prefix.ends_with("do not")
                    || prefix.ends_with("not to")
                    || prefix.ends_with("not");
                if !negated {
                    return true;
                }
            } else {
                return true;
            }
        }
        search_from = end;
    }
    false
}

#[derive(Debug)]
struct ResolvedAccount {
    workspace_id: Uuid,
    sender_id: Uuid,
    channel: String,
    address: String,
    disconnected_at: Option<DateTime<Utc>>,
    account_scope_id: Option<String>,
}

async fn permitted_correspondent(
    t: &mut PgConnection,
    a: &ResolvedAccount,
    ev: &mut NormalizedEvent,
) -> Result<bool> {
    if ev.explicit_is_sender == Some(true) && ev.kind != ParsedKind::Bounce {
        return Ok(false);
    }
    let peers = match ev.kind {
        ParsedKind::Message => &ev.sender_candidates,
        ParsedKind::Bounce => &ev.recipient_candidates,
        ParsedKind::Ignored => return Ok(false),
    };
    if peers
        .iter()
        .any(|peer| crate::live::test_correspondent(a.workspace_id, a.sender_id, &a.channel, peer))
    {
        return Ok(true);
    }
    // Late replies and opt-outs remain valid even after disabling a route or sender.
    // An unaddressed bounce is useful only when tied to a specific prior send.
    if ev.kind == ParsedKind::Bounce && peers.is_empty() {
        let recipient: Option<String> = sqlx::query_scalar(
            "SELECT recipient FROM unipile_deliveries WHERE workspace_id=$1 AND sender_id=$2
             AND provider_account_id=$3 AND channel=$4 AND status IN ('sent','uncertain','in_flight')
             AND (provider_message_id=$5 OR provider_immutable_id=$5) LIMIT 1")
        .bind(a.workspace_id).bind(a.sender_id).bind(&ev.provider_account_id).bind(&a.channel)
        .bind(&ev.original_email_id).fetch_optional(t).await?;
        ev.body.clear();
        ev.subject.clear();
        ev.raw_payload = json!({});
        ev.bounce_meta = None;
        if let Some(recipient) = recipient {
            ev.recipient_candidates.push(recipient);
            return Ok(true);
        }
        return Ok(false);
    }
    let candidates: Vec<String> = peers
        .iter()
        .map(|s| {
            if a.channel == "email" {
                s.trim().to_ascii_lowercase()
            } else {
                s.clone()
            }
        })
        .collect();
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM unipile_deliveries WHERE workspace_id=$1 AND sender_id=$2
         AND provider_account_id=$3 AND channel=$4 AND status IN ('sent','uncertain','in_flight')
         AND ((CASE WHEN channel='email' THEN lower(recipient) ELSE recipient END)=ANY($5)
               OR recipient_provider_id=ANY($5)))",
    )
    .bind(a.workspace_id)
    .bind(a.sender_id)
    .bind(&ev.provider_account_id)
    .bind(&a.channel)
    .bind(candidates)
    .fetch_one(t)
    .await?)
}

enum AccountLookup {
    TableUnavailable,
    NotFound,
    Found(ResolvedAccount),
}

/// Deferred runtime lookup against migration 0007's `unipile_accounts` table.
/// Never trusts payload-supplied workspace fields.
async fn resolve_account(t: &mut PgConnection, provider_account_id: &str) -> Result<AccountLookup> {
    let exists: bool =
        sqlx::query_scalar("SELECT to_regclass('public.unipile_accounts') IS NOT NULL")
            .fetch_one(&mut *t)
            .await?;
    if !exists {
        return Ok(AccountLookup::TableUnavailable);
    }
    let row = sqlx::query(
        "SELECT u.workspace_id, u.sender_id, s.channel, s.address, u.disconnected_at, \
                nullif(btrim(u.capabilities->>'account_scope_id'), '') AS account_scope_id \
         FROM unipile_accounts u \
         JOIN sender_accounts s ON s.workspace_id = u.workspace_id AND s.id = u.sender_id \
         WHERE u.provider_account_id = $1",
    )
    .bind(provider_account_id)
    .fetch_optional(&mut *t)
    .await?;
    Ok(match row {
        Some(r) => AccountLookup::Found(ResolvedAccount {
            workspace_id: r.get("workspace_id"),
            sender_id: r.get("sender_id"),
            channel: r.get("channel"),
            address: r.get("address"),
            disconnected_at: r.get("disconnected_at"),
            account_scope_id: r.get("account_scope_id"),
        }),
        None => AccountLookup::NotFound,
    })
}

async fn ensure_inbound_actor(t: &mut PgConnection, workspace_id: Uuid) -> Result<Uuid> {
    for name in [SYSTEM_ACTOR_NAME, FALLBACK_SYSTEM_ACTOR_NAME] {
        if let Some(id) = sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM actors WHERE workspace_id = $1 AND name = $2 AND human AND NOT enabled",
        )
        .bind(workspace_id)
        .bind(name)
        .fetch_optional(&mut *t)
        .await?
        {
            return Ok(id);
        }
        let key_hash = Sha256::digest(
            format!("inbound-disabled:{}:{}", workspace_id, Uuid::new_v4()).as_bytes(),
        )
        .to_vec();
        if let Some(id) = sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO actors(workspace_id, name, key_hash, human, enabled, can_write, can_publish, send_mode) \
             VALUES($1, $2, $3, true, false, false, false, 'deny') \
             ON CONFLICT (workspace_id, name) DO NOTHING RETURNING id",
        )
        .bind(workspace_id)
        .bind(name)
        .bind(key_hash)
        .fetch_optional(&mut *t)
        .await?
        {
            return Ok(id);
        }
    }
    // Ultimate fallback if both reserved names were somehow taken by enabled actors.
    let name = format!(
        "Unipile inbound {}",
        &Uuid::new_v4().simple().to_string()[..8]
    );
    let key_hash =
        Sha256::digest(format!("inbound-disabled:{}:{}", workspace_id, Uuid::new_v4()).as_bytes())
            .to_vec();
    let id = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO actors(workspace_id, name, key_hash, human, enabled, can_write, can_publish, send_mode) \
         VALUES($1, $2, $3, true, false, false, false, 'deny') RETURNING id",
    )
    .bind(workspace_id)
    .bind(name)
    .bind(key_hash)
    .fetch_one(&mut *t)
    .await?;
    Ok(id)
}

#[derive(Debug, PartialEq, Eq)]
enum ContactMatch {
    Matched(Uuid),
    Unmatched,
    Ambiguous,
}

fn expand_channel_candidates(
    channel: &str,
    raw_candidates: &[String],
) -> (Vec<String>, Vec<String>) {
    let mut exact = BTreeSet::new();
    let mut digits = BTreeSet::new();

    for raw in raw_candidates {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        match channel {
            "email" => {
                if let Some(addr) = normalize_email_candidate(trimmed) {
                    exact.insert(addr);
                }
            }
            "whatsapp" | "sms" => {
                let lower = trimmed.to_ascii_lowercase();
                exact.insert(lower.clone());
                let stripped = lower
                    .strip_suffix("@s.whatsapp.net")
                    .or_else(|| lower.strip_suffix("@c.us"))
                    .unwrap_or(&lower);
                if !stripped.is_empty() {
                    exact.insert(stripped.to_owned());
                    let only_digits: String =
                        stripped.chars().filter(char::is_ascii_digit).collect();
                    if only_digits.len() >= 7 {
                        exact.insert(only_digits.clone());
                        exact.insert(format!("+{only_digits}"));
                        digits.insert(only_digits);
                    }
                }
            }
            "linkedin" => {
                let lower = trimmed.trim_end_matches('/').to_ascii_lowercase();
                exact.insert(lower.clone());
                if let Some(after_in) = lower.split("/in/").nth(1) {
                    let slug = after_in.split(['/', '?', '#']).next().unwrap_or("");
                    if !slug.is_empty() {
                        exact.insert(slug.to_owned());
                    }
                }
            }
            _ => {
                exact.insert(trimmed.to_ascii_lowercase());
            }
        }
    }

    (exact.into_iter().collect(), digits.into_iter().collect())
}

async fn resolve_contact(
    t: &mut PgConnection,
    workspace_id: Uuid,
    acc: &ResolvedAccount,
    provider_account_id: &str,
    provider_thread_id: &str,
    original_email_id: Option<&str>,
    candidates: &[String],
) -> Result<ContactMatch> {
    let (exact, digits) = expand_channel_candidates(&acc.channel, candidates);

    // 1. Authoritative contact / contact_addresses lookup within this workspace.
    // Combine exact and channel-normalized matching in one query so ambiguous contacts
    // with differently formatted representations of the same endpoint fail closed.
    if !exact.is_empty() || !digits.is_empty() {
        let ids: Vec<Uuid> = if acc.channel == "email" {
            sqlx::query_scalar(
                "SELECT id FROM contacts WHERE workspace_id = $1 AND email = ANY($2)",
            )
            .bind(workspace_id)
            .bind(&exact)
            .fetch_all(&mut *t)
            .await?
        } else {
            sqlx::query_scalar(
                "SELECT DISTINCT contact_id FROM contact_addresses \
                 WHERE workspace_id = $1 AND channel = $2 \
                   AND ( \
                       lower(trim(trailing '/' from trim(address))) = ANY($3) \
                       OR (cardinality($4::text[]) > 0 AND $2 IN ('whatsapp', 'sms') \
                           AND regexp_replace(address, '[^0-9]', '', 'g') = ANY($4)) \
                       OR ($2 = 'linkedin' AND strpos(lower(address), '/in/') > 0 \
                           AND split_part(split_part(split_part(lower(address), '/in/', 2), '/', 1), '?', 1) = ANY($3)) \
                   )",
            )
            .bind(workspace_id)
            .bind(&acc.channel)
            .bind(&exact)
            .bind(&digits)
            .fetch_all(&mut *t)
            .await?
        };
        match ids.as_slice() {
            [only] => return Ok(ContactMatch::Matched(*only)),
            [_, ..] => return Ok(ContactMatch::Ambiguous),
            [] => {}
        }
    }

    // 2. Fallback: correlate via trusted integration `unipile_deliveries` scoped strictly to
    // (workspace_id, sender_id, provider_account_id, channel). Deferred at runtime via to_regclass
    // so standalone tests without migration 0007 continue working.
    match resolve_contact_via_unipile_deliveries(
        t,
        workspace_id,
        acc,
        provider_account_id,
        provider_thread_id,
        original_email_id,
        &exact,
    )
    .await?
    {
        ContactMatch::Matched(cid) => return Ok(ContactMatch::Matched(cid)),
        ContactMatch::Ambiguous => return Ok(ContactMatch::Ambiguous),
        ContactMatch::Unmatched => {}
    }

    // 3. Fallback: correlate via prior outbound `actions` in this workspace for this sender & channel.
    if !exact.is_empty() {
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT DISTINCT contact_id FROM actions \
             WHERE workspace_id = $1 AND sender_id = $2 AND channel = $3 \
               AND lower(trim(recipient)) = ANY($4)",
        )
        .bind(workspace_id)
        .bind(acc.sender_id)
        .bind(&acc.channel)
        .bind(&exact)
        .fetch_all(&mut *t)
        .await?;
        match ids.as_slice() {
            [only] => return Ok(ContactMatch::Matched(*only)),
            [_, ..] => return Ok(ContactMatch::Ambiguous),
            [] => {}
        }
    }

    // 4. Fallback: existing associated thread on the same workspace, sender, account & channel.
    // Scoping by sender_id ensures an account reconnected to a different sender cannot inherit
    // a prior conversation's contact association.
    if let Some(existing_contact) = sqlx::query_scalar::<_, Uuid>(
        "SELECT contact_id FROM inbound_threads \
         WHERE workspace_id = $1 AND sender_id = $2 AND provider = 'unipile' \
           AND provider_account_id = $3 AND channel = $4 AND provider_thread_id = $5 \
           AND contact_id IS NOT NULL",
    )
    .bind(workspace_id)
    .bind(acc.sender_id)
    .bind(provider_account_id)
    .bind(&acc.channel)
    .bind(provider_thread_id)
    .fetch_optional(&mut *t)
    .await?
    {
        return Ok(ContactMatch::Matched(existing_contact));
    }

    Ok(ContactMatch::Unmatched)
}

/// Deferred runtime correlation against migration 0007's `unipile_deliveries` table.
/// Maps opaque provider IDs (such as LinkedIn `attendee_provider_id`) or `provider_chat_id`
/// back to a Comet contact saved by profile URL or linked via `action_id`, strictly scoped to
/// the resolved `(workspace_id, sender_id, provider_account_id, channel)`.
async fn resolve_contact_via_unipile_deliveries(
    t: &mut PgConnection,
    workspace_id: Uuid,
    acc: &ResolvedAccount,
    provider_account_id: &str,
    provider_thread_id: &str,
    original_email_id: Option<&str>,
    exact_candidates: &[String],
) -> Result<ContactMatch> {
    let exists: bool =
        sqlx::query_scalar("SELECT to_regclass('public.unipile_deliveries') IS NOT NULL")
            .fetch_one(&mut *t)
            .await?;
    if !exists {
        return Ok(ContactMatch::Unmatched);
    }

    let contact_join_sql = "\
        LEFT JOIN actions a \
          ON a.workspace_id = d.workspace_id AND a.id = d.action_id \
        LEFT JOIN contact_addresses ca \
          ON ca.workspace_id = d.workspace_id \
         AND ca.channel = d.channel \
         AND d.channel <> 'email' \
         AND ( \
             lower(trim(trailing '/' from trim(ca.address))) = lower(trim(trailing '/' from trim(d.recipient))) \
             OR ( \
                 d.channel = 'linkedin' \
                 AND strpos(lower(ca.address), '/in/') > 0 \
                 AND strpos(lower(d.recipient), '/in/') > 0 \
                 AND split_part(split_part(split_part(lower(ca.address), '/in/', 2), '/', 1), '?', 1) \
                   = split_part(split_part(split_part(lower(d.recipient), '/in/', 2), '/', 1), '?', 1) \
             ) \
             OR ( \
                 d.channel = 'linkedin' \
                 AND strpos(lower(ca.address), '/in/') > 0 \
                 AND split_part(split_part(split_part(lower(ca.address), '/in/', 2), '/', 1), '?', 1) \
                   = lower(trim(trailing '/' from trim(d.recipient))) \
             ) \
             OR ( \
                 d.channel = 'linkedin' \
                 AND strpos(lower(d.recipient), '/in/') > 0 \
                 AND lower(trim(trailing '/' from trim(ca.address))) \
                   = split_part(split_part(split_part(lower(d.recipient), '/in/', 2), '/', 1), '?', 1) \
             ) \
         ) \
        LEFT JOIN contacts c \
          ON c.workspace_id = d.workspace_id \
         AND d.channel = 'email' \
         AND c.email = lower(trim(d.recipient)) \
        CROSS JOIN LATERAL (SELECT coalesce(a.contact_id, ca.contact_id, c.id) AS contact_id) matched";

    // A. Match by trusted `recipient_provider_id` (e.g., LinkedIn URN -> saved profile URL).
    if !exact_candidates.is_empty() {
        let sql = format!(
            "SELECT DISTINCT matched.contact_id \
             FROM unipile_deliveries d \
             {contact_join_sql} \
             WHERE d.workspace_id = $1 \
               AND d.sender_id = $2 \
               AND d.provider_account_id = $3 \
               AND d.channel = $4 \
               AND d.status IN ('sent', 'uncertain', 'in_flight') \
               AND d.recipient_provider_id IS NOT NULL \
               AND lower(trim(d.recipient_provider_id)) = ANY($5) \
               AND matched.contact_id IS NOT NULL"
        );
        let ids: Vec<Uuid> = sqlx::query_scalar(AssertSqlSafe(sql))
            .bind(workspace_id)
            .bind(acc.sender_id)
            .bind(provider_account_id)
            .bind(&acc.channel)
            .bind(exact_candidates)
            .fetch_all(&mut *t)
            .await?;
        match ids.as_slice() {
            [only] => return Ok(ContactMatch::Matched(*only)),
            [_, ..] => return Ok(ContactMatch::Ambiguous),
            [] => {}
        }
    }

    // B. Fallback: match by trusted `provider_chat_id` on messaging deliveries for the same account & sender.
    if acc.channel != "email" && !provider_thread_id.is_empty() {
        let sql = format!(
            "SELECT DISTINCT matched.contact_id \
             FROM unipile_deliveries d \
             {contact_join_sql} \
             WHERE d.workspace_id = $1 \
               AND d.sender_id = $2 \
               AND d.provider_account_id = $3 \
               AND d.channel = $4 \
               AND d.status IN ('sent', 'uncertain', 'in_flight') \
               AND d.provider_chat_id IS NOT NULL \
               AND d.provider_chat_id = $5 \
               AND matched.contact_id IS NOT NULL"
        );
        let ids: Vec<Uuid> = sqlx::query_scalar(AssertSqlSafe(sql))
            .bind(workspace_id)
            .bind(acc.sender_id)
            .bind(provider_account_id)
            .bind(&acc.channel)
            .bind(provider_thread_id)
            .fetch_all(&mut *t)
            .await?;
        match ids.as_slice() {
            [only] => return Ok(ContactMatch::Matched(*only)),
            [_, ..] => return Ok(ContactMatch::Ambiguous),
            [] => {}
        }
    }

    // C. Fallback: match email bounces (such as v2 `email.new.bounce` omitting `addresses`)
    // against trusted `provider_message_id` on outbound email deliveries for the same account & sender.
    if acc.channel == "email"
        && let Some(orig_id) = original_email_id
        && !orig_id.is_empty()
    {
        let sql = format!(
            "SELECT DISTINCT matched.contact_id \
             FROM unipile_deliveries d \
             {contact_join_sql} \
             WHERE d.workspace_id = $1 \
               AND d.sender_id = $2 \
               AND d.provider_account_id = $3 \
               AND d.channel = 'email' \
               AND d.status IN ('sent', 'uncertain', 'in_flight') \
               AND d.provider_message_id IS NOT NULL \
               AND d.provider_message_id = $4 \
               AND matched.contact_id IS NOT NULL"
        );
        let ids: Vec<Uuid> = sqlx::query_scalar(AssertSqlSafe(sql))
            .bind(workspace_id)
            .bind(acc.sender_id)
            .bind(provider_account_id)
            .bind(orig_id)
            .fetch_all(&mut *t)
            .await?;
        match ids.as_slice() {
            [only] => return Ok(ContactMatch::Matched(*only)),
            [_, ..] => return Ok(ContactMatch::Ambiguous),
            [] => {}
        }
    }

    Ok(ContactMatch::Unmatched)
}

fn endpoints_match(channel: &str, own_address: &str, candidates: &[String]) -> bool {
    let own = own_address.trim();
    if own.is_empty() || candidates.is_empty() {
        return false;
    }
    let (own_exact, own_digits) = expand_channel_candidates(channel, &[own.to_owned()]);
    let (cand_exact, cand_digits) = expand_channel_candidates(channel, candidates);
    own_exact.iter().any(|x| cand_exact.contains(x))
        || (!own_digits.is_empty() && own_digits.iter().any(|d| cand_digits.contains(d)))
}

fn is_outbound_folder(folder: &str) -> bool {
    let s = folder.trim();
    matches!(
        s,
        "sent"
            | "sent items"
            | "sent mail"
            | "sent messages"
            | "sentobjects"
            | "drafts"
            | "draft"
            | "outbox"
    ) || s.ends_with("/sent")
        || s.ends_with("/sent mail")
        || s.ends_with("/sent items")
        || s.ends_with("/sent messages")
        || s.ends_with("/drafts")
        || s.ends_with("/draft")
        || s.ends_with("/outbox")
}

fn is_trash_or_spam_folder(folder: &str) -> bool {
    let s = folder.trim();
    matches!(
        s,
        "trash" | "deleted" | "deleted items" | "bin" | "spam" | "junk" | "junk email"
    ) || s.ends_with("/trash")
        || s.ends_with("/deleted items")
        || s.ends_with("/bin")
        || s.ends_with("/spam")
        || s.ends_with("/junk")
        || s.ends_with("/junk email")
}

fn has_outbound_folder(folders: &[String]) -> bool {
    folders.iter().any(|f| is_outbound_folder(f))
}

fn has_inbox_folder(folders: &[String]) -> bool {
    folders.iter().any(|f| {
        let s = f.trim();
        s == "inbox" || s.ends_with("/inbox")
    })
}

/// Classify message direction strictly and fail closed (`Direction::Unknown`) when a payload
/// cannot prove it originated from an external recipient rather than the connected account.
fn classify_direction(ev: &NormalizedEvent, acc: &ResolvedAccount) -> Direction {
    if ev.kind == ParsedKind::Bounce {
        return Direction::Inbound;
    }
    if ev.kind == ParsedKind::Ignored {
        return if matches!(ev.raw_event_type.as_str(), "mail_sent" | "email.sent") {
            Direction::Outbound
        } else {
            Direction::Unknown
        };
    }

    // 1. Positive outbound echo signals take precedence on both channels.
    if ev.explicit_is_sender == Some(true) {
        return Direction::Outbound;
    }
    if ev
        .account_user_id
        .as_deref()
        .is_some_and(|uid| endpoints_match(&acc.channel, uid, &ev.sender_candidates))
    {
        return Direction::Outbound;
    }
    if endpoints_match(&acc.channel, &acc.address, &ev.sender_candidates) {
        return Direction::Outbound;
    }
    if acc.channel == "email" {
        if ev
            .email_role
            .as_deref()
            .is_some_and(|r| matches!(r, "sent" | "drafts" | "draft" | "outbox"))
        {
            return Direction::Outbound;
        }
        if ev
            .v2_upsert_folder
            .as_deref()
            .is_some_and(is_outbound_folder)
        {
            return Direction::Outbound;
        }
        if has_outbound_folder(&ev.email_folders) && !has_inbox_folder(&ev.email_folders) {
            return Direction::Outbound;
        }
    }

    // 2. Positive inbound proof; fail closed as Unknown if direction cannot be established.
    if acc.channel == "email" {
        if ev.explicit_is_sender == Some(false) {
            return Direction::Inbound;
        }
        if ev.sender_candidates.is_empty() {
            return Direction::Unknown;
        }
        let inbox_signal = ev.email_role.as_deref() == Some("inbox")
            || has_inbox_folder(&ev.email_folders)
            || endpoints_match("email", &acc.address, &ev.all_recipient_candidates);
        if ev.raw_event_type == "mail_received" {
            // Unipile v1 separates mail_received from mail_sent; accept when role is inbox or
            // omitted (or another inbox/recipient signal confirms it), otherwise fail closed.
            if ev.email_role.is_none() || inbox_signal {
                Direction::Inbound
            } else {
                Direction::Unknown
            }
        } else if inbox_signal {
            // Unipile v2 email.new covers both sent and received mail, so require a positive
            // inbound signal (is_sender=false, inbox role/folder, or our sender as recipient).
            Direction::Inbound
        } else {
            Direction::Unknown
        }
    } else {
        // Unipile message_received / message.new includes messages sent by the connected account.
        // Require either explicit `is_sender: false` or Unipile's `account_info.user_id` compared
        // against a present sender identity (already confirmed unequal above).
        if ev.explicit_is_sender == Some(false)
            || (ev.account_user_id.is_some() && !ev.sender_candidates.is_empty())
        {
            Direction::Inbound
        } else {
            Direction::Unknown
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn find_related_action(
    t: &mut PgConnection,
    workspace_id: Uuid,
    contact_id: Uuid,
    sender_id: Uuid,
    provider_account_id: &str,
    channel: &str,
    provider_thread_id: &str,
    original_email_id: Option<&str>,
    sender_candidates: &[String],
) -> Result<Option<Uuid>> {
    // Prefer an exact correlated action from integration's `unipile_deliveries` when available.
    let has_deliveries: bool =
        sqlx::query_scalar("SELECT to_regclass('public.unipile_deliveries') IS NOT NULL")
            .fetch_one(&mut *t)
            .await?;
    if has_deliveries {
        let (exact, _) = expand_channel_candidates(channel, sender_candidates);
        if let Some(action_id) = sqlx::query_scalar::<_, Uuid>(
            "SELECT d.action_id \
             FROM unipile_deliveries d \
             JOIN actions a ON a.workspace_id = d.workspace_id AND a.id = d.action_id \
             WHERE d.workspace_id = $1 \
               AND d.sender_id = $2 \
               AND d.provider_account_id = $3 \
               AND d.channel = $4 \
               AND a.contact_id = $5 \
               AND a.status <> 'cancelled' \
               AND d.action_id IS NOT NULL \
               AND d.status IN ('sent', 'uncertain', 'in_flight') \
               AND ( \
                   (d.provider_chat_id IS NOT NULL AND d.provider_chat_id = $6) \
                   OR (d.recipient_provider_id IS NOT NULL AND lower(trim(d.recipient_provider_id)) = ANY($7)) \
                   OR ($8::text IS NOT NULL AND d.provider_message_id IS NOT NULL AND d.provider_message_id = $8) \
               ) \
             ORDER BY d.updated_at DESC, d.id DESC LIMIT 1",
        )
        .bind(workspace_id)
        .bind(sender_id)
        .bind(provider_account_id)
        .bind(channel)
        .bind(contact_id)
        .bind(provider_thread_id)
        .bind(&exact)
        .bind(original_email_id)
        .fetch_optional(&mut *t)
        .await?
        {
            return Ok(Some(action_id));
        }
    }

    let row = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM actions \
         WHERE workspace_id = $1 AND contact_id = $2 AND channel = $3 AND status <> 'cancelled' \
           AND (sender_id = $4 OR sender_id IS NULL) \
         ORDER BY (sender_id = $4) DESC, created_at DESC, id DESC LIMIT 1",
    )
    .bind(workspace_id)
    .bind(contact_id)
    .bind(channel)
    .bind(sender_id)
    .fetch_optional(t)
    .await?;
    Ok(row)
}

#[derive(Debug)]
struct ExistingInboundRow {
    id: Uuid,
    workspace_id: Option<Uuid>,
    sender_id: Option<Uuid>,
    association_status: String,
}

fn is_terminal_association_status(status: &str) -> bool {
    matches!(status, "matched" | "ignored_outbound" | "ignored_event")
}

async fn find_existing_dedup_row(
    t: &mut PgConnection,
    dedup_key: &str,
) -> Result<Option<ExistingInboundRow>> {
    let row = sqlx::query(
        "SELECT id, workspace_id, sender_id, association_status \
         FROM inbound_events \
         WHERE provider = 'unipile' AND dedup_key = $1",
    )
    .bind(dedup_key)
    .fetch_optional(t)
    .await?;
    Ok(row.map(|r| ExistingInboundRow {
        id: r.get("id"),
        workspace_id: r.get("workspace_id"),
        sender_id: r.get("sender_id"),
        association_status: r.get("association_status"),
    }))
}

#[allow(clippy::too_many_arguments)]
async fn is_message_already_matched(
    t: &mut PgConnection,
    workspace_id: Uuid,
    sender_id: Uuid,
    provider_account_id: &str,
    channel: &str,
    event_kind: &str,
    provider_message_id: Option<&str>,
) -> Result<bool> {
    let Some(pmid) = provider_message_id else {
        return Ok(false);
    };
    if event_kind == "ignored" {
        return Ok(false);
    }
    let bucket = if event_kind == "bounce" {
        "bounce"
    } else {
        "message"
    };
    sqlx::query_scalar(
        "SELECT EXISTS( \
            SELECT 1 FROM inbound_events \
            WHERE workspace_id = $1 \
              AND sender_id = $2 \
              AND provider = 'unipile' \
              AND provider_account_id = $3 \
              AND channel = $4 \
              AND (CASE WHEN event_kind = 'bounce' THEN 'bounce' ELSE 'message' END) = $5 \
              AND provider_message_id = $6 \
              AND association_status = 'matched' \
        )",
    )
    .bind(workspace_id)
    .bind(sender_id)
    .bind(provider_account_id)
    .bind(channel)
    .bind(bucket)
    .bind(pmid)
    .fetch_one(t)
    .await
    .map_err(Into::into)
}

#[allow(clippy::too_many_arguments)]
async fn upsert_or_promote_inbound_event(
    t: &mut PgConnection,
    existing: Option<&ExistingInboundRow>,
    ev: &NormalizedEvent,
    workspace_id: Uuid,
    sender_id: Uuid,
    channel: &str,
    event_kind: &str,
    provider_thread_id: Option<&str>,
    contact_id: Option<Uuid>,
    opt_out: bool,
    opt_out_reason: Option<&str>,
    association_status: &str,
) -> Result<Option<Uuid>> {
    if let Some(prev) = existing {
        if is_terminal_association_status(&prev.association_status) {
            return Ok(None);
        }
        if !is_terminal_association_status(association_status)
            && prev.workspace_id == Some(workspace_id)
            && prev.sender_id == Some(sender_id)
            && prev.association_status == association_status
        {
            // Retry of an event still in the exact same unresolved state: avoid duplicate
            // unmatched event spam while keeping it reprocessable once mappings are added.
            return Ok(None);
        }
        if association_status == "matched"
            && is_message_already_matched(
                t,
                workspace_id,
                sender_id,
                &ev.provider_account_id,
                channel,
                event_kind,
                ev.provider_message_id.as_deref(),
            )
            .await?
        {
            // Terminalize this unresolved duplicate row so reconciliation never re-reads
            // or starves newer events behind an already-processed message.
            sqlx::query(
                "UPDATE inbound_events \
                 SET workspace_id = $2, \
                     sender_id = $3, \
                     channel = $4, \
                     event_kind = 'ignored', \
                     contact_id = $5, \
                     opt_out = false, \
                     opt_out_reason = NULL, \
                     association_status = 'ignored_event', \
                     received_at = now() \
                 WHERE id = $1",
            )
            .bind(prev.id)
            .bind(workspace_id)
            .bind(sender_id)
            .bind(channel)
            .bind(contact_id)
            .execute(t)
            .await?;
            return Ok(None);
        }
        sqlx::query(
            "UPDATE inbound_events \
             SET provider_event_id = $2, \
                 channel = $3, \
                 event_kind = $4, \
                 provider_message_id = $5, \
                 provider_thread_id = $6, \
                 workspace_id = $7, \
                 sender_id = $8, \
                 contact_id = $9, \
                 thread_id = NULL, \
                 related_action_id = NULL, \
                 sender_identifier = $10, \
                 subject = $11, \
                 body = $12, \
                 occurred_at = $13, \
                 received_at = now(), \
                 out_of_order = false, \
                 opt_out = $14, \
                 opt_out_reason = $15, \
                 association_status = $16, \
                 crm_event_id = NULL, \
                 raw_payload = $17 \
             WHERE id = $1",
        )
        .bind(prev.id)
        .bind(&ev.provider_event_id)
        .bind(channel)
        .bind(event_kind)
        .bind(&ev.provider_message_id)
        .bind(provider_thread_id)
        .bind(workspace_id)
        .bind(sender_id)
        .bind(contact_id)
        .bind(&ev.sender_display)
        .bind(&ev.subject)
        .bind(&ev.body)
        .bind(ev.occurred_at)
        .bind(opt_out)
        .bind(opt_out_reason)
        .bind(association_status)
        .bind(&ev.raw_payload)
        .execute(t)
        .await?;
        return Ok(Some(prev.id));
    }

    sqlx::query_scalar(
        "INSERT INTO inbound_events(provider, dedup_key, provider_event_id, provider_account_id, channel, event_kind, \
         provider_message_id, provider_thread_id, workspace_id, sender_id, contact_id, sender_identifier, subject, body, \
         occurred_at, opt_out, opt_out_reason, association_status, raw_payload) \
         VALUES('unipile', $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18) \
         ON CONFLICT DO NOTHING RETURNING id",
    )
    .bind(&ev.dedup_key)
    .bind(&ev.provider_event_id)
    .bind(&ev.provider_account_id)
    .bind(channel)
    .bind(event_kind)
    .bind(&ev.provider_message_id)
    .bind(provider_thread_id)
    .bind(workspace_id)
    .bind(sender_id)
    .bind(contact_id)
    .bind(&ev.sender_display)
    .bind(&ev.subject)
    .bind(&ev.body)
    .bind(ev.occurred_at)
    .bind(opt_out)
    .bind(opt_out_reason)
    .bind(association_status)
    .bind(&ev.raw_payload)
    .fetch_optional(t)
    .await
    .map_err(Into::into)
}

async fn process_event(db: &PgPool, mut ev: NormalizedEvent) -> Result<IngestOutcome> {
    let mut tx = db.begin().await?;
    let t = &mut *tx;

    let initial_account = resolve_account(t, &ev.provider_account_id).await?;
    let acc = match initial_account {
        AccountLookup::Found(found) => {
            // Acquire the exact same per-workspace commit fence as `crm::run` so event IDs
            // and dispatch guard updates serialize cleanly with MCP/API writers.
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::uuid::text, 17))")
                .bind(found.workspace_id)
                .execute(&mut *t)
                .await?;
            // Re-verify account mapping under the workspace lock.
            match resolve_account(t, &ev.provider_account_id).await? {
                AccountLookup::Found(locked) => locked,
                AccountLookup::NotFound | AccountLookup::TableUnavailable => {
                    return record_unmatched_account(tx, ev).await;
                }
            }
        }
        AccountLookup::NotFound | AccountLookup::TableUnavailable => {
            return record_unmatched_account(tx, ev).await;
        }
    };

    // Always lock dedup_key (seed 19) AFTER workspace lock (seed 17) to serialize replay promotion
    // cleanly against concurrent unmatched_account writes with no deadlock cycle.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 19))")
        .bind(&ev.dedup_key)
        .execute(&mut *t)
        .await?;

    let w = acc.workspace_id;
    let existing = find_existing_dedup_row(t, &ev.dedup_key).await?;
    if existing
        .as_ref()
        .is_some_and(|row| is_terminal_association_status(&row.association_status))
    {
        tx.commit().await?;
        return Ok(IngestOutcome::Duplicate);
    }

    // Fail closed if a V2 webhook reports an account_scope_id that disagrees with the bound account.
    if let (Some(expected_scope), Some(reported_scope)) = (
        acc.account_scope_id.as_deref(),
        ev.account_scope_id.as_deref(),
    ) && expected_scope != reported_scope
    {
        if existing.is_some() {
            sqlx::query(
                "UPDATE inbound_events SET raw_payload='{}',subject='',body='',sender_identifier='', \
                 opt_out_reason=NULL,opt_out=false,event_kind='ignored',association_status='ignored_event' \
                 WHERE provider='unipile' AND dedup_key=$1 AND association_status='unmatched_account'",
            )
            .bind(&ev.dedup_key)
            .execute(&mut *t)
            .await?;
        }
        tx.commit().await?;
        return Ok(IngestOutcome::Ignored);
    }

    // Apply the same mailbox privacy filter to direct ingestion and both replay paths.
    if crate::live::v2() && !permitted_correspondent(t, &acc, &mut ev).await? {
        if existing.is_some() {
            sqlx::query("UPDATE inbound_events SET raw_payload='{}',subject='',body='',sender_identifier='',
                         opt_out_reason=NULL,opt_out=false,event_kind='ignored',association_status='ignored_event'
                         WHERE provider='unipile' AND dedup_key=$1 AND association_status='unmatched_account'")
                .bind(&ev.dedup_key).execute(&mut *t).await?;
        }
        tx.commit().await?;
        return Ok(IngestOutcome::Ignored);
    }

    // Verify channel consistency if payload declared a channel.
    if let Some(declared) = ev.declared_channel.as_deref()
        && declared != acc.channel
    {
        let Some(inbound_id) = upsert_or_promote_inbound_event(
            t,
            existing.as_ref(),
            &ev,
            w,
            acc.sender_id,
            declared,
            "ignored",
            ev.provider_thread_id.as_deref(),
            None,
            false,
            None,
            "unmatched_channel",
        )
        .await?
        else {
            tx.commit().await?;
            return Ok(IngestOutcome::Duplicate);
        };
        let actor_id = ensure_inbound_actor(t, w).await?;
        let crm_event_id: i64 = sqlx::query_scalar(
            "INSERT INTO events(workspace_id, actor_id, kind, contact_id, detail) VALUES($1, $2, 'inbound.unmatched', NULL, $3) RETURNING id",
        )
        .bind(w)
        .bind(actor_id)
        .bind(json!({
            "inbound_id": inbound_id,
            "source": "unipile",
            "reason": "unmatched_channel",
            "expected_channel": acc.channel,
            "declared_channel": declared,
            "sender_id": acc.sender_id,
            "account_id": ev.provider_account_id,
            "provider_event_id": ev.provider_event_id,
            "provider_message_id": ev.provider_message_id,
            "occurred_at": ev.occurred_at,
        }))
        .fetch_one(&mut *t)
        .await?;
        sqlx::query("UPDATE inbound_events SET crm_event_id = $2 WHERE id = $1")
            .bind(inbound_id)
            .bind(crm_event_id)
            .execute(&mut *t)
            .await?;
        tx.commit().await?;
        return Ok(IngestOutcome::Unmatched);
    }

    let direction = classify_direction(&ev, &acc);

    if ev.kind == ParsedKind::Ignored || direction == Direction::Outbound {
        let status = if direction == Direction::Outbound {
            "ignored_outbound"
        } else {
            "ignored_event"
        };
        let saved = upsert_or_promote_inbound_event(
            t,
            existing.as_ref(),
            &ev,
            w,
            acc.sender_id,
            &acc.channel,
            "ignored",
            ev.provider_thread_id.as_deref(),
            None,
            false,
            None,
            status,
        )
        .await?;
        tx.commit().await?;
        return Ok(if saved.is_some() {
            IngestOutcome::Ignored
        } else {
            IngestOutcome::Duplicate
        });
    }

    // Fail closed when message direction cannot be proven: never stop plans, suppress contacts,
    // or inherit threads on ambiguous direction.
    if direction == Direction::Unknown {
        let Some(inbound_id) = upsert_or_promote_inbound_event(
            t,
            existing.as_ref(),
            &ev,
            w,
            acc.sender_id,
            &acc.channel,
            "ignored",
            ev.provider_thread_id.as_deref(),
            None,
            false,
            None,
            "unknown_direction",
        )
        .await?
        else {
            tx.commit().await?;
            return Ok(IngestOutcome::Duplicate);
        };
        let actor_id = ensure_inbound_actor(t, w).await?;
        let crm_event_id: i64 = sqlx::query_scalar(
            "INSERT INTO events(workspace_id, actor_id, kind, contact_id, detail) VALUES($1, $2, 'inbound.unmatched', NULL, $3) RETURNING id",
        )
        .bind(w)
        .bind(actor_id)
        .bind(json!({
            "inbound_id": inbound_id,
            "source": "unipile",
            "reason": "unknown_direction",
            "channel": acc.channel,
            "sender_id": acc.sender_id,
            "account_id": ev.provider_account_id,
            "provider_thread_id": ev.provider_thread_id,
            "provider_message_id": ev.provider_message_id,
            "provider_event_id": ev.provider_event_id,
            "sender": ev.sender_display,
            "subject": ev.subject,
            "occurred_at": ev.occurred_at,
            "opt_out": ev.opt_out_reason.is_some(),
            "opt_out_reason": ev.opt_out_reason,
        }))
        .fetch_one(&mut *t)
        .await?;
        sqlx::query("UPDATE inbound_events SET crm_event_id = $2 WHERE id = $1")
            .bind(inbound_id)
            .bind(crm_event_id)
            .execute(&mut *t)
            .await?;
        tx.commit().await?;
        return Ok(IngestOutcome::Unmatched);
    }

    let (opt_out, opt_out_reason, event_kind) = match ev.kind {
        ParsedKind::Bounce => (false, None, "bounce"),
        ParsedKind::Message => {
            let reason = ev.opt_out_reason.as_deref();
            let is_opt_out = reason.is_some();
            (
                is_opt_out,
                reason,
                if is_opt_out { "opt_out" } else { "reply" },
            )
        }
        ParsedKind::Ignored => unreachable!(),
    };

    let provider_thread_id = ev
        .provider_thread_id
        .clone()
        .or_else(|| ev.provider_message_id.clone())
        .unwrap_or_else(|| ev.dedup_key.clone());

    let match_candidates: Vec<String> = if ev.kind == ParsedKind::Bounce {
        let sender_own = acc.address.trim().to_ascii_lowercase();
        ev.recipient_candidates
            .iter()
            .filter(|addr| !addr.eq_ignore_ascii_case(&sender_own))
            .cloned()
            .collect()
    } else {
        ev.sender_candidates.clone()
    };

    let contact_match = resolve_contact(
        t,
        w,
        &acc,
        &ev.provider_account_id,
        &provider_thread_id,
        ev.original_email_id.as_deref(),
        &match_candidates,
    )
    .await?;

    let (contact_id, association_status) = match contact_match {
        ContactMatch::Matched(cid) => (Some(cid), "matched"),
        ContactMatch::Unmatched => (None, "unmatched_contact"),
        ContactMatch::Ambiguous => (None, "ambiguous_contact"),
    };

    // Atomic dedup/promotion FIRST: terminal rows return Duplicate with zero side effects,
    // while unresolved rows promote cleanly once mappings exist and are then consumed once.
    let Some(inbound_id) = upsert_or_promote_inbound_event(
        t,
        existing.as_ref(),
        &ev,
        w,
        acc.sender_id,
        &acc.channel,
        event_kind,
        Some(&provider_thread_id),
        contact_id,
        opt_out,
        opt_out_reason,
        association_status,
    )
    .await?
    else {
        tx.commit().await?;
        return Ok(IngestOutcome::Duplicate);
    };

    // Upsert thread scoped by sender_id with monotonic `GREATEST(last_message_at)` and atomic out-of-order detection.
    let thread_row = sqlx::query(
        "INSERT INTO inbound_threads(workspace_id, channel, sender_id, contact_id, provider, provider_account_id, provider_thread_id, subject, last_message_at) \
         VALUES($1, $2, $3, $4, 'unipile', $5, $6, $7, $8) \
         ON CONFLICT (workspace_id, sender_id, provider, provider_account_id, channel, provider_thread_id) \
         DO UPDATE SET \
             contact_id = coalesce(inbound_threads.contact_id, EXCLUDED.contact_id), \
             subject = CASE WHEN inbound_threads.subject = '' THEN EXCLUDED.subject ELSE inbound_threads.subject END, \
             last_message_at = GREATEST(inbound_threads.last_message_at, EXCLUDED.last_message_at), \
             updated_at = now() \
         RETURNING id, (last_message_at > $8) AS thread_out_of_order",
    )
    .bind(w)
    .bind(&acc.channel)
    .bind(acc.sender_id)
    .bind(contact_id)
    .bind(&ev.provider_account_id)
    .bind(&provider_thread_id)
    .bind(&ev.subject)
    .bind(ev.occurred_at)
    .fetch_one(&mut *t)
    .await?;
    let thread_id: Uuid = thread_row.get("id");
    let thread_out_of_order: bool = thread_row.get("thread_out_of_order");

    let contact_out_of_order = if let Some(cid) = contact_id {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM inbound_events \
             WHERE workspace_id = $1 AND sender_id = $2 AND contact_id = $3 AND id <> $4 \
               AND event_kind <> 'ignored' AND occurred_at > $5)",
        )
        .bind(w)
        .bind(acc.sender_id)
        .bind(cid)
        .bind(inbound_id)
        .bind(ev.occurred_at)
        .fetch_one(&mut *t)
        .await?
    } else {
        false
    };
    let out_of_order = thread_out_of_order || contact_out_of_order;

    let actor_id = ensure_inbound_actor(t, w).await?;

    let Some(contact_id) = contact_id else {
        let detail = json!({
            "inbound_id": inbound_id,
            "source": "unipile",
            "reason": association_status,
            "channel": acc.channel,
            "sender_id": acc.sender_id,
            "account_id": ev.provider_account_id,
            "account_disconnected": acc.disconnected_at.is_some(),
            "thread_id": thread_id,
            "provider_thread_id": provider_thread_id,
            "provider_message_id": ev.provider_message_id,
            "provider_event_id": ev.provider_event_id,
            "sender": ev.sender_display,
            "subject": ev.subject,
            "body": ev.body,
            "body_truncated": ev.body_truncated,
            "occurred_at": ev.occurred_at,
            "out_of_order": out_of_order,
            "opt_out": opt_out,
            "opt_out_reason": opt_out_reason,
        });
        let crm_event_id: i64 = sqlx::query_scalar(
            "INSERT INTO events(workspace_id, actor_id, kind, contact_id, detail) VALUES($1, $2, 'inbound.unmatched', NULL, $3) RETURNING id",
        )
        .bind(w)
        .bind(actor_id)
        .bind(detail)
        .fetch_one(&mut *t)
        .await?;
        sqlx::query("UPDATE inbound_events SET thread_id = $2, out_of_order = $3, crm_event_id = $4 WHERE id = $1")
            .bind(inbound_id)
            .bind(thread_id)
            .bind(out_of_order)
            .bind(crm_event_id)
            .execute(&mut *t)
            .await?;
        sqlx::query(
            "UPDATE inbound_threads SET last_event_id = GREATEST(coalesce(last_event_id, 0), $3) WHERE workspace_id = $1 AND id = $2",
        )
        .bind(w)
        .bind(thread_id)
        .bind(crm_event_id)
        .execute(&mut *t)
        .await?;
        tx.commit().await?;
        return Ok(IngestOutcome::Unmatched);
    };

    let related_action_id = find_related_action(
        t,
        w,
        contact_id,
        acc.sender_id,
        &ev.provider_account_id,
        &acc.channel,
        &provider_thread_id,
        ev.original_email_id.as_deref(),
        &ev.sender_candidates,
    )
    .await?;

    let crm_event_id = if event_kind == "bounce" {
        apply_bounce_effects(
            t,
            w,
            actor_id,
            contact_id,
            &acc,
            &ev,
            inbound_id,
            thread_id,
            &provider_thread_id,
            related_action_id,
            out_of_order,
        )
        .await?
    } else {
        apply_reply_and_opt_out_effects(
            t,
            w,
            actor_id,
            contact_id,
            &acc,
            &ev,
            inbound_id,
            thread_id,
            &provider_thread_id,
            related_action_id,
            out_of_order,
            opt_out,
            opt_out_reason,
        )
        .await?
    };

    sqlx::query(
        "UPDATE inbound_events SET thread_id = $2, related_action_id = $3, out_of_order = $4, crm_event_id = $5 WHERE id = $1",
    )
    .bind(inbound_id)
    .bind(thread_id)
    .bind(related_action_id)
    .bind(out_of_order)
    .bind(crm_event_id)
    .execute(&mut *t)
    .await?;

    sqlx::query(
        "UPDATE inbound_threads SET last_event_id = GREATEST(coalesce(last_event_id, 0), $3) WHERE workspace_id = $1 AND id = $2",
    )
    .bind(w)
    .bind(thread_id)
    .bind(crm_event_id)
    .execute(&mut *t)
    .await?;

    tx.commit().await?;
    Ok(IngestOutcome::Processed)
}

async fn record_unmatched_account(
    mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
    ev: NormalizedEvent,
) -> Result<IngestOutcome> {
    if crate::live::v2() {
        return Ok(IngestOutcome::Ignored);
    }
    let t = &mut *tx;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 19))")
        .bind(&ev.dedup_key)
        .execute(&mut *t)
        .await?;
    let opt_out_reason = if ev.kind == ParsedKind::Message {
        ev.opt_out_reason.as_deref()
    } else {
        None
    };
    let event_kind = match ev.kind {
        ParsedKind::Bounce => "bounce",
        ParsedKind::Ignored => "ignored",
        ParsedKind::Message => {
            if opt_out_reason.is_some() {
                "opt_out"
            } else {
                "reply"
            }
        }
    };
    let inserted: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO inbound_events(provider, dedup_key, provider_event_id, provider_account_id, channel, event_kind, \
         provider_message_id, provider_thread_id, sender_identifier, subject, body, occurred_at, opt_out, opt_out_reason, \
         association_status, raw_payload) \
         VALUES('unipile', $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, 'unmatched_account', $14) \
         ON CONFLICT DO NOTHING RETURNING id",
    )
    .bind(&ev.dedup_key)
    .bind(&ev.provider_event_id)
    .bind(&ev.provider_account_id)
    .bind(&ev.declared_channel)
    .bind(event_kind)
    .bind(&ev.provider_message_id)
    .bind(&ev.provider_thread_id)
    .bind(&ev.sender_display)
    .bind(&ev.subject)
    .bind(&ev.body)
    .bind(ev.occurred_at)
    .bind(opt_out_reason.is_some())
    .bind(opt_out_reason)
    .bind(&ev.raw_payload)
    .fetch_optional(&mut *t)
    .await?;
    tx.commit().await?;
    Ok(if inserted.is_some() {
        IngestOutcome::Unmatched
    } else {
        IngestOutcome::Duplicate
    })
}

/// Summary of pending `unmatched_account` events reconciled after an account mapping appears.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReconcileSummary {
    pub processed: usize,
    pub unmatched: usize,
    pub ignored: usize,
    pub duplicate: usize,
}

impl ReconcileSummary {
    fn record(&mut self, outcome: IngestOutcome) {
        match outcome {
            IngestOutcome::Processed => self.processed += 1,
            IngestOutcome::Unmatched => self.unmatched += 1,
            IngestOutcome::Ignored => self.ignored += 1,
            IngestOutcome::Duplicate => self.duplicate += 1,
        }
    }
}

#[derive(sqlx::FromRow)]
struct PendingAccountRow {
    dedup_key: String,
    provider_event_id: Option<String>,
    provider_account_id: String,
    channel: Option<String>,
    event_kind: String,
    provider_message_id: Option<String>,
    provider_thread_id: Option<String>,
    sender_identifier: String,
    subject: String,
    body: String,
    occurred_at: DateTime<Utc>,
    opt_out: bool,
    opt_out_reason: Option<String>,
    raw_payload: Value,
}

fn reconstruct_pending_event(row: PendingAccountRow) -> NormalizedEvent {
    let raw_bytes_len = row
        .raw_payload
        .get("_original_bytes")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or_else(|| serde_json::to_vec(&row.raw_payload).map_or(0, |b| b.len()));
    let raw_sha256 = row
        .raw_payload
        .get("_raw_sha256")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            hex_encode(&Sha256::digest(
                serde_json::to_vec(&row.raw_payload).unwrap_or_default(),
            ))
        });
    let was_truncated = row
        .raw_payload
        .get("_truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || row.body.len() >= MAX_BODY_CHARS_BYTES;

    if let Ok(mut parsed) = parse_unipile_value(
        row.raw_payload.clone(),
        raw_bytes_len,
        &raw_sha256,
        row.occurred_at,
    ) {
        parsed.dedup_key = row.dedup_key;
        parsed.provider_event_id = row.provider_event_id.or(parsed.provider_event_id);
        parsed.provider_account_id = row.provider_account_id;
        parsed.provider_message_id = row.provider_message_id.or(parsed.provider_message_id);
        parsed.provider_thread_id = row.provider_thread_id.or(parsed.provider_thread_id);
        if !row.body.is_empty() {
            parsed.body = row.body;
        }
        parsed.body_truncated = parsed.body_truncated || was_truncated;
        parsed.occurred_at = row.occurred_at;
        if row.opt_out {
            parsed.opt_out_reason = row
                .opt_out_reason
                .or(parsed.opt_out_reason)
                .or_else(|| Some("reconciled:opt_out".into()));
        }
        parsed.raw_payload = row.raw_payload;
        return parsed;
    }

    // Fallback when `raw_payload` was compacted to a minimal summary envelope: preserve stored
    // opt-out metadata and let `classify_direction` fail closed (`unknown_direction`) so the
    // mapped workspace receives an explicit workspace-scoped owner alert without losing evidence.
    let kind = match row.event_kind.as_str() {
        "bounce" => ParsedKind::Bounce,
        "ignored" => ParsedKind::Ignored,
        _ => ParsedKind::Message,
    };
    let raw_event_type = row
        .raw_payload
        .get("event_type")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_ascii_lowercase();
    NormalizedEvent {
        provider_event_id: row.provider_event_id,
        dedup_key: row.dedup_key,
        provider_account_id: row.provider_account_id,
        account_scope_id: None,
        raw_event_type,
        kind,
        declared_channel: row.channel,
        provider_message_id: row.provider_message_id,
        provider_thread_id: row.provider_thread_id,
        explicit_is_sender: None,
        account_user_id: None,
        email_role: None,
        email_folders: Vec::new(),
        v2_upsert_folder: None,
        original_email_id: None,
        sender_candidates: Vec::new(),
        sender_display: row.sender_identifier,
        recipient_candidates: Vec::new(),
        all_recipient_candidates: Vec::new(),
        subject: row.subject,
        body: row.body,
        body_truncated: was_truncated,
        occurred_at: row.occurred_at,
        opt_out_reason: if row.opt_out {
            row.opt_out_reason
                .or_else(|| Some("reconciled:opt_out".into()))
        } else {
            None
        },
        bounce_meta: None,
        raw_payload: row.raw_payload,
    }
}

/// Reprocess pending `unmatched_account` inbound events for one `(workspace_id, provider_account_id)`
/// once `unipile_accounts` maps that account to that workspace.
///
/// Safe for integration connect/reconnect callbacks to call immediately after writing `unipile_accounts`.
/// Enforces workspace ownership strictly via `unipile_accounts.workspace_id = $1`.
pub async fn reconcile_pending_account(
    db: &PgPool,
    workspace_id: Uuid,
    provider_account_id: &str,
) -> Result<ReconcileSummary> {
    let exists: bool =
        sqlx::query_scalar("SELECT to_regclass('public.unipile_accounts') IS NOT NULL")
            .fetch_one(db)
            .await?;
    if !exists {
        return Ok(ReconcileSummary::default());
    }

    let mut summary = ReconcileSummary::default();
    for _ in 0..10 {
        let rows: Vec<PendingAccountRow> = sqlx::query_as(
            "SELECT e.dedup_key, e.provider_event_id, e.provider_account_id, e.channel, e.event_kind, \
                    e.provider_message_id, e.provider_thread_id, e.sender_identifier, e.subject, e.body, \
                    e.occurred_at, e.opt_out, e.opt_out_reason, e.raw_payload \
             FROM inbound_events e \
             JOIN unipile_accounts u ON u.provider_account_id = e.provider_account_id \
             WHERE e.association_status = 'unmatched_account' \
               AND u.workspace_id = $1 \
               AND e.provider_account_id = $2 \
             ORDER BY e.occurred_at ASC, e.received_at ASC, e.id ASC \
             LIMIT $3",
        )
        .bind(workspace_id)
        .bind(provider_account_id)
        .bind(RECONCILE_BATCH_LIMIT)
        .fetch_all(db)
        .await?;
        let fetched = rows.len();
        if fetched == 0 {
            break;
        }
        for row in rows {
            let outcome = process_event(db, reconstruct_pending_event(row)).await?;
            summary.record(outcome);
        }
        if (fetched as i64) < RECONCILE_BATCH_LIMIT {
            break;
        }
    }
    Ok(summary)
}

/// Automatically reconcile any pending `unmatched_account` events whose `provider_account_id`
/// now exists in `unipile_accounts`. Each account is reconciled strictly within its own mapped
/// workspace via `reconcile_pending_account`, ensuring zero cross-tenant leakage.
pub async fn reconcile_pending_accounts(db: &PgPool) -> Result<ReconcileSummary> {
    let exists: bool =
        sqlx::query_scalar("SELECT to_regclass('public.unipile_accounts') IS NOT NULL")
            .fetch_one(db)
            .await?;
    if !exists {
        return Ok(ReconcileSummary::default());
    }

    let mut summary = ReconcileSummary::default();
    let accounts: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT DISTINCT u.workspace_id, e.provider_account_id \
         FROM inbound_events e \
         JOIN unipile_accounts u ON u.provider_account_id = e.provider_account_id \
         WHERE e.association_status = 'unmatched_account' \
         LIMIT $1",
    )
    .bind(RECONCILE_BATCH_LIMIT)
    .fetch_all(db)
    .await?;

    for (workspace_id, provider_account_id) in accounts {
        let part = reconcile_pending_account(db, workspace_id, &provider_account_id).await?;
        summary.processed += part.processed;
        summary.unmatched += part.unmatched;
        summary.ignored += part.ignored;
        summary.duplicate += part.duplicate;
    }
    Ok(summary)
}

async fn reconcile_other_pending_for_provider_account(
    db: &PgPool,
    provider_account_id: &str,
    exclude_dedup_key: &str,
) -> Result<()> {
    let exists: bool =
        sqlx::query_scalar("SELECT to_regclass('public.unipile_accounts') IS NOT NULL")
            .fetch_one(db)
            .await?;
    if !exists {
        return Ok(());
    }
    let workspace_id: Option<Uuid> = sqlx::query_scalar(
        "SELECT workspace_id FROM unipile_accounts WHERE provider_account_id = $1",
    )
    .bind(provider_account_id)
    .fetch_optional(db)
    .await?;
    let Some(workspace_id) = workspace_id else {
        return Ok(());
    };
    let has_other: bool = sqlx::query_scalar(
        "SELECT EXISTS( \
            SELECT 1 FROM inbound_events \
            WHERE association_status = 'unmatched_account' \
              AND provider_account_id = $1 \
              AND dedup_key <> $2 \
        )",
    )
    .bind(provider_account_id)
    .bind(exclude_dedup_key)
    .fetch_one(db)
    .await?;
    if !has_other {
        return Ok(());
    }
    let rows: Vec<PendingAccountRow> = sqlx::query_as(
        "SELECT e.dedup_key, e.provider_event_id, e.provider_account_id, e.channel, e.event_kind, \
                e.provider_message_id, e.provider_thread_id, e.sender_identifier, e.subject, e.body, \
                e.occurred_at, e.opt_out, e.opt_out_reason, e.raw_payload \
         FROM inbound_events e \
         JOIN unipile_accounts u ON u.provider_account_id = e.provider_account_id \
         WHERE e.association_status = 'unmatched_account' \
           AND u.workspace_id = $1 \
           AND e.provider_account_id = $2 \
           AND e.dedup_key <> $3 \
         ORDER BY e.occurred_at ASC, e.received_at ASC, e.id ASC \
         LIMIT $4",
    )
    .bind(workspace_id)
    .bind(provider_account_id)
    .bind(exclude_dedup_key)
    .bind(RECONCILE_BATCH_LIMIT)
    .fetch_all(db)
    .await?;
    for row in rows {
        let _ = process_event(db, reconstruct_pending_event(row)).await?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn apply_reply_and_opt_out_effects(
    t: &mut PgConnection,
    w: Uuid,
    actor_id: Uuid,
    contact_id: Uuid,
    acc: &ResolvedAccount,
    ev: &NormalizedEvent,
    inbound_id: Uuid,
    thread_id: Uuid,
    provider_thread_id: &str,
    related_action_id: Option<Uuid>,
    out_of_order: bool,
    opt_out: bool,
    opt_out_reason: Option<&str>,
) -> Result<i64> {
    // 1. Update contact version (and suppress globally on opt-out).
    let new_contact_version: i64 = if opt_out {
        sqlx::query_scalar(
            "UPDATE contacts SET suppressed = true, version = version + 1, updated_at = now() \
             WHERE workspace_id = $1 AND id = $2 RETURNING version",
        )
        .bind(w)
        .bind(contact_id)
        .fetch_one(&mut *t)
        .await?
    } else {
        sqlx::query_scalar(
            "UPDATE contacts SET version = version + 1, updated_at = now() \
             WHERE workspace_id = $1 AND id = $2 RETURNING version",
        )
        .bind(w)
        .bind(contact_id)
        .fetch_one(&mut *t)
        .await?
    };

    // 2. Publish ordered `message.inbound` event.
    let inbound_detail = json!({
        "inbound_id": inbound_id,
        "source": "unipile",
        "channel": acc.channel,
        "sender_id": acc.sender_id,
        "account_id": ev.provider_account_id,
        "account_disconnected": acc.disconnected_at.is_some(),
        "thread_id": thread_id,
        "provider_thread_id": provider_thread_id,
        "provider_message_id": ev.provider_message_id,
        "provider_event_id": ev.provider_event_id,
        "sender": ev.sender_display,
        "subject": ev.subject,
        "body": ev.body,
        "body_truncated": ev.body_truncated,
        "occurred_at": ev.occurred_at,
        "out_of_order": out_of_order,
        "opt_out": opt_out,
        "opt_out_reason": opt_out_reason,
        "related_action_id": related_action_id,
    });
    let crm_event_id: i64 = sqlx::query_scalar(
        "INSERT INTO events(workspace_id, actor_id, kind, contact_id, detail) VALUES($1, $2, 'message.inbound', $3, $4) RETURNING id",
    )
    .bind(w)
    .bind(actor_id)
    .bind(contact_id)
    .bind(inbound_detail)
    .fetch_one(&mut *t)
    .await?;

    // 3. On opt-out: publish `contact.opted_out` and unsubscribe all active topics.
    if opt_out {
        sqlx::query(
            "INSERT INTO events(workspace_id, actor_id, kind, contact_id, detail) VALUES($1, $2, 'contact.opted_out', $3, $4)",
        )
        .bind(w)
        .bind(actor_id)
        .bind(contact_id)
        .bind(json!({
            "inbound_id": inbound_id,
            "channel": acc.channel,
            "thread_id": thread_id,
            "reason": opt_out_reason,
            "suppressed": true,
            "version": new_contact_version,
        }))
        .execute(&mut *t)
        .await?;

        let evidence = format!(
            "Inbound opt-out ({}) on {}",
            opt_out_reason.unwrap_or("opt_out"),
            acc.channel
        );
        let unsubscribed_topics: Vec<String> = sqlx::query_scalar(
            "UPDATE subscriptions SET subscribed = false, evidence = $3, updated_at = now() \
             WHERE workspace_id = $1 AND contact_id = $2 AND subscribed RETURNING topic",
        )
        .bind(w)
        .bind(contact_id)
        .bind(&evidence)
        .fetch_all(&mut *t)
        .await?;
        for topic in unsubscribed_topics {
            sqlx::query(
                "INSERT INTO events(workspace_id, actor_id, kind, contact_id, detail) VALUES($1, $2, 'subscription.changed', $3, $4)",
            )
            .bind(w)
            .bind(actor_id)
            .bind(contact_id)
            .bind(json!({
                "contact_id": contact_id,
                "topic": topic,
                "subscribed": false,
                "evidence": evidence,
                "cancelled": 0,
            }))
            .execute(&mut *t)
            .await?;
        }
    }

    // 4. Cancel pending actions (one-off messages and newsletter editions) for this contact.
    let cancel_reason = if opt_out {
        "contact opted out"
    } else {
        "inbound reply"
    };
    let cancelled_actions: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE actions SET status = 'cancelled', decided_at = now() \
         WHERE workspace_id = $1 AND contact_id = $2 AND status = 'pending' RETURNING id",
    )
    .bind(w)
    .bind(contact_id)
    .fetch_all(&mut *t)
    .await?;
    for action_id in cancelled_actions {
        sqlx::query(
            "INSERT INTO events(workspace_id, actor_id, kind, contact_id, detail) VALUES($1, $2, 'message.cancelled', $3, $4)",
        )
        .bind(w)
        .bind(actor_id)
        .bind(contact_id)
        .bind(json!({"id": action_id, "reason": cancel_reason, "inbound_id": inbound_id}))
        .execute(&mut *t)
        .await?;
    }

    // 5. Invalidate live plan approvals for this contact.
    sqlx::query(
        "WITH voided AS ( \
            UPDATE plan_decisions d SET invalidated_at = now(), invalidated_reason = $3 \
            FROM outreach_plans p \
            WHERE d.workspace_id = $1 AND p.workspace_id = d.workspace_id AND p.id = d.plan_id \
              AND p.contact_id = $4 AND d.approved AND d.invalidated_at IS NULL \
            RETURNING d.plan_id, d.plan_version, p.contact_id \
         ) \
         INSERT INTO events(workspace_id, actor_id, kind, contact_id, detail) \
         SELECT $1, $2, 'plan.approval_invalidated', contact_id, \
                jsonb_build_object('id', plan_id, 'version', plan_version, 'reason', $3::text) \
         FROM voided",
    )
    .bind(w)
    .bind(actor_id)
    .bind(cancel_reason)
    .bind(contact_id)
    .execute(&mut *t)
    .await?;

    // 6. Stop active/paused plans matching their `stop_on` conditions and append immutable plan history.
    let stop_conditions: &[&str] = if opt_out {
        &["opt_out", "suppressed"]
    } else {
        &["reply"]
    };
    let stop_reason = if opt_out { "opt_out" } else { "reply" };
    stop_matching_plans(
        t,
        w,
        actor_id,
        contact_id,
        stop_conditions,
        stop_reason,
        inbound_id,
        thread_id,
        &acc.channel,
    )
    .await?;

    // 7. Atomically write dispatch guard data for workers (e.g. migration 0006).
    upsert_dispatch_guard(
        t,
        w,
        contact_id,
        &acc.channel,
        "reply",
        new_contact_version,
        inbound_id,
        ev.occurred_at,
        json!({
            "thread_id": thread_id,
            "sender_id": acc.sender_id,
            "opt_out": opt_out,
        }),
    )
    .await?;
    if opt_out {
        upsert_dispatch_guard(
            t,
            w,
            contact_id,
            "all",
            "opt_out",
            new_contact_version,
            inbound_id,
            ev.occurred_at,
            json!({
                "thread_id": thread_id,
                "channel": acc.channel,
                "opt_out_reason": opt_out_reason,
            }),
        )
        .await?;
    }

    Ok(crm_event_id)
}

#[allow(clippy::too_many_arguments)]
async fn apply_bounce_effects(
    t: &mut PgConnection,
    w: Uuid,
    actor_id: Uuid,
    contact_id: Uuid,
    acc: &ResolvedAccount,
    ev: &NormalizedEvent,
    inbound_id: Uuid,
    thread_id: Uuid,
    provider_thread_id: &str,
    related_action_id: Option<Uuid>,
    out_of_order: bool,
) -> Result<i64> {
    let contact_version: i64 =
        sqlx::query_scalar("SELECT version FROM contacts WHERE workspace_id = $1 AND id = $2")
            .bind(w)
            .bind(contact_id)
            .fetch_one(&mut *t)
            .await?;

    let bounce_detail = json!({
        "inbound_id": inbound_id,
        "source": "unipile",
        "channel": acc.channel,
        "sender_id": acc.sender_id,
        "account_id": ev.provider_account_id,
        "thread_id": thread_id,
        "provider_thread_id": provider_thread_id,
        "provider_message_id": ev.provider_message_id,
        "provider_event_id": ev.provider_event_id,
        "subject": ev.subject,
        "body": ev.body,
        "occurred_at": ev.occurred_at,
        "out_of_order": out_of_order,
        "related_action_id": related_action_id,
        "bounce": ev.bounce_meta,
    });
    let crm_event_id: i64 = sqlx::query_scalar(
        "INSERT INTO events(workspace_id, actor_id, kind, contact_id, detail) VALUES($1, $2, 'message.bounced', $3, $4) RETURNING id",
    )
    .bind(w)
    .bind(actor_id)
    .bind(contact_id)
    .bind(bounce_detail)
    .fetch_one(&mut *t)
    .await?;

    // Cancel pending email actions for this contact (leave non-email channels untouched).
    let cancelled_actions: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE actions SET status = 'cancelled', decided_at = now() \
         WHERE workspace_id = $1 AND contact_id = $2 AND channel = $3 AND status = 'pending' RETURNING id",
    )
    .bind(w)
    .bind(contact_id)
    .bind(&acc.channel)
    .fetch_all(&mut *t)
    .await?;
    for action_id in cancelled_actions {
        sqlx::query(
            "INSERT INTO events(workspace_id, actor_id, kind, contact_id, detail) VALUES($1, $2, 'message.cancelled', $3, $4)",
        )
        .bind(w)
        .bind(actor_id)
        .bind(contact_id)
        .bind(json!({"id": action_id, "reason": "message bounced", "inbound_id": inbound_id}))
        .execute(&mut *t)
        .await?;
    }

    // Invalidate live approvals ONLY on plans that opted into 'bounce' in `stop_on`.
    sqlx::query(
        "WITH voided AS ( \
            UPDATE plan_decisions d SET invalidated_at = now(), invalidated_reason = 'message bounced' \
            FROM outreach_plans p \
            WHERE d.workspace_id = $1 AND p.workspace_id = d.workspace_id AND p.id = d.plan_id \
              AND p.contact_id = $3 AND 'bounce' = ANY(p.stop_on) \
              AND d.approved AND d.invalidated_at IS NULL \
            RETURNING d.plan_id, d.plan_version, p.contact_id \
         ) \
         INSERT INTO events(workspace_id, actor_id, kind, contact_id, detail) \
         SELECT $1, $2, 'plan.approval_invalidated', contact_id, \
                jsonb_build_object('id', plan_id, 'version', plan_version, 'reason', 'message bounced') \
         FROM voided",
    )
    .bind(w)
    .bind(actor_id)
    .bind(contact_id)
    .execute(&mut *t)
    .await?;

    // Stop ONLY plans whose `stop_on` includes 'bounce'.
    stop_matching_plans(
        t,
        w,
        actor_id,
        contact_id,
        &["bounce"],
        "bounce",
        inbound_id,
        thread_id,
        &acc.channel,
    )
    .await?;

    upsert_dispatch_guard(
        t,
        w,
        contact_id,
        &acc.channel,
        "bounce",
        contact_version,
        inbound_id,
        ev.occurred_at,
        json!({
            "thread_id": thread_id,
            "bounce": ev.bounce_meta,
        }),
    )
    .await?;

    Ok(crm_event_id)
}

#[allow(clippy::too_many_arguments)]
async fn stop_matching_plans(
    t: &mut PgConnection,
    w: Uuid,
    actor_id: Uuid,
    contact_id: Uuid,
    stop_conditions: &[&str],
    stop_reason: &str,
    inbound_id: Uuid,
    thread_id: Uuid,
    channel: &str,
) -> Result<()> {
    let conditions: Vec<String> = stop_conditions.iter().map(|s| (*s).to_owned()).collect();
    let stopped: Vec<(Uuid, Uuid, i64)> = sqlx::query_as(
        "UPDATE outreach_plans SET status = 'stopped', version = version + 1, updated_at = now() \
         WHERE workspace_id = $1 AND contact_id = $2 AND status IN ('active', 'paused') \
           AND stop_on && $3::text[] \
         RETURNING id, campaign_id, version",
    )
    .bind(w)
    .bind(contact_id)
    .bind(&conditions)
    .fetch_all(&mut *t)
    .await?;

    for (plan_id, campaign_id, new_version) in stopped {
        let mut snapshot: Value = sqlx::query_scalar(
            "SELECT (to_jsonb(p)-'workspace_id') || jsonb_build_object('touches',coalesce((SELECT jsonb_agg(x ORDER BY x.due_at,x.id) FROM \
             (SELECT t.id,t.channel,t.sender_id,t.recipient,t.subject,t.body,t.due_at,m.id AS delivery_id FROM plan_touches t \
             LEFT JOIN actions m ON m.workspace_id=t.workspace_id AND m.touch_id=t.id WHERE t.workspace_id=p.workspace_id AND t.plan_id=p.id) x),'[]')) \
             FROM plan_details p WHERE p.workspace_id=$1 AND p.id=$2",
        )
        .bind(w)
        .bind(plan_id)
        .fetch_one(&mut *t)
        .await?;
        snapshot.as_object_mut().unwrap().remove("approval");
        snapshot["requested_status"] = json!("stopped");
        snapshot["stop_reason"] = json!(stop_reason);

        sqlx::query(
            "INSERT INTO plan_versions(workspace_id, id, version, actor_id, snapshot) VALUES($1, $2, $3, $4, $5)",
        )
        .bind(w)
        .bind(plan_id)
        .bind(new_version)
        .bind(actor_id)
        .bind(snapshot)
        .execute(&mut *t)
        .await?;

        sqlx::query(
            "INSERT INTO events(workspace_id, actor_id, kind, contact_id, detail) VALUES($1, $2, 'plan.stopped', $3, $4)",
        )
        .bind(w)
        .bind(actor_id)
        .bind(contact_id)
        .bind(json!({
            "id": plan_id,
            "campaign_id": campaign_id,
            "version": new_version,
            "reason": stop_reason,
            "inbound_id": inbound_id,
            "thread_id": thread_id,
            "channel": channel,
        }))
        .execute(&mut *t)
        .await?;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn upsert_dispatch_guard(
    t: &mut PgConnection,
    workspace_id: Uuid,
    contact_id: Uuid,
    channel: &str,
    reason: &str,
    contact_version: i64,
    inbound_event_id: Uuid,
    occurred_at: DateTime<Utc>,
    detail: Value,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO dispatch_guards(workspace_id, contact_id, channel, reason, contact_version, inbound_event_id, occurred_at, active, detail) \
         VALUES($1, $2, $3, $4, $5, $6, $7, true, $8) \
         ON CONFLICT (workspace_id, contact_id, channel, reason) \
         DO UPDATE SET \
             contact_version = GREATEST(dispatch_guards.contact_version, EXCLUDED.contact_version), \
             inbound_event_id = EXCLUDED.inbound_event_id, \
             occurred_at = GREATEST(dispatch_guards.occurred_at, EXCLUDED.occurred_at), \
             recorded_at = now(), \
             active = true, \
             detail = EXCLUDED.detail",
    )
    .bind(workspace_id)
    .bind(contact_id)
    .bind(channel)
    .bind(reason)
    .bind(contact_version)
    .bind(inbound_event_id)
    .bind(occurred_at)
    .bind(detail)
    .execute(t)
    .await?;
    Ok(())
}

#[cfg(test)]
#[path = "inbound_test.rs"]
mod tests;

#[cfg(test)]
#[path = "inbound_v2_test.rs"]
mod v2_tests;
