//! Newsletter one-click unsubscribe (`GET`/`POST /unsubscribe/{token}`) and
//! Svix-signed Resend feedback ingestion (`POST /webhooks/resend` and
//! `POST /webhooks/resend/{workspace_id}`).
//!
//! Security boundaries:
//! - All surfaces fail closed (`503 Service Unavailable`) when required server
//!   scopes are unset or invalid.
//! - `POST /webhooks/resend` and `POST /webhooks/resend/{workspace_id}` verify
//!   `svix-id`, `svix-timestamp` (+/-300s), and `svix-signature` (`v1,<base64>`
//!   HMAC-SHA256 over `id.timestamp.rawbody` using base64-decoded per-workspace or
//!   legacy `whsec_` secrets) in constant time BEFORE parsing JSON, never log
//!   secrets or header values, and attribute each event strictly to the verified,
//!   authorized sender/domain of its signature-matched workspace.
//! - Deduplication keys (`svix:<workspace_id>:<svix_id>:<recipient>`), semantic keys,
//!   delivery correlation, and suppression ledgers (`ses_suppressions`, `contacts.suppressed`)
//!   are isolated per workspace so colliding `svix-id`, `email_id`, or recipient emails
//!   across tenants never interfere or cross-suppress.
//! - `GET /unsubscribe/{token}` is strictly read-only with no DB side effects and
//!   no existence oracle or PII disclosure.
//! - `POST /unsubscribe/{token}` is private and idempotent, resolves and verifies
//!   that the delivery's workspace is configured, rechecks exact recipient match,
//!   opts out only the delivery topic, cancels queued topic actions, stops
//!   active/paused plans, and respects `pending`/`unknown`.
//! - Permanent hard bounces (`email.bounced` with `Permanent`), spam complaints
//!   (`email.complained`), and provider suppressions (`email.suppressed`) opt out
//!   topics, persist global suppression (`contacts.suppressed` + historical
//!   `ses_suppressions`), and cancel/stop queued actions and outreach plans using
//!   Comet CRM helpers. Transient bounces, delivery delays, send failures,
//!   deliveries, opens, clicks, replays, and late feedback never resubscribe or opt in.

use super::*;
use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, Path},
    http::HeaderValue,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use hmac::{Hmac, Mac};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use url::Url;

type HmacSha256 = Hmac<Sha256>;

const UNSUBSCRIBE_PATH: &str = "/unsubscribe/{token}";
const RESEND_WEBHOOK_PATH: &str = "/webhooks/resend";
const RESEND_WORKSPACE_WEBHOOK_PATH: &str = "/webhooks/resend/{workspace_id}";
const SVIX_ID_HEADER: &str = "svix-id";
const SVIX_TIMESTAMP_HEADER: &str = "svix-timestamp";
const SVIX_SIGNATURE_HEADER: &str = "svix-signature";
const WEBHOOK_SECRET_ENV: &str = "COMET_RESEND_WEBHOOK_SECRET";
const RESEND_FROM_ENV: &str = "COMET_RESEND_FROM";
const NEWSLETTER_WORKSPACE_ENV: &str = "COMET_NEWSLETTER_WORKSPACE";

const MAX_UNSUBSCRIBE_BODY_BYTES: usize = 4_096;
const MAX_WEBHOOK_BODY_BYTES: usize = 524_288;
const SVIX_TIMESTAMP_TOLERANCE_SECS: u64 = 300;
const MAX_SVIX_ID_BYTES: usize = 200;
const MAX_SVIX_SIGNATURE_HEADER_BYTES: usize = 4_096;
const MAX_SVIX_SIGNATURES: usize = 16;
const MAX_EMAIL_BYTES: usize = 320;
const MAX_LOCAL_PART_BYTES: usize = 64;
const MAX_DOMAIN_BYTES: usize = 253;
const MAX_LINK_BYTES: usize = 512;
const MAX_DIAGNOSTIC_BYTES: usize = 256;
const DEDUP_ADVISORY_LOCK_SEED: i64 = 23;

#[derive(Clone)]
struct TenantWebhookScope {
    workspace_id: Uuid,
    webhook_secret: Option<Vec<u8>>,
    from: Option<String>,
    domain: Option<String>,
    require_verified_domain: bool,
}

impl fmt::Debug for TenantWebhookScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TenantWebhookScope")
            .field("workspace_id", &self.workspace_id)
            .field(
                "webhook_secret",
                &self.webhook_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("from", &self.from)
            .field("domain", &self.domain)
            .field("require_verified_domain", &self.require_verified_domain)
            .finish()
    }
}

#[derive(Clone)]
struct ResendEventsConfig {
    webhook_secret: Option<Vec<u8>>,
    resend_from: Option<String>,
    newsletter_workspace: Option<Uuid>,
    workspace_invalid: bool,
    from_invalid: bool,
    secret_invalid: bool,
    tenants_invalid: bool,
    platform_domain: Option<String>,
    tenants: BTreeMap<Uuid, TenantWebhookScope>,
}

impl fmt::Debug for ResendEventsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResendEventsConfig")
            .field(
                "webhook_secret",
                &self.webhook_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("resend_from", &self.resend_from)
            .field("newsletter_workspace", &self.newsletter_workspace)
            .field("workspace_invalid", &self.workspace_invalid)
            .field("from_invalid", &self.from_invalid)
            .field("secret_invalid", &self.secret_invalid)
            .field("tenants_invalid", &self.tenants_invalid)
            .field("platform_domain", &self.platform_domain)
            .field("tenants", &self.tenants)
            .finish()
    }
}

enum CandidateSender<'a> {
    LegacyExact(&'a str),
    Tenant {
        from: Option<&'a str>,
        domain: Option<&'a str>,
        require_verified_domain: bool,
    },
}

struct WebhookCandidate<'a> {
    workspace_id: Uuid,
    secret: &'a [u8],
    sender: CandidateSender<'a>,
}

impl ResendEventsConfig {
    fn from_env() -> Self {
        Self::from_lookup(crate::resend::env_lookup)
    }

    fn from_lookup<F>(lookup: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let secret_raw = lookup(WEBHOOK_SECRET_ENV);
        let from_raw = lookup(RESEND_FROM_ENV);
        let workspace_raw = lookup(NEWSLETTER_WORKSPACE_ENV);
        let mut cfg = Self::parse(
            secret_raw.as_deref(),
            from_raw.as_deref(),
            workspace_raw.as_deref(),
        );
        let registry = crate::resend::ResolvedTenantRegistry::from_lookup(&lookup);
        cfg.tenants_invalid = registry.invalid;
        cfg.platform_domain = registry.platform_domain;
        cfg.tenants = registry
            .routes
            .into_iter()
            .map(|(ws, resolved)| {
                let secret = resolved.webhook_secret_bytes().map(<[u8]>::to_vec);
                (
                    ws,
                    TenantWebhookScope {
                        workspace_id: ws,
                        webhook_secret: secret,
                        from: resolved.policy.from,
                        domain: resolved.policy.domain,
                        require_verified_domain: resolved.policy.require_verified_domain,
                    },
                )
            })
            .collect();
        cfg
    }

    fn parse(
        secret_raw: Option<&str>,
        from_raw: Option<&str>,
        workspace_raw: Option<&str>,
    ) -> Self {
        let (webhook_secret, secret_invalid) = match secret_raw {
            None | Some("") => (None, false),
            Some(raw) => match parse_webhook_secret(raw) {
                Some(bytes) => (Some(bytes), false),
                None => (None, true),
            },
        };

        let (resend_from, from_invalid) = match from_raw {
            None | Some("") => (None, false),
            Some(raw) => match parse_bare_email(raw) {
                Some(addr) => (Some(addr), false),
                None => (None, true),
            },
        };

        let (newsletter_workspace, workspace_invalid) = match workspace_raw {
            None | Some("") => (None, false),
            Some(raw) => match parse_exact_uuid(raw) {
                Some(ws) => (Some(ws), false),
                None => (None, true),
            },
        };

        let platform_domain = resend_from
            .as_deref()
            .and_then(|addr| addr.split_once('@').map(|(_, dom)| dom.to_owned()));

        Self {
            webhook_secret,
            resend_from,
            newsletter_workspace,
            workspace_invalid,
            from_invalid,
            secret_invalid,
            tenants_invalid: false,
            platform_domain,
            tenants: BTreeMap::new(),
        }
    }

    #[cfg(test)]
    fn unsubscribe_workspace(&self) -> Option<Uuid> {
        if self.workspace_invalid || self.tenants_invalid {
            return None;
        }
        self.newsletter_workspace
    }

    fn unsubscribe_workspaces(&self) -> BTreeSet<Uuid> {
        let mut out = BTreeSet::new();
        if self.workspace_invalid || self.tenants_invalid {
            return out;
        }
        if let Some(legacy) = self.newsletter_workspace {
            out.insert(legacy);
        }
        for &ws in self.tenants.keys() {
            out.insert(ws);
        }
        out
    }

    fn webhook_scope(&self) -> Option<(&[u8], &str, Uuid)> {
        if self.secret_invalid
            || self.from_invalid
            || self.workspace_invalid
            || self.tenants_invalid
        {
            return None;
        }
        Some((
            self.webhook_secret.as_deref()?,
            self.resend_from.as_deref()?,
            self.newsletter_workspace?,
        ))
    }

    fn webhook_ready_for(&self, w: Uuid) -> bool {
        if self.tenants_invalid {
            return false;
        }
        if let Some(tenant) = self.tenants.get(&w) {
            return tenant.webhook_secret.is_some()
                && (tenant.from.is_some() || tenant.require_verified_domain);
        }
        self.webhook_scope().is_some_and(|(_, _, scope)| scope == w)
    }

    fn webhook_candidates(&self) -> Vec<WebhookCandidate<'_>> {
        if self.tenants_invalid {
            return Vec::new();
        }
        let mut out = Vec::new();
        if let Some((secret, from, ws)) = self.webhook_scope() {
            out.push(WebhookCandidate {
                workspace_id: ws,
                secret,
                sender: CandidateSender::LegacyExact(from),
            });
        }
        for tenant in self.tenants.values() {
            if let Some(secret) = tenant.webhook_secret.as_deref()
                && (tenant.from.is_some() || tenant.require_verified_domain)
            {
                out.push(WebhookCandidate {
                    workspace_id: tenant.workspace_id,
                    secret,
                    sender: CandidateSender::Tenant {
                        from: tenant.from.as_deref(),
                        domain: tenant.domain.as_deref(),
                        require_verified_domain: tenant.require_verified_domain,
                    },
                });
            }
        }
        out
    }

    fn webhook_candidate_for(&self, workspace_id: Uuid) -> Option<WebhookCandidate<'_>> {
        if self.tenants_invalid {
            return None;
        }
        if let Some(tenant) = self.tenants.get(&workspace_id) {
            let secret = tenant.webhook_secret.as_deref()?;
            if tenant.from.is_none() && !tenant.require_verified_domain {
                return None;
            }
            return Some(WebhookCandidate {
                workspace_id: tenant.workspace_id,
                secret,
                sender: CandidateSender::Tenant {
                    from: tenant.from.as_deref(),
                    domain: tenant.domain.as_deref(),
                    require_verified_domain: tenant.require_verified_domain,
                },
            });
        }
        if let Some((secret, from, ws)) = self.webhook_scope()
            && ws == workspace_id
        {
            return Some(WebhookCandidate {
                workspace_id: ws,
                secret,
                sender: CandidateSender::LegacyExact(from),
            });
        }
        None
    }
}

#[derive(Clone)]
enum ConfigSource {
    Env,
    #[cfg(test)]
    Fixed(ResendEventsConfig),
}

impl ConfigSource {
    fn load(&self) -> ResendEventsConfig {
        match self {
            Self::Env => ResendEventsConfig::from_env(),
            #[cfg(test)]
            Self::Fixed(cfg) => cfg.clone(),
        }
    }
}

#[derive(Clone)]
struct ResendEventsState {
    db: PgPool,
    config: ConfigSource,
}

/// Public router for newsletter one-click unsubscribe and Svix-signed Resend feedback.
/// Merged directly into Comet's public Axum server.
pub(super) fn webhook_ready(w: Uuid) -> bool {
    ResendEventsConfig::from_env().webhook_ready_for(w)
}

pub(crate) fn router(db: PgPool) -> Router {
    router_with_source(db, ConfigSource::Env)
}

#[cfg(test)]
fn router_with_config(db: PgPool, config: ResendEventsConfig) -> Router {
    router_with_source(db, ConfigSource::Fixed(config))
}

fn router_with_source(db: PgPool, config: ConfigSource) -> Router {
    let unsubscribe = Router::new()
        .route(
            UNSUBSCRIBE_PATH,
            get(unsubscribe_confirm_handler).post(unsubscribe_submit_handler),
        )
        .layer(DefaultBodyLimit::max(MAX_UNSUBSCRIBE_BODY_BYTES));

    let webhook = Router::new()
        .route(RESEND_WEBHOOK_PATH, post(resend_webhook_handler))
        .route(
            RESEND_WORKSPACE_WEBHOOK_PATH,
            post(resend_workspace_webhook_handler),
        )
        .layer(DefaultBodyLimit::max(MAX_WEBHOOK_BODY_BYTES));

    Router::new()
        .merge(unsubscribe)
        .merge(webhook)
        .with_state(ResendEventsState { db, config })
}

fn parse_webhook_secret(raw: &str) -> Option<Vec<u8>> {
    crate::resend::parse_webhook_secret(raw)
}

fn parse_exact_uuid(raw: &str) -> Option<Uuid> {
    crate::resend::parse_exact_uuid(raw)
}

fn is_valid_dns_domain(domain: &str) -> bool {
    if domain.is_empty()
        || domain.len() > MAX_DOMAIN_BYTES
        || !domain.contains('.')
        || domain.starts_with('.')
        || domain.ends_with('.')
        || domain.contains("..")
    {
        return false;
    }
    let mut last_label = "";
    for label in domain.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return false;
        }
        last_label = label;
    }
    // Reject all-numeric final labels (e.g., IPv4 literals like 127.0.0.1).
    last_label.len() >= 2 && !last_label.bytes().all(|b| b.is_ascii_digit())
}

/// Validate a single bare ASCII email address (no display name, angle brackets,
/// whitespace, wildcards, or control characters) for `COMET_RESEND_FROM`.
fn parse_bare_email(raw: &str) -> Option<String> {
    if raw.is_empty()
        || raw.len() > MAX_EMAIL_BYTES
        || raw != raw.trim()
        || raw.bytes().any(|b| b <= 0x20 || b >= 0x7f)
    {
        return None;
    }
    let lower = raw.to_ascii_lowercase();
    let mut parts = lower.split('@');
    let (Some(local), Some(domain), None) = (parts.next(), parts.next(), parts.next()) else {
        return None;
    };
    if local.is_empty()
        || local.len() > MAX_LOCAL_PART_BYTES
        || local.starts_with('.')
        || local.ends_with('.')
        || local.contains("..")
        || !local
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
    {
        return None;
    }
    if !is_valid_dns_domain(domain) {
        return None;
    }
    Some(lower)
}

/// Normalize a single email address from webhook payloads or DB rows, accepting
/// optional RFC 5322 `"Display Name <addr>"`. Rejects wildcards, whitespace inside
/// the address, control characters, and multiple addresses.
fn normalize_email_address(raw: &str) -> Option<String> {
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 512 {
        return None;
    }
    let candidate = if trimmed.contains('<') || trimmed.contains('>') {
        let open = trimmed.find('<')?;
        let close = trimmed.rfind('>')?;
        if open >= close
            || close + 1 != trimmed.len()
            || trimmed[open + 1..close].contains(['<', '>'])
        {
            return None;
        }
        let prefix = trimmed[..open].trim();
        let quoted_display = prefix.len() >= 2 && prefix.starts_with('"') && prefix.ends_with('"');
        if prefix.contains(['<', '>', ';']) || (!quoted_display && prefix.contains(',')) {
            return None;
        }
        trimmed[open + 1..close].trim()
    } else {
        trimmed
    };
    if candidate.is_empty()
        || candidate.len() > MAX_EMAIL_BYTES
        || candidate.chars().any(char::is_whitespace)
        || candidate.chars().any(|c| {
            matches!(
                c,
                '*' | '?'
                    | ','
                    | ';'
                    | '<'
                    | '>'
                    | '"'
                    | '\''
                    | '\\'
                    | '/'
                    | ':'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '{'
                    | '}'
            )
        })
    {
        return None;
    }
    let lower = candidate.to_ascii_lowercase();
    let mut parts = lower.split('@');
    let (Some(local), Some(domain), None) = (parts.next(), parts.next(), parts.next()) else {
        return None;
    };
    if local.is_empty()
        || local.len() > MAX_LOCAL_PART_BYTES
        || local.starts_with('.')
        || local.ends_with('.')
        || local.contains("..")
        || !is_valid_dns_domain(domain)
    {
        return None;
    }
    Some(lower)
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
        return Err("duplicate header");
    }
    let text = first.to_str().map_err(|_| "invalid header encoding")?;
    Ok(Some(text))
}

fn constant_time_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= std::hint::black_box(a[i] ^ b[i]);
    }
    diff == 0
}

/// Verify Svix webhook headers (`svix-id`, `svix-timestamp` within +/-300s, and
/// `svix-signature` containing one or more space-separated `v1,<base64>` HMAC-SHA256
/// signatures over `{svix-id}.{svix-timestamp}.{raw_body}`) using the base64-decoded
/// secret key BEFORE any JSON parsing occurs.
fn verify_svix_signature(
    secret_bytes: &[u8],
    headers: &HeaderMap,
    raw_body: &[u8],
    now: DateTime<Utc>,
) -> Option<String> {
    let svix_id = single_header(headers, SVIX_ID_HEADER).ok()??;
    if svix_id.is_empty()
        || svix_id.len() > MAX_SVIX_ID_BYTES
        || !svix_id.bytes().all(|b| (0x21..=0x7e).contains(&b))
    {
        return None;
    }

    let svix_timestamp_raw = single_header(headers, SVIX_TIMESTAMP_HEADER).ok()??;
    if svix_timestamp_raw.is_empty()
        || svix_timestamp_raw.len() > 20
        || !svix_timestamp_raw.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let ts_secs: i64 = svix_timestamp_raw.parse().ok()?;
    if ts_secs <= 0 || now.timestamp().abs_diff(ts_secs) > SVIX_TIMESTAMP_TOLERANCE_SECS {
        return None;
    }

    let sig_header = single_header(headers, SVIX_SIGNATURE_HEADER).ok()??;
    if sig_header.is_empty()
        || sig_header.len() > MAX_SVIX_SIGNATURE_HEADER_BYTES
        || sig_header.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return None;
    }

    let mut mac = HmacSha256::new_from_slice(secret_bytes).ok()?;
    mac.update(svix_id.as_bytes());
    mac.update(b".");
    mac.update(svix_timestamp_raw.as_bytes());
    mac.update(b".");
    mac.update(raw_body);
    let expected: [u8; 32] = mac.finalize().into_bytes().into();

    let mut matched = false;
    let mut seen_tokens = 0usize;
    for token in sig_header.split(' ') {
        if token.is_empty() {
            continue;
        }
        seen_tokens += 1;
        if seen_tokens > MAX_SVIX_SIGNATURES {
            return None;
        }
        let Some((version, provided_b64)) = token.split_once(',') else {
            continue;
        };
        if version != "v1" || provided_b64.is_empty() {
            continue;
        }
        if let Ok(decoded) = STANDARD.decode(provided_b64)
            && decoded.len() == 32
        {
            let mut provided = [0u8; 32];
            provided.copy_from_slice(&decoded);
            if constant_time_eq_32(&expected, &provided) {
                matched = true;
            }
        }
    }

    matched.then(|| svix_id.to_owned())
}

fn privacy_html_response(status: StatusCode, html: String, allow_form_self: bool) -> Response {
    let mut resp = (status, Html(html)).into_response();
    let h = resp.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(
        "x-robots-tag",
        HeaderValue::from_static("noindex, nofollow"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    let csp = if allow_form_self {
        "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'; object-src 'none'; base-uri 'none'; form-action 'self'"
    } else {
        "default-src 'none'; frame-ancestors 'none'; object-src 'none'; base-uri 'none'; form-action 'none'"
    };
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(csp),
    );
    resp
}

fn unsubscribe_unavailable_response() -> Response {
    privacy_html_response(
        StatusCode::SERVICE_UNAVAILABLE,
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"referrer\" content=\"no-referrer\"><title>Temporarily Unavailable</title></head><body><main><h1>Temporarily Unavailable</h1><p>Unsubscribe is temporarily unavailable. Please try again shortly.</p></main></body></html>".to_owned(),
        false,
    )
}

fn unsubscribe_invalid_response() -> Response {
    privacy_html_response(
        StatusCode::BAD_REQUEST,
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"referrer\" content=\"no-referrer\"><title>Invalid Link</title></head><body><main><h1>Invalid Unsubscribe Link</h1><p>This unsubscribe link is invalid.</p></main></body></html>".to_owned(),
        false,
    )
}

fn unsubscribe_done_response() -> Response {
    privacy_html_response(
        StatusCode::OK,
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"referrer\" content=\"no-referrer\"><title>Unsubscribed</title></head><body><main><h1>Unsubscribed</h1><p>Your unsubscribe request has been processed.</p></main></body></html>".to_owned(),
        false,
    )
}

/// `GET /unsubscribe/{token}`: read-only confirmation page with zero DB side effects
/// and no existence oracle or PII disclosure.
async fn unsubscribe_confirm_handler(
    State(state): State<ResendEventsState>,
    Path(raw_token): Path<String>,
) -> Response {
    let config = state.config.load();
    if config.unsubscribe_workspaces().is_empty() {
        return unsubscribe_unavailable_response();
    }
    let Some(token) = parse_exact_uuid(&raw_token) else {
        return unsubscribe_invalid_response();
    };
    let canonical = token.hyphenated().to_string();
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><meta name=\"referrer\" content=\"no-referrer\"><title>Unsubscribe</title></head><body><main><h1>Unsubscribe</h1><p>Click the button below to unsubscribe from this newsletter.</p><form method=\"post\" action=\"/unsubscribe/{canonical}\"><input type=\"hidden\" name=\"List-Unsubscribe\" value=\"One-Click\"><button type=\"submit\">Confirm unsubscribe</button></form></main></body></html>"
    );
    privacy_html_response(StatusCode::OK, html, true)
}

/// `POST /unsubscribe/{token}`: RFC 8058 one-click and confirmation-form unsubscribe.
/// Private and idempotent; never leaks existence, workspace, contact, or topic details.
async fn unsubscribe_submit_handler(
    State(state): State<ResendEventsState>,
    Path(raw_token): Path<String>,
    body: Bytes,
) -> Response {
    let config = state.config.load();
    let allowed_workspaces = config.unsubscribe_workspaces();
    if allowed_workspaces.is_empty() {
        return unsubscribe_unavailable_response();
    }
    let Some(token) = parse_exact_uuid(&raw_token) else {
        return unsubscribe_invalid_response();
    };
    if body.len() > MAX_UNSUBSCRIBE_BODY_BYTES || body.contains(&0) {
        return unsubscribe_invalid_response();
    }
    if std::str::from_utf8(&body).is_err() {
        return unsubscribe_invalid_response();
    }

    let target_workspace =
        match resolve_unsubscribe_workspace(&state.db, &allowed_workspaces, token).await {
            Ok(Some(ws)) => ws,
            Ok(None) => return unsubscribe_done_response(),
            Err(_) => return unsubscribe_unavailable_response(),
        };

    match process_one_click_unsubscribe(&state.db, target_workspace, token).await {
        Ok(()) => unsubscribe_done_response(),
        Err(_) => unsubscribe_unavailable_response(),
    }
}

async fn resolve_unsubscribe_workspace(
    db: &PgPool,
    allowed: &BTreeSet<Uuid>,
    token: Uuid,
) -> Result<Option<Uuid>> {
    let mut conn = db.acquire().await?;
    if !has_broadcast_deliveries_table(&mut conn).await? {
        bail!("broadcast_deliveries table is unavailable");
    }
    let owner: Option<Uuid> =
        sqlx::query_scalar("SELECT workspace_id FROM broadcast_deliveries WHERE unsub_token = $1")
            .bind(token)
            .fetch_optional(&mut *conn)
            .await?;
    Ok(owner.filter(|w| allowed.contains(w)))
}

#[derive(sqlx::FromRow)]
struct BroadcastDeliveryRow {
    id: Uuid,
    contact_id: Uuid,
    edition_id: Uuid,
    recipient: String,
    topic: String,
    status: String,
    provider_message_id: Option<String>,
    opened_at: Option<DateTime<Utc>>,
    clicked_at: Option<DateTime<Utc>>,
}

#[derive(sqlx::FromRow)]
struct ContactRow {
    id: Uuid,
    email: String,
    version: i64,
    suppressed: bool,
}

async fn has_broadcast_deliveries_table(t: &mut PgConnection) -> Result<bool> {
    Ok(
        sqlx::query_scalar("SELECT to_regclass('public.broadcast_deliveries') IS NOT NULL")
            .fetch_one(t)
            .await?,
    )
}

async fn system_actor(t: &mut PgConnection, w: Uuid) -> Result<Actor> {
    let find = "SELECT a.id, a.workspace_id, a.name, a.human, a.can_write, a.can_publish, a.send_mode \
                FROM system_actors s \
                JOIN actors a ON a.workspace_id = s.workspace_id AND a.id = s.actor_id \
                WHERE s.workspace_id = $1";
    if let Some(found) = sqlx::query_as::<_, Actor>(find)
        .bind(w)
        .fetch_optional(&mut *t)
        .await?
    {
        return Ok(found);
    }
    let unused = [*Uuid::new_v4().as_bytes(), *Uuid::new_v4().as_bytes()].concat();
    sqlx::query(
        "WITH made AS ( \
            INSERT INTO actors(workspace_id, name, key_hash, enabled) \
            SELECT $1, \
                   'Harksome delivery' || CASE WHEN EXISTS(SELECT 1 FROM actors WHERE workspace_id = $1 AND name = 'Harksome delivery') \
                                            THEN ' ' || gen_random_uuid() ELSE '' END, \
                   $2, false \
            RETURNING id \
         ) \
         INSERT INTO system_actors(workspace_id, actor_id) SELECT $1, id FROM made",
    )
    .bind(w)
    .bind(unused)
    .execute(&mut *t)
    .await?;
    Ok(sqlx::query_as::<_, Actor>(find)
        .bind(w)
        .fetch_one(t)
        .await?)
}

async fn emit_event_id(
    t: &mut PgConnection,
    a: &Actor,
    kind: &str,
    contact: Option<Uuid>,
    detail: Value,
) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "INSERT INTO events(workspace_id, actor_id, kind, contact_id, detail) VALUES($1, $2, $3, $4, $5) RETURNING id",
    )
    .bind(a.workspace_id)
    .bind(a.id)
    .bind(kind)
    .bind(contact)
    .bind(detail)
    .fetch_one(t)
    .await?)
}

async fn active_or_paused_plans_for_stop_reason(
    t: &mut PgConnection,
    workspace_id: Uuid,
    contact_id: Uuid,
    stop_reason: &str,
) -> Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM outreach_plans \
         WHERE workspace_id = $1 AND contact_id = $2 \
           AND status IN ('active', 'paused') \
           AND $3 = ANY(stop_on) \
         ORDER BY id",
    )
    .bind(workspace_id)
    .bind(contact_id)
    .bind(stop_reason)
    .fetch_all(t)
    .await?)
}

async fn process_one_click_unsubscribe(
    db: &PgPool,
    scoped_workspace: Uuid,
    token: Uuid,
) -> Result<()> {
    let mut tx = db.begin().await?;
    if !has_broadcast_deliveries_table(&mut tx).await? {
        bail!("broadcast_deliveries table is unavailable");
    }

    fence(&mut tx, scoped_workspace).await?;

    let delivery = sqlx::query_as::<_, BroadcastDeliveryRow>(
        "SELECT workspace_id, id, contact_id, edition_id, recipient, topic, status, \
                provider_message_id, unsub_token, opened_at, clicked_at \
         FROM broadcast_deliveries \
         WHERE workspace_id = $1 AND unsub_token = $2 \
         FOR UPDATE",
    )
    .bind(scoped_workspace)
    .bind(token)
    .fetch_optional(&mut *tx)
    .await?;

    let Some(delivery) = delivery else {
        tx.commit().await?;
        return Ok(());
    };

    let contact = sqlx::query_as::<_, ContactRow>(
        "SELECT id, email, version, suppressed \
         FROM contacts \
         WHERE workspace_id = $1 AND id = $2 \
         FOR UPDATE",
    )
    .bind(scoped_workspace)
    .bind(delivery.contact_id)
    .fetch_optional(&mut *tx)
    .await?;

    let Some(contact) = contact else {
        tx.commit().await?;
        return Ok(());
    };

    // Recheck exact recipient match against current contact email so stale links
    // from an earlier email address cannot mutate a changed contact address.
    let expected_recipient = normalize_email_address(&delivery.recipient);
    let current_email = normalize_email_address(&contact.email);
    if expected_recipient.is_none() || expected_recipient != current_email {
        tx.commit().await?;
        return Ok(());
    }

    let topic = delivery.topic.trim().to_ascii_lowercase();
    ensure!(
        !topic.is_empty() && topic.len() <= 80 && !topic.chars().any(char::is_control),
        "Invalid broadcast delivery topic"
    );

    let prev_subscribed: Option<bool> = sqlx::query_scalar(
        "SELECT subscribed FROM subscriptions \
         WHERE workspace_id = $1 AND contact_id = $2 AND topic = $3",
    )
    .bind(scoped_workspace)
    .bind(contact.id)
    .bind(&topic)
    .fetch_optional(&mut *tx)
    .await?;

    let has_pending_topic_actions: bool = sqlx::query_scalar(
        "SELECT EXISTS( \
            SELECT 1 FROM actions m \
            JOIN editions e ON e.workspace_id = m.workspace_id AND e.id = m.edition_id \
            WHERE m.workspace_id = $1 AND m.contact_id = $2 AND m.status = 'pending' AND e.topic = $3 \
        )",
    )
    .bind(scoped_workspace)
    .bind(contact.id)
    .bind(&topic)
    .fetch_one(&mut *tx)
    .await?;

    // Respect pending/unknown and preserve bounced/complained/failed/blocked;
    // only accepted/delivered transition to unsubscribed.
    let delivery_needs_status_update = matches!(delivery.status.as_str(), "accepted" | "delivered");
    let live_plans =
        active_or_paused_plans_for_stop_reason(&mut tx, scoped_workspace, contact.id, "opt_out")
            .await?;

    if prev_subscribed == Some(false)
        && !delivery_needs_status_update
        && !has_pending_topic_actions
        && live_plans.is_empty()
    {
        tx.commit().await?;
        return Ok(());
    }

    let sys_actor = system_actor(&mut tx, scoped_workspace).await?;
    let mut cancelled_actions: u64 = 0;

    if prev_subscribed != Some(false) || has_pending_topic_actions {
        let sub_out = newsletters::subscribe(
            &mut tx,
            &sys_actor,
            &json!({
                "contact_id": contact.id,
                "topic": topic,
                "subscribed": false,
                "evidence": "One-click newsletter unsubscribe",
            }),
        )
        .await?;
        cancelled_actions = sub_out["cancelled"].as_u64().unwrap_or(0);
    }

    let final_delivery_status = if delivery_needs_status_update {
        sqlx::query(
            "UPDATE broadcast_deliveries SET status = 'unsubscribed' \
             WHERE workspace_id = $1 AND id = $2",
        )
        .bind(scoped_workspace)
        .bind(delivery.id)
        .execute(&mut *tx)
        .await?;
        "unsubscribed"
    } else {
        delivery.status.as_str()
    };

    if !live_plans.is_empty() {
        campaigns::invalidate(&mut tx, &sys_actor, "contact opted out", live_plans.clone()).await?;
        for &plan_id in &live_plans {
            campaigns::finish(&mut tx, &sys_actor, plan_id, "opt_out").await?;
        }
    }

    event(
        &mut tx,
        &sys_actor,
        "newsletter.unsubscribed",
        Some(contact.id),
        json!({
            "source": "one_click",
            "delivery_id": delivery.id,
            "edition_id": delivery.edition_id,
            "topic": topic,
            "recipient": expected_recipient,
            "delivery_status": final_delivery_status,
            "cancelled_actions": cancelled_actions,
            "stopped_plans": live_plans.len(),
        }),
    )
    .await?;

    tx.commit().await?;
    Ok(())
}

enum SenderMatch {
    Matched,
    NotMatched,
    UnverifiedWorkspace,
}

async fn candidate_authorizes_sender(
    db: &PgPool,
    config: &ResendEventsConfig,
    candidate: &WebhookCandidate<'_>,
    from_addr: &str,
) -> Result<SenderMatch> {
    match candidate.sender {
        CandidateSender::LegacyExact(expected_from) => {
            if from_addr == expected_from {
                Ok(SenderMatch::Matched)
            } else {
                Ok(SenderMatch::NotMatched)
            }
        }
        CandidateSender::Tenant {
            from,
            domain,
            require_verified_domain,
        } => {
            let Some((_, from_domain)) = from_addr.split_once('@') else {
                return Ok(SenderMatch::NotMatched);
            };
            if config
                .platform_domain
                .as_deref()
                .is_some_and(|reserved| reserved.eq_ignore_ascii_case(from_domain))
            {
                return Ok(SenderMatch::NotMatched);
            }
            if require_verified_domain {
                let mut conn = db.acquire().await?;
                let Some(verified) = crate::sender_setup::verified_workspace_sender(
                    &mut conn,
                    candidate.workspace_id,
                )
                .await?
                else {
                    return Ok(SenderMatch::UnverifiedWorkspace);
                };
                if config
                    .platform_domain
                    .as_deref()
                    .is_some_and(|reserved| reserved.eq_ignore_ascii_case(&verified.domain))
                {
                    return Ok(SenderMatch::UnverifiedWorkspace);
                }
                let claimed_elsewhere = config.tenants.iter().any(|(&other_ws, other)| {
                    other_ws != candidate.workspace_id
                        && other
                            .domain
                            .as_deref()
                            .or_else(|| {
                                other
                                    .from
                                    .as_deref()
                                    .and_then(|addr| addr.split_once('@').map(|(_, dom)| dom))
                            })
                            .is_some_and(|claimed| claimed.eq_ignore_ascii_case(&verified.domain))
                });
                if claimed_elsewhere {
                    return Ok(SenderMatch::UnverifiedWorkspace);
                }
                if domain.is_some_and(|pinned| !pinned.eq_ignore_ascii_case(&verified.domain)) {
                    return Ok(SenderMatch::UnverifiedWorkspace);
                }
                if from.is_some_and(|pinned| !pinned.eq_ignore_ascii_case(&verified.from_address)) {
                    return Ok(SenderMatch::UnverifiedWorkspace);
                }
                let matched = match from {
                    Some(pinned_from) => from_addr.eq_ignore_ascii_case(pinned_from),
                    None => from_domain.eq_ignore_ascii_case(&verified.domain),
                };
                Ok(if matched {
                    SenderMatch::Matched
                } else {
                    SenderMatch::NotMatched
                })
            } else if let Some(pinned_from) = from {
                Ok(if from_addr.eq_ignore_ascii_case(pinned_from) {
                    SenderMatch::Matched
                } else {
                    SenderMatch::NotMatched
                })
            } else {
                Ok(SenderMatch::UnverifiedWorkspace)
            }
        }
    }
}

enum ParsedEnvelope {
    Ignored,
    Email {
        root: serde_json::Map<String, Value>,
        event_type: String,
        from_addr: String,
    },
}

fn parse_resend_envelope(raw_body: &[u8]) -> std::result::Result<ParsedEnvelope, &'static str> {
    if raw_body.contains(&0) {
        return Err("Invalid NUL byte in payload");
    }
    let raw: Value = serde_json::from_slice(raw_body).map_err(|_| "Malformed JSON payload")?;
    if json_contains_nul(&raw) {
        return Err("Invalid NUL character in payload");
    }
    let Value::Object(root) = raw else {
        return Err("Payload must be a JSON object");
    };

    let event_type = non_empty_str(root.get("type"), 64)
        .ok_or("Missing Resend event type")?
        .to_owned();
    if !event_type.starts_with("email.") {
        return Ok(ParsedEnvelope::Ignored);
    }

    let data = root
        .get("data")
        .and_then(Value::as_object)
        .ok_or("Missing Resend data object")?;
    let from_raw = non_empty_str(data.get("from"), 512).ok_or("Missing Resend data.from")?;
    let Some(from_addr) = normalize_email_address(from_raw) else {
        return Ok(ParsedEnvelope::Ignored);
    };

    Ok(ParsedEnvelope::Email {
        root,
        event_type,
        from_addr,
    })
}

/// `POST /webhooks/resend`: Svix-signed webhook endpoint for Resend email feedback events.
/// Supports both legacy single-workspace configuration and multi-tenant workspace routing.
async fn resend_webhook_handler(
    State(state): State<ResendEventsState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let config = state.config.load();
    let candidates = config.webhook_candidates();
    if candidates.is_empty() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "Resend event webhook is disabled"})),
        )
            .into_response();
    }
    if body.len() > MAX_WEBHOOK_BODY_BYTES {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({"error": "Payload too large"})),
        )
            .into_response();
    }

    let now = Utc::now();
    let mut verified_candidates = Vec::new();
    let mut verified_svix_id: Option<String> = None;
    for cand in candidates {
        if let Some(svix_id) = verify_svix_signature(cand.secret, &headers, &body, now) {
            if verified_svix_id.is_none() {
                verified_svix_id = Some(svix_id);
            }
            verified_candidates.push(cand);
        }
    }
    let Some(svix_id) = verified_svix_id else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "Webhook authentication failed"})),
        )
            .into_response();
    };

    let (root, event_type, from_addr) = match parse_resend_envelope(&body) {
        Ok(ParsedEnvelope::Ignored) => {
            return (
                StatusCode::OK,
                Json(json!({"ok": true, "outcome": "ignored"})),
            )
                .into_response();
        }
        Ok(ParsedEnvelope::Email {
            root,
            event_type,
            from_addr,
        }) => (root, event_type, from_addr),
        Err(msg) => {
            return (StatusCode::BAD_REQUEST, Json(json!({"error": msg}))).into_response();
        }
    };

    let mut matched_workspaces = Vec::new();
    for cand in &verified_candidates {
        match candidate_authorizes_sender(&state.db, &config, cand, &from_addr).await {
            Ok(SenderMatch::Matched) => matched_workspaces.push(cand.workspace_id),
            Ok(SenderMatch::NotMatched | SenderMatch::UnverifiedWorkspace) => {}
            Err(_) => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({"error": "Temporary persistence error"})),
                )
                    .into_response();
            }
        }
    }

    if matched_workspaces.len() != 1 {
        return (
            StatusCode::OK,
            Json(json!({"ok": true, "outcome": "ignored"})),
        )
            .into_response();
    }
    let scoped_workspace = matched_workspaces[0];

    let event = match parse_resend_event_details(svix_id, &root, &event_type, now) {
        Ok(ev) => ev,
        Err(msg) => {
            return (StatusCode::BAD_REQUEST, Json(json!({"error": msg}))).into_response();
        }
    };

    match ingest_resend_event(&state.db, scoped_workspace, event).await {
        Ok(outcome) => (
            StatusCode::OK,
            Json(json!({"ok": true, "outcome": outcome.as_str()})),
        )
            .into_response(),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "Temporary persistence error"})),
        )
            .into_response(),
    }
}

/// `POST /webhooks/resend/{workspace_id}`: explicit workspace-pinned Svix webhook endpoint.
/// Fails closed when the workspace is unknown, unconfigured, unverified, or signature mismatches.
async fn resend_workspace_webhook_handler(
    State(state): State<ResendEventsState>,
    Path(raw_workspace_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(target_workspace) = parse_exact_uuid(&raw_workspace_id) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "Invalid workspace identifier"})),
        )
            .into_response();
    };

    let config = state.config.load();
    let Some(candidate) = config.webhook_candidate_for(target_workspace) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "Resend event webhook is disabled for this workspace"})),
        )
            .into_response();
    };

    if body.len() > MAX_WEBHOOK_BODY_BYTES {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({"error": "Payload too large"})),
        )
            .into_response();
    }

    let now = Utc::now();
    let Some(svix_id) = verify_svix_signature(candidate.secret, &headers, &body, now) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "Webhook authentication failed"})),
        )
            .into_response();
    };

    let (root, event_type, from_addr) = match parse_resend_envelope(&body) {
        Ok(ParsedEnvelope::Ignored) => {
            return (
                StatusCode::OK,
                Json(json!({"ok": true, "outcome": "ignored"})),
            )
                .into_response();
        }
        Ok(ParsedEnvelope::Email {
            root,
            event_type,
            from_addr,
        }) => (root, event_type, from_addr),
        Err(msg) => {
            return (StatusCode::BAD_REQUEST, Json(json!({"error": msg}))).into_response();
        }
    };

    match candidate_authorizes_sender(&state.db, &config, &candidate, &from_addr).await {
        Ok(SenderMatch::Matched) => {}
        Ok(SenderMatch::UnverifiedWorkspace) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "Workspace sending domain is not verified"})),
            )
                .into_response();
        }
        Ok(SenderMatch::NotMatched) => {
            return (
                StatusCode::OK,
                Json(json!({"ok": true, "outcome": "ignored"})),
            )
                .into_response();
        }
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "Temporary persistence error"})),
            )
                .into_response();
        }
    }

    let event = match parse_resend_event_details(svix_id, &root, &event_type, now) {
        Ok(ev) => ev,
        Err(msg) => {
            return (StatusCode::BAD_REQUEST, Json(json!({"error": msg}))).into_response();
        }
    };

    match ingest_resend_event(&state.db, target_workspace, event).await {
        Ok(outcome) => (
            StatusCode::OK,
            Json(json!({"ok": true, "outcome": outcome.as_str()})),
        )
            .into_response(),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "Temporary persistence error"})),
        )
            .into_response(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WebhookOutcome {
    Processed,
    Duplicate,
    Unmatched,
    Ignored,
}

impl WebhookOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Processed => "processed",
            Self::Duplicate => "duplicate",
            Self::Unmatched => "unmatched",
            Self::Ignored => "ignored",
        }
    }

    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Processed, _) | (_, Self::Processed) => Self::Processed,
            (Self::Unmatched, _) | (_, Self::Unmatched) => Self::Unmatched,
            (Self::Ignored, _) | (_, Self::Ignored) => Self::Ignored,
            (Self::Duplicate, Self::Duplicate) => Self::Duplicate,
        }
    }
}

#[derive(Debug)]
enum TagParse<T> {
    Absent,
    Valid(T),
    Invalid,
}

#[derive(Debug)]
enum ResendEventKind {
    Delivered,
    Bounced {
        bounce_type: String,
        bounce_subtype: Option<String>,
        bounce_message: Option<String>,
        hard_bounce: bool,
    },
    Complained {
        complaint_feedback_type: Option<String>,
        is_not_spam: bool,
    },
    Opened,
    Clicked {
        link: Option<String>,
    },
    DeliveryDelayed,
    Failed {
        reason: Option<String>,
    },
    Suppressed {
        suppression_type: Option<String>,
        message: Option<String>,
    },
    Ignored(String),
}

impl ResendEventKind {
    fn label(&self) -> &str {
        match self {
            Self::Delivered => "email.delivered",
            Self::Bounced { .. } => "email.bounced",
            Self::Complained { .. } => "email.complained",
            Self::Opened => "email.opened",
            Self::Clicked { .. } => "email.clicked",
            Self::DeliveryDelayed => "email.delivery_delayed",
            Self::Failed { .. } => "email.failed",
            Self::Suppressed { .. } => "email.suppressed",
            Self::Ignored(s) => s.as_str(),
        }
    }
}

#[derive(Debug)]
struct ParsedResendEvent {
    svix_id: String,
    kind: ResendEventKind,
    provider_message_id: String,
    tag_delivery_id: TagParse<Uuid>,
    tag_workspace_id: TagParse<Uuid>,
    tag_edition_id: TagParse<Uuid>,
    recipients: Vec<String>,
    occurred_at: DateTime<Utc>,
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

fn non_empty_str(value: Option<&Value>, max_bytes: usize) -> Option<&str> {
    let s = value?.as_str()?.trim();
    if s.is_empty() || s.len() > max_bytes || s.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    Some(s)
}

fn sanitize_diagnostic_text(value: Option<&Value>, max_bytes: usize) -> Option<String> {
    let raw = value?.as_str()?;
    if raw
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\r' | '\n' | '\t'))
    {
        return None;
    }
    let mut cleaned = String::with_capacity(raw.len().min(max_bytes));
    let mut prev_space = true;
    for ch in raw.chars() {
        if matches!(ch, '\r' | '\n' | '\t' | ' ') {
            if !prev_space {
                if cleaned.len() >= max_bytes {
                    break;
                }
                cleaned.push(' ');
                prev_space = true;
            }
        } else {
            if cleaned.len() + ch.len_utf8() > max_bytes {
                break;
            }
            cleaned.push(ch);
            prev_space = false;
        }
    }
    let trimmed = cleaned.trim_end();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_owned())
}

fn parse_resend_timestamp(raw: &str) -> std::result::Result<DateTime<Utc>, &'static str> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Ok(dt.with_timezone(&Utc));
    }
    // Resend's `data.created_at` sometimes uses PostgreSQL-style UTC offsets such as
    // `"2026-12-28 11:59:55.894719+00"` or `"2026-12-28 11:59:55+00"`.
    if raw.is_ascii() && raw.len() >= 22 && raw.as_bytes()[10] == b' ' {
        let mut normalized = String::with_capacity(raw.len() + 3);
        normalized.push_str(&raw[..10]);
        normalized.push('T');
        normalized.push_str(&raw[11..]);
        let bytes = normalized.as_bytes();
        if bytes.len() >= 3
            && matches!(bytes[bytes.len() - 3], b'+' | b'-')
            && bytes[bytes.len() - 2].is_ascii_digit()
            && bytes[bytes.len() - 1].is_ascii_digit()
        {
            normalized.push_str(":00");
        }
        if let Ok(dt) = DateTime::parse_from_rfc3339(&normalized) {
            return Ok(dt.with_timezone(&Utc));
        }
    }
    Err("Invalid RFC 3339 timestamp")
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
    let Some(s) = v.as_str() else {
        return Err("Invalid timestamp field");
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    Ok(Some(parse_resend_timestamp(trimmed)?))
}

fn parse_uuid_tag(tags: Option<&serde_json::Map<String, Value>>, key: &str) -> TagParse<Uuid> {
    let Some(tags) = tags else {
        return TagParse::Absent;
    };
    let Some(val) = tags.get(key) else {
        return TagParse::Absent;
    };
    if val.is_null() {
        return TagParse::Absent;
    }
    match val.as_str().and_then(|s| parse_exact_uuid(s.trim())) {
        Some(u) => TagParse::Valid(u),
        None => TagParse::Invalid,
    }
}

fn collect_email_array(value: Option<&Value>) -> std::result::Result<Vec<String>, &'static str> {
    let Some(v) = value else {
        return Ok(Vec::new());
    };
    if v.is_null() {
        return Ok(Vec::new());
    }
    let Some(arr) = v.as_array() else {
        return Err("Expected email array in data.to");
    };
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for item in arr {
        let raw = item
            .as_str()
            .ok_or("Expected email string in recipient list")?;
        let norm = normalize_email_address(raw).ok_or("Invalid email address in recipient list")?;
        if seen.insert(norm.clone()) {
            out.push(norm);
        }
    }
    Ok(out)
}

/// Sanitize a clicked link for event storage: remove query/fragment, redact any
/// `/unsubscribe/<token>` segment so tokens never leak into events, and bound length.
fn sanitize_click_link(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let cleaned: String = if let Ok(mut parsed) = Url::parse(trimmed) {
        if !matches!(parsed.scheme(), "http" | "https") {
            return None;
        }
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        parsed.set_query(None);
        parsed.set_fragment(None);
        let redacted_path = redact_unsubscribe_path(parsed.path());
        parsed.set_path(&redacted_path);
        parsed.into()
    } else {
        return None;
    };
    Some(truncate_utf8(&cleaned, MAX_LINK_BYTES))
}

fn redact_unsubscribe_path(path: &str) -> String {
    let mut out = Vec::new();
    let mut redact_next = false;
    for segment in path.split('/') {
        if redact_next && !segment.is_empty() {
            out.push("[redacted]");
            redact_next = false;
        } else {
            if segment.eq_ignore_ascii_case("unsubscribe") {
                redact_next = true;
            }
            out.push(segment);
        }
    }
    out.join("/")
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

fn parse_resend_event_details(
    svix_id: String,
    root: &serde_json::Map<String, Value>,
    event_type_raw: &str,
    now: DateTime<Utc>,
) -> std::result::Result<ParsedResendEvent, &'static str> {
    let data = root
        .get("data")
        .and_then(Value::as_object)
        .ok_or("Missing Resend data object")?;
    let top_created_at = parse_optional_timestamp(root.get("created_at"))?;
    let provider_message_id = non_empty_str(data.get("email_id"), 256)
        .ok_or("Missing Resend data.email_id")?
        .to_owned();
    let data_created_at = parse_optional_timestamp(data.get("created_at"))?;
    let recipients = collect_email_array(data.get("to"))?;

    let tags = match data.get("tags") {
        None | Some(Value::Null) => None,
        Some(Value::Object(map)) => Some(map),
        Some(_) => return Err("Invalid Resend data.tags object"),
    };
    let tag_delivery_id = parse_uuid_tag(tags, "comet_delivery_id");
    let tag_workspace_id = parse_uuid_tag(tags, "comet_workspace_id");
    let tag_edition_id = parse_uuid_tag(tags, "comet_edition_id");

    let (kind, event_time) = match event_type_raw {
        "email.delivered" => {
            if recipients.is_empty() {
                return Err("Missing Resend data.to recipients");
            }
            (ResendEventKind::Delivered, None)
        }
        "email.bounced" => {
            if recipients.is_empty() {
                return Err("Missing Resend data.to recipients");
            }
            let bounce = data
                .get("bounce")
                .and_then(Value::as_object)
                .ok_or("Missing Resend data.bounce object")?;
            let bounce_type = non_empty_str(bounce.get("type"), 64)
                .ok_or("Missing Resend data.bounce.type")?
                .to_owned();
            let bounce_subtype = non_empty_str(bounce.get("subType"), 64)
                .or_else(|| non_empty_str(bounce.get("sub_type"), 64))
                .map(str::to_owned);
            let bounce_message =
                sanitize_diagnostic_text(bounce.get("message"), MAX_DIAGNOSTIC_BYTES);
            let hard_bounce = bounce_type.eq_ignore_ascii_case("permanent");
            (
                ResendEventKind::Bounced {
                    bounce_type,
                    bounce_subtype,
                    bounce_message,
                    hard_bounce,
                },
                None,
            )
        }
        "email.complained" => {
            if recipients.is_empty() {
                return Err("Missing Resend data.to recipients");
            }
            let complaint = match data.get("complaint") {
                None | Some(Value::Null) => None,
                Some(Value::Object(obj)) => Some(obj),
                Some(_) => return Err("Invalid Resend data.complaint object"),
            };
            let complaint_feedback_type = complaint.and_then(|c| {
                non_empty_str(c.get("complaintFeedbackType"), 64)
                    .or_else(|| non_empty_str(c.get("feedbackType"), 64))
                    .or_else(|| non_empty_str(c.get("type"), 64))
                    .map(str::to_owned)
            });
            let is_not_spam = complaint_feedback_type
                .as_deref()
                .is_some_and(|t| t.eq_ignore_ascii_case("not-spam"));
            (
                ResendEventKind::Complained {
                    complaint_feedback_type,
                    is_not_spam,
                },
                None,
            )
        }
        "email.opened" => {
            if recipients.is_empty() {
                return Err("Missing Resend data.to recipients");
            }
            let open_ts = match data.get("open") {
                None | Some(Value::Null) => None,
                Some(Value::Object(obj)) => parse_optional_timestamp(obj.get("timestamp"))?,
                Some(_) => return Err("Invalid Resend data.open object"),
            };
            (ResendEventKind::Opened, open_ts)
        }
        "email.clicked" => {
            if recipients.is_empty() {
                return Err("Missing Resend data.to recipients");
            }
            let (click_ts, link) = match data.get("click") {
                None | Some(Value::Null) => (None, None),
                Some(Value::Object(click)) => {
                    let ts = parse_optional_timestamp(click.get("timestamp"))?;
                    let link = click
                        .get("link")
                        .and_then(Value::as_str)
                        .and_then(sanitize_click_link);
                    (ts, link)
                }
                Some(_) => return Err("Invalid Resend data.click object"),
            };
            (ResendEventKind::Clicked { link }, click_ts)
        }
        "email.delivery_delayed" => {
            if recipients.is_empty() {
                return Err("Missing Resend data.to recipients");
            }
            (ResendEventKind::DeliveryDelayed, None)
        }
        "email.failed" => {
            if recipients.is_empty() {
                return Err("Missing Resend data.to recipients");
            }
            let reason = match data.get("failed") {
                None | Some(Value::Null) => None,
                Some(Value::Object(obj)) => {
                    sanitize_diagnostic_text(obj.get("reason"), MAX_DIAGNOSTIC_BYTES)
                }
                Some(_) => return Err("Invalid Resend data.failed object"),
            };
            (ResendEventKind::Failed { reason }, None)
        }
        "email.suppressed" => {
            if recipients.is_empty() {
                return Err("Missing Resend data.to recipients");
            }
            let (suppression_type, message) = match data.get("suppressed") {
                None | Some(Value::Null) => (None, None),
                Some(Value::Object(obj)) => (
                    non_empty_str(obj.get("type"), 64).map(str::to_owned),
                    sanitize_diagnostic_text(obj.get("message"), MAX_DIAGNOSTIC_BYTES),
                ),
                Some(_) => return Err("Invalid Resend data.suppressed object"),
            };
            (
                ResendEventKind::Suppressed {
                    suppression_type,
                    message,
                },
                None,
            )
        }
        other => (ResendEventKind::Ignored(other.to_owned()), None),
    };

    let occurred_at = event_time
        .or(top_created_at)
        .or(data_created_at)
        .unwrap_or(now);

    Ok(ParsedResendEvent {
        svix_id,
        kind,
        provider_message_id,
        tag_delivery_id,
        tag_workspace_id,
        tag_edition_id,
        recipients,
        occurred_at,
    })
}

fn bound_key(prefix: &str, raw: &str) -> String {
    let combined = format!("{prefix}:{raw}");
    if combined.len() <= 240 {
        combined
    } else {
        format!(
            "{prefix}:sha256:{}",
            hex::encode(Sha256::digest(raw.as_bytes()))
        )
    }
}

fn recipient_dedup_key(
    workspace_id: Uuid,
    ev: &ParsedResendEvent,
    recipient: Option<&str>,
) -> String {
    let rec = recipient.unwrap_or("*");
    bound_key("svix", &format!("{workspace_id}:{}:{rec}", ev.svix_id))
}

fn recipient_semantic_key(
    ev: &ParsedResendEvent,
    workspace_id: Uuid,
    recipient: &str,
) -> Option<String> {
    let raw = match &ev.kind {
        ResendEventKind::Delivered => format!(
            "delivered:{workspace_id}:{}:{recipient}",
            ev.provider_message_id
        ),
        ResendEventKind::Bounced {
            bounce_type,
            bounce_subtype,
            ..
        } => format!(
            "bounced:{workspace_id}:{}:{recipient}:{bounce_type}:{}:{}",
            ev.provider_message_id,
            bounce_subtype.as_deref().unwrap_or(""),
            ev.occurred_at.timestamp_millis()
        ),
        ResendEventKind::Complained {
            complaint_feedback_type,
            ..
        } => format!(
            "complained:{workspace_id}:{}:{recipient}:{}:{}",
            ev.provider_message_id,
            complaint_feedback_type.as_deref().unwrap_or(""),
            ev.occurred_at.timestamp_millis()
        ),
        ResendEventKind::Opened => format!(
            "opened:{workspace_id}:{}:{recipient}:{}",
            ev.provider_message_id,
            ev.occurred_at.timestamp_millis()
        ),
        ResendEventKind::Clicked { link } => {
            let link_hash = link
                .as_deref()
                .map(|l| hex::encode(Sha256::digest(l.as_bytes()))[..16].to_owned())
                .unwrap_or_else(|| "none".to_owned());
            format!(
                "clicked:{workspace_id}:{}:{recipient}:{}:{link_hash}",
                ev.provider_message_id,
                ev.occurred_at.timestamp_millis()
            )
        }
        ResendEventKind::DeliveryDelayed => format!(
            "delivery_delayed:{workspace_id}:{}:{recipient}:{}",
            ev.provider_message_id,
            ev.occurred_at.timestamp_millis()
        ),
        ResendEventKind::Failed { .. } => format!(
            "failed:{workspace_id}:{}:{recipient}",
            ev.provider_message_id
        ),
        ResendEventKind::Suppressed { .. } => format!(
            "suppressed:{workspace_id}:{}:{recipient}",
            ev.provider_message_id
        ),
        ResendEventKind::Ignored(_) => return None,
    };
    Some(bound_key("resend", &raw))
}

async fn ingest_resend_event(
    db: &PgPool,
    scoped_workspace: Uuid,
    ev: ParsedResendEvent,
) -> Result<WebhookOutcome> {
    // A team webhook also receives mail sent by other applications. Acknowledge
    // unrelated events without storing their recipient or emitting CRM activity.
    if matches!(ev.kind, ResendEventKind::Ignored(_))
        || matches!(ev.tag_workspace_id, TagParse::Invalid)
        || matches!(ev.tag_workspace_id, TagParse::Valid(w) if w != scoped_workspace)
    {
        return Ok(WebhookOutcome::Ignored);
    }
    // The delivery tag is available even if feedback beats the send response.
    // With no tag, only a provider ID already linked to this workspace is in scope.
    if matches!(ev.tag_delivery_id, TagParse::Absent) {
        let known: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM broadcast_deliveries WHERE workspace_id=$1 AND provider_message_id=$2)",
        )
        .bind(scoped_workspace)
        .bind(&ev.provider_message_id)
        .fetch_one(db)
        .await?;
        if !known {
            return Ok(WebhookOutcome::Ignored);
        }
    }
    let mut aggregate = WebhookOutcome::Duplicate;
    for recipient in &ev.recipients {
        let single =
            ingest_resend_event_for_recipient(db, scoped_workspace, &ev, recipient).await?;
        aggregate = aggregate.merge(single);
    }
    Ok(aggregate)
}

enum DeliveryCorrelation {
    Matched(BroadcastDeliveryRow),
    OutOfWorkspace,
    Conflict(&'static str),
    Unmatched(&'static str),
}

async fn correlate_delivery(
    t: &mut PgConnection,
    scoped_workspace: Uuid,
    ev: &ParsedResendEvent,
    recipient: &str,
) -> Result<DeliveryCorrelation> {
    if !has_broadcast_deliveries_table(&mut *t).await? {
        return Ok(DeliveryCorrelation::Unmatched(
            "broadcast_deliveries table unavailable",
        ));
    }

    let tag_edition = match ev.tag_edition_id {
        TagParse::Absent => None,
        TagParse::Valid(e) => Some(e),
        TagParse::Invalid => {
            return Ok(DeliveryCorrelation::Conflict(
                "invalid comet_edition_id tag",
            ));
        }
    };

    match ev.tag_delivery_id {
        TagParse::Invalid => Ok(DeliveryCorrelation::Conflict(
            "invalid comet_delivery_id tag",
        )),
        TagParse::Valid(delivery_id) => {
            let row = sqlx::query_as::<_, BroadcastDeliveryRow>(
                "SELECT workspace_id, id, contact_id, edition_id, recipient, topic, status, \
                        provider_message_id, unsub_token, opened_at, clicked_at \
                 FROM broadcast_deliveries \
                 WHERE workspace_id = $1 AND id = $2 \
                 FOR UPDATE",
            )
            .bind(scoped_workspace)
            .bind(delivery_id)
            .fetch_optional(&mut *t)
            .await?;

            let Some(row) = row else {
                let in_other_workspace: bool = sqlx::query_scalar(
                    "SELECT EXISTS( \
                        SELECT 1 FROM broadcast_deliveries \
                        WHERE id = $1 AND workspace_id <> $2 \
                    )",
                )
                .bind(delivery_id)
                .bind(scoped_workspace)
                .fetch_one(&mut *t)
                .await?;
                if in_other_workspace {
                    return Ok(DeliveryCorrelation::OutOfWorkspace);
                }
                return Ok(DeliveryCorrelation::Unmatched(
                    "comet_delivery_id not found",
                ));
            };

            if let Some(ref existing_mid) = row.provider_message_id
                && existing_mid != &ev.provider_message_id
            {
                return Ok(DeliveryCorrelation::Conflict(
                    "provider_message_id mismatch",
                ));
            }
            if let Some(ed) = tag_edition
                && ed != row.edition_id
            {
                return Ok(DeliveryCorrelation::Conflict("comet_edition_id mismatch"));
            }
            if normalize_email_address(&row.recipient).as_deref() != Some(recipient) {
                return Ok(DeliveryCorrelation::Conflict("recipient mismatch"));
            }
            if row.provider_message_id.is_none() {
                let claimed_elsewhere: bool = sqlx::query_scalar(
                    "SELECT EXISTS( \
                        SELECT 1 FROM broadcast_deliveries \
                        WHERE workspace_id = $1 AND provider_message_id = $2 AND id <> $3 \
                    )",
                )
                .bind(scoped_workspace)
                .bind(&ev.provider_message_id)
                .bind(row.id)
                .fetch_one(&mut *t)
                .await?;
                if claimed_elsewhere {
                    return Ok(DeliveryCorrelation::Conflict(
                        "provider_message_id belongs to another delivery",
                    ));
                }
            }
            Ok(DeliveryCorrelation::Matched(row))
        }
        TagParse::Absent => {
            let rows = sqlx::query_as::<_, BroadcastDeliveryRow>(
                "SELECT workspace_id, id, contact_id, edition_id, recipient, topic, status, \
                        provider_message_id, unsub_token, opened_at, clicked_at \
                 FROM broadcast_deliveries \
                 WHERE workspace_id = $1 AND provider_message_id = $2 \
                 FOR UPDATE",
            )
            .bind(scoped_workspace)
            .bind(&ev.provider_message_id)
            .fetch_all(&mut *t)
            .await?;

            if rows.is_empty() {
                let in_other_workspace: bool = sqlx::query_scalar(
                    "SELECT EXISTS( \
                        SELECT 1 FROM broadcast_deliveries \
                        WHERE provider_message_id = $1 AND workspace_id <> $2 \
                    )",
                )
                .bind(&ev.provider_message_id)
                .bind(scoped_workspace)
                .fetch_one(&mut *t)
                .await?;
                if in_other_workspace {
                    return Ok(DeliveryCorrelation::OutOfWorkspace);
                }
                return Ok(DeliveryCorrelation::Unmatched(
                    "provider_message_id not found",
                ));
            }
            let mut matching = rows.into_iter().filter(|r| {
                normalize_email_address(&r.recipient).as_deref() == Some(recipient)
                    && tag_edition.is_none_or(|ed| ed == r.edition_id)
            });

            match (matching.next(), matching.next()) {
                (Some(only), None) => Ok(DeliveryCorrelation::Matched(only)),
                (None, _) => Ok(DeliveryCorrelation::Conflict(
                    "provider_message_id recipient or edition mismatch",
                )),
                (Some(_), Some(_)) => Ok(DeliveryCorrelation::Conflict(
                    "ambiguous provider_message_id match",
                )),
            }
        }
    }
}

struct SuppressionRecord<'a> {
    workspace_id: Uuid,
    email: &'a str,
    reason: &'a str,
    contact_id: Option<Uuid>,
    delivery_id: Uuid,
    provider_message_id: &'a str,
    feedback_id: Option<&'a str>,
    bounce_type: Option<&'a str>,
    bounce_subtype: Option<&'a str>,
    complaint_feedback_type: Option<&'a str>,
    occurred_at: DateTime<Utc>,
}

async fn upsert_suppression(t: &mut PgConnection, rec: &SuppressionRecord<'_>) -> Result<()> {
    sqlx::query(
        "INSERT INTO ses_suppressions( \
            workspace_id, email, reason, contact_id, delivery_id, provider_message_id, \
            feedback_id, bounce_type, bounce_subtype, complaint_feedback_type, occurred_at \
         ) \
         VALUES($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) \
         ON CONFLICT (workspace_id, email) DO UPDATE SET \
            reason = CASE WHEN ses_suppressions.reason = 'complaint' OR EXCLUDED.reason = 'complaint' \
                          THEN 'complaint' ELSE EXCLUDED.reason END, \
            contact_id = coalesce(EXCLUDED.contact_id, ses_suppressions.contact_id), \
            delivery_id = EXCLUDED.delivery_id, \
            provider_message_id = EXCLUDED.provider_message_id, \
            feedback_id = coalesce(EXCLUDED.feedback_id, ses_suppressions.feedback_id), \
            bounce_type = coalesce(EXCLUDED.bounce_type, ses_suppressions.bounce_type), \
            bounce_subtype = coalesce(EXCLUDED.bounce_subtype, ses_suppressions.bounce_subtype), \
            complaint_feedback_type = coalesce(EXCLUDED.complaint_feedback_type, ses_suppressions.complaint_feedback_type), \
            occurred_at = GREATEST(ses_suppressions.occurred_at, EXCLUDED.occurred_at), \
            updated_at = now()",
    )
    .bind(rec.workspace_id)
    .bind(rec.email)
    .bind(rec.reason)
    .bind(rec.contact_id)
    .bind(rec.delivery_id)
    .bind(rec.provider_message_id)
    .bind(rec.feedback_id)
    .bind(rec.bounce_type)
    .bind(rec.bounce_subtype)
    .bind(rec.complaint_feedback_type)
    .bind(rec.occurred_at)
    .execute(t)
    .await?;
    Ok(())
}

async fn apply_global_suppression_to_contact(
    t: &mut PgConnection,
    sys_actor: &Actor,
    contact: &ContactRow,
    delivery: &BroadcastDeliveryRow,
    recipient: &str,
    reason: &str,
    evidence: &str,
) -> Result<()> {
    let w = sys_actor.workspace_id;
    let newly_suppressed = !contact.suppressed;
    let new_version = if newly_suppressed {
        sqlx::query_scalar::<_, i64>(
            "UPDATE contacts SET suppressed = true, version = version + 1, updated_at = now() \
             WHERE workspace_id = $1 AND id = $2 RETURNING version",
        )
        .bind(w)
        .bind(contact.id)
        .fetch_one(&mut *t)
        .await?
    } else {
        contact.version
    };

    // Cancel all pending actions (leaving unknown/dispatching/sent intact) and invalidate live approvals.
    cancel_pending(t, sys_actor, Some(contact.id), None).await?;

    // Opt out the delivery topic and any other currently subscribed topics (never opt in).
    let delivery_topic = delivery.topic.trim().to_ascii_lowercase();
    let mut topics_to_opt_out = BTreeSet::new();
    if !delivery_topic.is_empty()
        && delivery_topic.len() <= 80
        && !delivery_topic.chars().any(char::is_control)
    {
        let prev: Option<bool> = sqlx::query_scalar(
            "SELECT subscribed FROM subscriptions \
             WHERE workspace_id = $1 AND contact_id = $2 AND topic = $3",
        )
        .bind(w)
        .bind(contact.id)
        .bind(&delivery_topic)
        .fetch_optional(&mut *t)
        .await?;
        if prev != Some(false) {
            topics_to_opt_out.insert(delivery_topic);
        }
    }

    let other_active_topics: Vec<String> = sqlx::query_scalar(
        "SELECT topic FROM subscriptions \
         WHERE workspace_id = $1 AND contact_id = $2 AND subscribed \
         ORDER BY topic",
    )
    .bind(w)
    .bind(contact.id)
    .fetch_all(&mut *t)
    .await?;
    for topic in other_active_topics {
        topics_to_opt_out.insert(topic);
    }

    for topic in topics_to_opt_out {
        newsletters::subscribe(
            t,
            sys_actor,
            &json!({
                "contact_id": contact.id,
                "topic": topic,
                "subscribed": false,
                "evidence": evidence,
            }),
        )
        .await?;
    }

    // Stop active/paused outreach plans using CRM's campaigns::finish helper.
    let live_plans = active_or_paused_plans_for_stop_reason(t, w, contact.id, "suppressed").await?;
    for plan_id in live_plans {
        campaigns::finish(t, sys_actor, plan_id, "suppressed").await?;
    }

    if newly_suppressed {
        event(
            t,
            sys_actor,
            "contact.suppressed",
            Some(contact.id),
            json!({
                "source": "resend",
                "reason": reason,
                "delivery_id": delivery.id,
                "edition_id": delivery.edition_id,
                "recipient": recipient,
                "version": new_version,
            }),
        )
        .await?;
    }

    Ok(())
}

async fn ingest_resend_event_for_recipient(
    db: &PgPool,
    scoped_workspace: Uuid,
    ev: &ParsedResendEvent,
    recipient: &str,
) -> Result<WebhookOutcome> {
    let dedup_key = recipient_dedup_key(scoped_workspace, ev, Some(recipient));
    let semantic_key = recipient_semantic_key(ev, scoped_workspace, recipient);

    let mut tx = db.begin().await?;
    fence(&mut tx, scoped_workspace).await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, $2))")
        .bind(&dedup_key)
        .bind(DEDUP_ADVISORY_LOCK_SEED)
        .execute(&mut *tx)
        .await?;

    let existing_row: Option<(Uuid, String)> =
        sqlx::query_as("SELECT id, outcome FROM ses_events WHERE dedup_key = $1")
            .bind(&dedup_key)
            .fetch_optional(&mut *tx)
            .await?;

    if let Some((_, ref prev_outcome)) = existing_row
        && prev_outcome != "unmatched"
    {
        tx.commit().await?;
        return Ok(WebhookOutcome::Duplicate);
    }

    if let Some(ref sem) = semantic_key {
        let already_processed: bool = sqlx::query_scalar(
            "SELECT EXISTS( \
                SELECT 1 FROM ses_events \
                WHERE semantic_key = $1 AND outcome = 'processed' \
            )",
        )
        .bind(sem)
        .fetch_one(&mut *tx)
        .await?;
        if already_processed {
            if let Some((prev_id, _)) = existing_row {
                sqlx::query(
                    "UPDATE ses_events SET outcome = 'ignored_event', received_at = now() WHERE id = $1",
                )
                .bind(prev_id)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            return Ok(WebhookOutcome::Duplicate);
        }
    }

    let correlation = correlate_delivery(&mut tx, scoped_workspace, ev, recipient).await?;
    let delivery = match correlation {
        DeliveryCorrelation::Matched(row) => row,
        DeliveryCorrelation::OutOfWorkspace => {
            if existing_row.is_some() {
                tx.commit().await?;
                return Ok(WebhookOutcome::Duplicate);
            }
            sqlx::query(
                "INSERT INTO ses_events(dedup_key, eventbridge_id, event_type, provider_message_id, \
                 recipient, outcome, occurred_at, detail) \
                 VALUES($1, $2, $3, $4, $5, 'ignored_workspace', $6, $7) \
                 ON CONFLICT (dedup_key) DO NOTHING",
            )
            .bind(&dedup_key)
            .bind(&ev.svix_id)
            .bind(ev.kind.label())
            .bind(&ev.provider_message_id)
            .bind(recipient)
            .bind(ev.occurred_at)
            .bind(json!({"source": "resend", "reason": "delivery belongs to another workspace"}))
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(WebhookOutcome::Ignored);
        }
        DeliveryCorrelation::Conflict(reason) => {
            if existing_row.is_some() {
                tx.commit().await?;
                return Ok(WebhookOutcome::Duplicate);
            }
            let sys_actor = system_actor(&mut tx, scoped_workspace).await?;
            let crm_event_id = emit_event_id(
                &mut tx,
                &sys_actor,
                "newsletter.unmatched",
                None,
                json!({
                    "source": "resend",
                    "reason": reason,
                    "event_type": ev.kind.label(),
                    "provider_message_id": ev.provider_message_id,
                    "tag_delivery_id": match ev.tag_delivery_id {
                        TagParse::Valid(u) => Some(u),
                        _ => None,
                    },
                    "recipient": recipient,
                    "occurred_at": ev.occurred_at,
                }),
            )
            .await?;
            sqlx::query(
                "INSERT INTO ses_events(dedup_key, eventbridge_id, event_type, provider_message_id, \
                 recipient, workspace_id, outcome, crm_event_id, occurred_at, detail) \
                 VALUES($1, $2, $3, $4, $5, $6, 'conflict', $7, $8, $9) \
                 ON CONFLICT (dedup_key) DO NOTHING",
            )
            .bind(&dedup_key)
            .bind(&ev.svix_id)
            .bind(ev.kind.label())
            .bind(&ev.provider_message_id)
            .bind(recipient)
            .bind(scoped_workspace)
            .bind(crm_event_id)
            .bind(ev.occurred_at)
            .bind(json!({"source": "resend", "reason": reason}))
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(WebhookOutcome::Unmatched);
        }
        DeliveryCorrelation::Unmatched(reason) => {
            if existing_row.is_some() {
                // Retry while still unmatched: suppress duplicate unmatched event spam
                // while keeping the row eligible for promotion once the delivery exists.
                tx.commit().await?;
                return Ok(WebhookOutcome::Duplicate);
            }
            let sys_actor = system_actor(&mut tx, scoped_workspace).await?;
            let crm_event_id = emit_event_id(
                &mut tx,
                &sys_actor,
                "newsletter.unmatched",
                None,
                json!({
                    "source": "resend",
                    "reason": reason,
                    "event_type": ev.kind.label(),
                    "provider_message_id": ev.provider_message_id,
                    "tag_delivery_id": match ev.tag_delivery_id {
                        TagParse::Valid(u) => Some(u),
                        _ => None,
                    },
                    "recipient": recipient,
                    "occurred_at": ev.occurred_at,
                }),
            )
            .await?;
            sqlx::query(
                "INSERT INTO ses_events(dedup_key, eventbridge_id, event_type, provider_message_id, \
                 recipient, workspace_id, outcome, crm_event_id, occurred_at, detail) \
                 VALUES($1, $2, $3, $4, $5, $6, 'unmatched', $7, $8, $9) \
                 ON CONFLICT (dedup_key) DO NOTHING",
            )
            .bind(&dedup_key)
            .bind(&ev.svix_id)
            .bind(ev.kind.label())
            .bind(&ev.provider_message_id)
            .bind(recipient)
            .bind(scoped_workspace)
            .bind(crm_event_id)
            .bind(ev.occurred_at)
            .bind(json!({"source": "resend", "reason": reason}))
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(WebhookOutcome::Unmatched);
        }
    };

    let contact = sqlx::query_as::<_, ContactRow>(
        "SELECT id, email, version, suppressed \
         FROM contacts \
         WHERE workspace_id = $1 AND id = $2 \
         FOR UPDATE",
    )
    .bind(scoped_workspace)
    .bind(delivery.contact_id)
    .fetch_one(&mut *tx)
    .await?;

    let recipient_matches_contact =
        normalize_email_address(&contact.email).as_deref() == Some(recipient);
    let recipient_changed = !recipient_matches_contact;
    let sys_actor = system_actor(&mut tx, scoped_workspace).await?;

    if delivery.provider_message_id.is_none() {
        sqlx::query(
            "UPDATE broadcast_deliveries SET provider_message_id = $3 \
             WHERE workspace_id = $1 AND id = $2 AND provider_message_id IS NULL",
        )
        .bind(scoped_workspace)
        .bind(delivery.id)
        .bind(&ev.provider_message_id)
        .execute(&mut *tx)
        .await?;
    }

    let (crm_event_id, audit_detail) = match &ev.kind {
        ResendEventKind::Delivered => {
            let late = matches!(
                delivery.status.as_str(),
                "bounced" | "complained" | "unsubscribed" | "failed" | "blocked"
            );
            let next_status = if matches!(
                delivery.status.as_str(),
                "pending" | "dispatching" | "unknown" | "accepted"
            ) {
                sqlx::query(
                    "UPDATE broadcast_deliveries SET status = 'delivered', lease_id = NULL, lease_until = NULL \
                     WHERE workspace_id = $1 AND id = $2",
                )
                .bind(scoped_workspace)
                .bind(delivery.id)
                .execute(&mut *tx)
                .await?;
                "delivered"
            } else {
                delivery.status.as_str()
            };
            let detail = json!({
                "source": "resend",
                "delivery_id": delivery.id,
                "edition_id": delivery.edition_id,
                "topic": delivery.topic,
                "recipient": recipient,
                "provider_message_id": ev.provider_message_id,
                "occurred_at": ev.occurred_at,
                "delivery_status": next_status,
                "recipient_changed": recipient_changed,
                "late": late,
            });
            let eid = emit_event_id(
                &mut tx,
                &sys_actor,
                "newsletter.delivered",
                Some(contact.id),
                detail.clone(),
            )
            .await?;
            (eid, detail)
        }
        ResendEventKind::Opened => {
            let late = matches!(
                delivery.status.as_str(),
                "bounced" | "complained" | "unsubscribed" | "failed" | "blocked"
            );
            let next_opened_at = match delivery.opened_at {
                Some(prev) => prev.min(ev.occurred_at),
                None => ev.occurred_at,
            };
            sqlx::query(
                "UPDATE broadcast_deliveries SET opened_at = $3 \
                 WHERE workspace_id = $1 AND id = $2",
            )
            .bind(scoped_workspace)
            .bind(delivery.id)
            .bind(next_opened_at)
            .execute(&mut *tx)
            .await?;
            let detail = json!({
                "source": "resend",
                "delivery_id": delivery.id,
                "edition_id": delivery.edition_id,
                "topic": delivery.topic,
                "recipient": recipient,
                "provider_message_id": ev.provider_message_id,
                "occurred_at": ev.occurred_at,
                "opened_at": next_opened_at,
                "delivery_status": delivery.status,
                "recipient_changed": recipient_changed,
                "late": late,
            });
            let eid = emit_event_id(
                &mut tx,
                &sys_actor,
                "newsletter.opened",
                Some(contact.id),
                detail.clone(),
            )
            .await?;
            (eid, detail)
        }
        ResendEventKind::Clicked { link } => {
            let late = matches!(
                delivery.status.as_str(),
                "bounced" | "complained" | "unsubscribed" | "failed" | "blocked"
            );
            let next_clicked_at = match delivery.clicked_at {
                Some(prev) => prev.min(ev.occurred_at),
                None => ev.occurred_at,
            };
            sqlx::query(
                "UPDATE broadcast_deliveries SET clicked_at = $3 \
                 WHERE workspace_id = $1 AND id = $2",
            )
            .bind(scoped_workspace)
            .bind(delivery.id)
            .bind(next_clicked_at)
            .execute(&mut *tx)
            .await?;
            let detail = json!({
                "source": "resend",
                "delivery_id": delivery.id,
                "edition_id": delivery.edition_id,
                "topic": delivery.topic,
                "recipient": recipient,
                "provider_message_id": ev.provider_message_id,
                "occurred_at": ev.occurred_at,
                "clicked_at": next_clicked_at,
                "link": link,
                "delivery_status": delivery.status,
                "recipient_changed": recipient_changed,
                "late": late,
            });
            let eid = emit_event_id(
                &mut tx,
                &sys_actor,
                "newsletter.clicked",
                Some(contact.id),
                detail.clone(),
            )
            .await?;
            (eid, detail)
        }
        ResendEventKind::DeliveryDelayed => {
            let late = matches!(
                delivery.status.as_str(),
                "delivered" | "bounced" | "complained" | "unsubscribed" | "failed" | "blocked"
            );
            let detail = json!({
                "source": "resend",
                "delivery_id": delivery.id,
                "edition_id": delivery.edition_id,
                "topic": delivery.topic,
                "recipient": recipient,
                "provider_message_id": ev.provider_message_id,
                "occurred_at": ev.occurred_at,
                "delivery_status": delivery.status,
                "recipient_changed": recipient_changed,
                "late": late,
            });
            let eid = emit_event_id(
                &mut tx,
                &sys_actor,
                "newsletter.delivery_delayed",
                Some(contact.id),
                detail.clone(),
            )
            .await?;
            (eid, detail)
        }
        ResendEventKind::Failed { reason } => {
            let late = matches!(
                delivery.status.as_str(),
                "delivered" | "bounced" | "complained" | "unsubscribed" | "failed" | "blocked"
            );
            let next_status = if matches!(
                delivery.status.as_str(),
                "pending" | "dispatching" | "unknown" | "accepted"
            ) {
                let stored_reason = match reason.as_deref() {
                    Some(r) => truncate_utf8(&format!("Resend email failed ({r})"), 500),
                    None => "Resend email failed".to_owned(),
                };
                sqlx::query(
                    "UPDATE broadcast_deliveries \
                     SET status = 'failed', lease_id = NULL, lease_until = NULL, reason = $3 \
                     WHERE workspace_id = $1 AND id = $2",
                )
                .bind(scoped_workspace)
                .bind(delivery.id)
                .bind(&stored_reason)
                .execute(&mut *tx)
                .await?;
                "failed"
            } else {
                delivery.status.as_str()
            };
            let detail = json!({
                "source": "resend",
                "delivery_id": delivery.id,
                "edition_id": delivery.edition_id,
                "topic": delivery.topic,
                "recipient": recipient,
                "provider_message_id": ev.provider_message_id,
                "reason": reason,
                "occurred_at": ev.occurred_at,
                "delivery_status": next_status,
                "recipient_changed": recipient_changed,
                "late": late,
            });
            let eid = emit_event_id(
                &mut tx,
                &sys_actor,
                "newsletter.failed",
                Some(contact.id),
                detail.clone(),
            )
            .await?;
            (eid, detail)
        }
        ResendEventKind::Bounced {
            bounce_type,
            bounce_subtype,
            bounce_message,
            hard_bounce,
        } => {
            let should_mark_bounced = if *hard_bounce {
                matches!(
                    delivery.status.as_str(),
                    "pending" | "dispatching" | "unknown" | "accepted" | "delivered"
                )
            } else {
                matches!(delivery.status.as_str(), "dispatching" | "accepted")
            };
            let next_status = if should_mark_bounced {
                sqlx::query(
                    "UPDATE broadcast_deliveries SET status = 'bounced', lease_id = NULL, lease_until = NULL \
                     WHERE workspace_id = $1 AND id = $2",
                )
                .bind(scoped_workspace)
                .bind(delivery.id)
                .execute(&mut *tx)
                .await?;
                "bounced"
            } else {
                delivery.status.as_str()
            };

            let mut contact_suppressed = false;
            let mut address_suppressed = false;
            if *hard_bounce {
                upsert_suppression(
                    &mut tx,
                    &SuppressionRecord {
                        workspace_id: scoped_workspace,
                        email: recipient,
                        reason: "hard_bounce",
                        contact_id: recipient_matches_contact.then_some(contact.id),
                        delivery_id: delivery.id,
                        provider_message_id: &ev.provider_message_id,
                        feedback_id: None,
                        bounce_type: Some(bounce_type.as_str()),
                        bounce_subtype: bounce_subtype.as_deref(),
                        complaint_feedback_type: None,
                        occurred_at: ev.occurred_at,
                    },
                )
                .await?;
                address_suppressed = true;

                if recipient_matches_contact {
                    let evidence = match bounce_subtype.as_deref() {
                        Some(sub) => format!("Resend hard bounce ({bounce_type}/{sub})"),
                        None => format!("Resend hard bounce ({bounce_type})"),
                    };
                    apply_global_suppression_to_contact(
                        &mut tx,
                        &sys_actor,
                        &contact,
                        &delivery,
                        recipient,
                        "hard_bounce",
                        &truncate_utf8(&evidence, 500),
                    )
                    .await?;
                    contact_suppressed = true;
                }
            }

            let detail = json!({
                "source": "resend",
                "delivery_id": delivery.id,
                "edition_id": delivery.edition_id,
                "topic": delivery.topic,
                "recipient": recipient,
                "provider_message_id": ev.provider_message_id,
                "bounce_type": bounce_type,
                "bounce_subtype": bounce_subtype,
                "bounce_message": bounce_message,
                "hard_bounce": hard_bounce,
                "suppressed": contact_suppressed,
                "address_suppressed": address_suppressed,
                "recipient_changed": recipient_changed,
                "occurred_at": ev.occurred_at,
                "delivery_status": next_status,
            });
            let eid = emit_event_id(
                &mut tx,
                &sys_actor,
                "newsletter.bounced",
                Some(contact.id),
                detail.clone(),
            )
            .await?;
            (eid, detail)
        }
        ResendEventKind::Complained {
            complaint_feedback_type,
            is_not_spam,
        } => {
            let mut contact_suppressed = false;
            let mut address_suppressed = false;
            let next_status = if *is_not_spam {
                // Informational only: never unsuppress, never resubscribe, never alter status.
                delivery.status.as_str()
            } else {
                let updated = if delivery.status != "complained" {
                    sqlx::query(
                        "UPDATE broadcast_deliveries SET status = 'complained', lease_id = NULL, lease_until = NULL \
                         WHERE workspace_id = $1 AND id = $2",
                    )
                    .bind(scoped_workspace)
                    .bind(delivery.id)
                    .execute(&mut *tx)
                    .await?;
                    "complained"
                } else {
                    delivery.status.as_str()
                };

                upsert_suppression(
                    &mut tx,
                    &SuppressionRecord {
                        workspace_id: scoped_workspace,
                        email: recipient,
                        reason: "complaint",
                        contact_id: recipient_matches_contact.then_some(contact.id),
                        delivery_id: delivery.id,
                        provider_message_id: &ev.provider_message_id,
                        feedback_id: None,
                        bounce_type: None,
                        bounce_subtype: None,
                        complaint_feedback_type: complaint_feedback_type.as_deref(),
                        occurred_at: ev.occurred_at,
                    },
                )
                .await?;
                address_suppressed = true;

                if recipient_matches_contact {
                    let evidence = match complaint_feedback_type.as_deref() {
                        Some(ft) => format!("Resend complaint ({ft})"),
                        None => "Resend complaint".to_owned(),
                    };
                    apply_global_suppression_to_contact(
                        &mut tx,
                        &sys_actor,
                        &contact,
                        &delivery,
                        recipient,
                        "complaint",
                        &truncate_utf8(&evidence, 500),
                    )
                    .await?;
                    contact_suppressed = true;
                }
                updated
            };

            let detail = json!({
                "source": "resend",
                "delivery_id": delivery.id,
                "edition_id": delivery.edition_id,
                "topic": delivery.topic,
                "recipient": recipient,
                "provider_message_id": ev.provider_message_id,
                "complaint_feedback_type": complaint_feedback_type,
                "suppressed": contact_suppressed,
                "address_suppressed": address_suppressed,
                "recipient_changed": recipient_changed,
                "occurred_at": ev.occurred_at,
                "delivery_status": next_status,
            });
            let eid = emit_event_id(
                &mut tx,
                &sys_actor,
                "newsletter.complained",
                Some(contact.id),
                detail.clone(),
            )
            .await?;
            (eid, detail)
        }
        ResendEventKind::Suppressed {
            suppression_type,
            message,
        } => {
            let late = matches!(
                delivery.status.as_str(),
                "delivered" | "bounced" | "complained" | "unsubscribed" | "failed" | "blocked"
            );
            let next_status = if matches!(
                delivery.status.as_str(),
                "pending" | "dispatching" | "unknown" | "accepted"
            ) {
                let stored_reason = match message.as_deref() {
                    Some(msg) => {
                        truncate_utf8(&format!("Resend recipient suppressed ({msg})"), 500)
                    }
                    None => "Resend recipient suppressed".to_owned(),
                };
                sqlx::query(
                    "UPDATE broadcast_deliveries \
                     SET status = 'blocked', lease_id = NULL, lease_until = NULL, reason = $3 \
                     WHERE workspace_id = $1 AND id = $2",
                )
                .bind(scoped_workspace)
                .bind(delivery.id)
                .bind(&stored_reason)
                .execute(&mut *tx)
                .await?;
                "blocked"
            } else {
                delivery.status.as_str()
            };

            let ledger_reason = if suppression_type
                .as_deref()
                .is_some_and(|t| t.eq_ignore_ascii_case("complaint"))
            {
                "complaint"
            } else {
                "hard_bounce"
            };
            upsert_suppression(
                &mut tx,
                &SuppressionRecord {
                    workspace_id: scoped_workspace,
                    email: recipient,
                    reason: ledger_reason,
                    contact_id: recipient_matches_contact.then_some(contact.id),
                    delivery_id: delivery.id,
                    provider_message_id: &ev.provider_message_id,
                    feedback_id: None,
                    bounce_type: Some("Permanent"),
                    bounce_subtype: Some("Suppressed"),
                    complaint_feedback_type: None,
                    occurred_at: ev.occurred_at,
                },
            )
            .await?;

            let mut contact_suppressed = false;
            if recipient_matches_contact {
                let evidence = match suppression_type.as_deref() {
                    Some(st) => format!("Resend recipient suppressed ({st})"),
                    None => "Resend recipient suppressed".to_owned(),
                };
                apply_global_suppression_to_contact(
                    &mut tx,
                    &sys_actor,
                    &contact,
                    &delivery,
                    recipient,
                    "suppressed",
                    &truncate_utf8(&evidence, 500),
                )
                .await?;
                contact_suppressed = true;
            }

            let detail = json!({
                "source": "resend",
                "delivery_id": delivery.id,
                "edition_id": delivery.edition_id,
                "topic": delivery.topic,
                "recipient": recipient,
                "provider_message_id": ev.provider_message_id,
                "suppression_type": suppression_type,
                "message": message,
                "suppressed": contact_suppressed,
                "address_suppressed": true,
                "recipient_changed": recipient_changed,
                "occurred_at": ev.occurred_at,
                "delivery_status": next_status,
                "late": late,
            });
            let eid = emit_event_id(
                &mut tx,
                &sys_actor,
                "newsletter.suppressed",
                Some(contact.id),
                detail.clone(),
            )
            .await?;
            (eid, detail)
        }
        ResendEventKind::Ignored(_) => unreachable!(),
    };

    if let Some((prev_id, _)) = existing_row {
        sqlx::query(
            "UPDATE ses_events \
             SET semantic_key = $2, \
                 workspace_id = $3, \
                 delivery_id = $4, \
                 contact_id = $5, \
                 outcome = 'processed', \
                 crm_event_id = $6, \
                 received_at = now(), \
                 detail = $7 \
             WHERE id = $1",
        )
        .bind(prev_id)
        .bind(&semantic_key)
        .bind(scoped_workspace)
        .bind(delivery.id)
        .bind(contact.id)
        .bind(crm_event_id)
        .bind(&audit_detail)
        .execute(&mut *tx)
        .await?;
    } else {
        sqlx::query(
            "INSERT INTO ses_events( \
                dedup_key, semantic_key, eventbridge_id, event_type, provider_message_id, \
                recipient, workspace_id, delivery_id, contact_id, outcome, crm_event_id, \
                occurred_at, detail \
             ) \
             VALUES($1, $2, $3, $4, $5, $6, $7, $8, $9, 'processed', $10, $11, $12)",
        )
        .bind(&dedup_key)
        .bind(&semantic_key)
        .bind(&ev.svix_id)
        .bind(ev.kind.label())
        .bind(&ev.provider_message_id)
        .bind(recipient)
        .bind(scoped_workspace)
        .bind(delivery.id)
        .bind(contact.id)
        .bind(crm_event_id)
        .bind(ev.occurred_at)
        .bind(&audit_detail)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    Ok(WebhookOutcome::Processed)
}

#[cfg(test)]
#[path = "resend_events_test.rs"]
mod tests;
