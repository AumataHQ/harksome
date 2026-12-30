//! Production Resend REST email transport (`POST https://api.resend.com/emails`)
//! and server-only multi-tenant Resend routing configuration.
//!
//! Security and delivery invariants:
//! - Disabled by default (`COMET_RESEND_DELIVERY=enabled` is required; missing or invalid
//!   settings fail closed).
//! - Transactional auth mail (`ResendConfig::from_env` + `send_login`) uses `COMET_RESEND_API_KEY`
//!   and `COMET_RESEND_FROM` exclusively and remains strictly isolated from multi-tenant
//!   workspace newsletter routing (`COMET_RESEND_TENANTS`).
//! - Multi-tenant routing resolves per-workspace provider API keys, webhook secrets, and optional
//!   domain-management keys exclusively through server-only `env:COMET_RESEND_*` / `env:RESEND_*`
//!   references (never raw secrets in JSON, DB, browser, or MCP, and never reusing reserved
//!   platform/legacy variables).
//! - Production builds strictly pin `https://api.resend.com/emails` with TLS-only
//!   enforcement, redirects disabled, automatic retries disabled, explicit timeouts,
//!   and bounded request/response sizes.
//! - Every broadcast send targets strictly one recipient (`to` is a 1-element array), carries both
//!   plain-text (`text`) and HTML (`html`) bodies, includes validated RFC 8058 one-click
//!   `List-Unsubscribe` / `List-Unsubscribe-Post` headers, tags the email with
//!   `comet_delivery_id` (and `comet_workspace_id` on workspace-routed sends), and attaches a
//!   stable `Idempotency-Key` header derived from `delivery_id`.
//! - Only canonical non-nil UUID `id` values in HTTP 2xx JSON responses are accepted.
//! - API keys and webhook secrets are never logged, never formatted in `Debug`, and arbitrary
//!   upstream response bodies or email addresses are never echoed into `Outcome` reasons.
//! - Conservative error classification: account, credential, permission (all 401/403),
//!   sender/domain verification, billing, and unclassified 400/422 errors return
//!   `Outcome::Paused`; deterministic individual recipient/content rejections return
//!   `Outcome::Rejected`; daily and monthly quotas pause the edition; per-second rate limits
//!   return `Outcome::Throttled`; ambiguous outcomes (transport errors, timeouts, 408, 409
//!   idempotency conflicts, 5xx, 3xx, malformed or non-UUID 2xx, oversized bodies) return
//!   `Outcome::Unknown`.

#[cfg(test)]
#[path = "resend_test.rs"]
mod tests;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, StatusCode, redirect};
use serde::de::{self, Deserializer, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fmt;
use std::sync::OnceLock;
use std::time::Duration;
use url::Url;
use uuid::Uuid;

const DELIVERY_ENV: &str = "COMET_RESEND_DELIVERY";
const API_KEY_ENV: &str = "COMET_RESEND_API_KEY";
const FROM_ENV: &str = "COMET_RESEND_FROM";
const TENANTS_ENV: &str = "COMET_RESEND_TENANTS";
const NEWSLETTER_WORKSPACE_ENV: &str = "COMET_NEWSLETTER_WORKSPACE";
const DOMAINS_KEY_ENV: &str = "COMET_RESEND_DOMAINS_KEY";
const WEBHOOK_SECRET_ENV: &str = "COMET_RESEND_WEBHOOK_SECRET";

const RESERVED_GLOBAL_RESEND_VARS: &[&str] = &[
    DELIVERY_ENV,
    API_KEY_ENV,
    FROM_ENV,
    TENANTS_ENV,
    DOMAINS_KEY_ENV,
    WEBHOOK_SECRET_ENV,
];

const RESEND_API_HOST: &str = "api.resend.com";
const RESEND_API_ORIGIN: &str = "https://api.resend.com";
const RESEND_SEND_EMAIL_PATH: &str = "/emails";
const RESEND_SEND_EMAIL_URL: &str = "https://api.resend.com/emails";
const IDEMPOTENCY_KEY_HEADER_NAME: &str = "idempotency-key";
const IDEMPOTENCY_KEY_PREFIX: &str = "comet-delivery/";
const DELIVERY_ID_TAG_NAME: &str = "comet_delivery_id";
const WORKSPACE_ID_TAG_NAME: &str = "comet_workspace_id";
const LIST_UNSUBSCRIBE_HEADER_NAME: &str = "List-Unsubscribe";
const ONE_CLICK_HEADER_NAME: &str = "List-Unsubscribe-Post";
const ONE_CLICK_HEADER_VALUE: &str = "List-Unsubscribe=One-Click";

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

const MIN_API_KEY_BYTES: usize = 4;
const MAX_API_KEY_BYTES: usize = 256;
const MAX_TENANTS_JSON_BYTES: usize = 262_144;
const MAX_TENANT_ROUTES: usize = 256;
const MAX_ENV_REF_NAME_BYTES: usize = 96;
const WEBHOOK_SECRET_PREFIX: &str = "whsec_";
const MAX_WEBHOOK_SECRET_LEN: usize = 512;
const MIN_DECODED_SECRET_BYTES: usize = 16;
const MAX_DECODED_SECRET_BYTES: usize = 256;
const MIN_SECRET_DISTINCT_BYTES: usize = 8;
const MIN_SECRET_SHANNON_BITS_PER_BYTE: f64 = 2.5;
const MAX_EMAIL_BYTES: usize = 320;
const MAX_LOCAL_PART_BYTES: usize = 64;
const MAX_DOMAIN_BYTES: usize = 253;
const MAX_SUBJECT_BYTES: usize = 998;
const MAX_BODY_PART_BYTES: usize = 2 * 1024 * 1024;
const MAX_REQUEST_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_MESSAGE_HEADER_NAME_BYTES: usize = 126;
const MAX_MESSAGE_HEADER_VALUE_BYTES: usize = 995;
const MAX_MESSAGE_HEADER_COMBINED_BYTES: usize = 996;
const MAX_TAG_BYTES: usize = 256;
const MAX_IDEMPOTENCY_KEY_BYTES: usize = 256;
const MAX_RESPONSE_BODY_BYTES: usize = 65_536;

/// One per-recipient multipart email to submit through Resend.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Message {
    pub from: String,
    pub to: String,
    pub subject: String,
    pub text: String,
    pub html: String,
    pub unsubscribe_url: String,
    pub delivery_id: Uuid,
}

/// Transport-level delivery outcome returned by [`send`].
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Resend returned HTTP 2xx with a valid non-nil UUID `id`.
    Accepted(String),
    /// Deterministic rejection of an individual invalid message or recipient/content refusal.
    Rejected(String),
    /// Account, credential/permission (all 401/403), sender/domain verification, billing,
    /// configuration, or unclassified client refusal (or disabled/misconfigured local settings).
    /// Callers should pause delivery rather than failing individual recipients permanently.
    Paused(String),
    /// Resend rate-limited the request (HTTP 429) without accepting it.
    Throttled,
    /// Outcome is ambiguous (network/TLS/timeout error, 408, 409 idempotency conflict, 5xx,
    /// 3xx, malformed or non-UUID 2xx, or oversized response body).
    Unknown,
}

/// Returns `true` only when `COMET_RESEND_DELIVERY=enabled` and every required Resend setting
/// validates cleanly for the legacy/transactional transport. Fails closed on any missing or
/// malformed configuration.
#[allow(dead_code)]
pub(crate) fn configured() -> bool {
    resolve_runtime_config().is_ok()
}

/// Returns `true` only when `COMET_RESEND_DELIVERY=enabled` and `workspace_id` resolves a valid,
/// enabled Resend route (either from `COMET_RESEND_TENANTS` with resolved server-only key/webhook
/// references, or the legacy `COMET_NEWSLETTER_WORKSPACE`). Fails closed for unknown or
/// misconfigured workspaces.
pub(crate) fn configured_for_workspace(workspace_id: Uuid) -> bool {
    resolve_workspace_transport(workspace_id).is_ok()
}

/// Sends a single validated per-recipient multipart email through Resend using the legacy
/// single-workspace configuration.
///
/// Fails closed with [`Outcome::Paused`] when Resend delivery is disabled or misconfigured,
/// and with [`Outcome::Rejected`] when an individual message field or header fails validation.
/// Never retries and never follows redirects.
#[allow(dead_code)]
pub(crate) async fn send(m: &Message) -> Outcome {
    let config = match resolve_runtime_config() {
        Ok(cfg) => cfg,
        Err(reason) => return Outcome::Paused(reason),
    };
    send_with_config(&config, m).await
}

/// Sends a single validated per-recipient multipart email through Resend using the provider key
/// and sender constraints resolved exclusively for `workspace_id`.
///
/// Fails closed with [`Outcome::Paused`] when Resend delivery is disabled, the workspace is
/// unknown, or its server-side route/references are missing or invalid, and with
/// [`Outcome::Rejected`] when the message or sender identity fails validation.
/// Never retries and never follows redirects.
pub(crate) async fn send_for_workspace(workspace_id: Uuid, m: &Message) -> Outcome {
    let config = match resolve_workspace_transport(workspace_id) {
        Ok(cfg) => cfg,
        Err(reason) => return Outcome::Paused(reason),
    };
    send_with_workspace_config(&config, m).await
}

// ---------------------------------------------------------------------------
// Configuration, multi-tenant routing map & endpoint pinning
// ---------------------------------------------------------------------------

#[cfg(test)]
#[derive(Clone, Debug, Default)]
pub(crate) struct TestResendRuntime {
    pub env: std::collections::HashMap<String, String>,
    pub endpoints: std::collections::HashMap<Uuid, String>,
    pub default_endpoint: Option<String>,
}

#[cfg(test)]
impl TestResendRuntime {
    pub(crate) fn from_env(vars: &[(&str, &str)]) -> Self {
        Self {
            env: vars
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            endpoints: std::collections::HashMap::new(),
            default_endpoint: None,
        }
    }

    pub(crate) fn with_endpoint(mut self, workspace_id: Uuid, base_url: &str) -> Self {
        self.endpoints.insert(workspace_id, base_url.to_owned());
        self
    }

    #[allow(dead_code)]
    pub(crate) fn with_default_endpoint(mut self, base_url: &str) -> Self {
        self.default_endpoint = Some(base_url.to_owned());
        self
    }
}

#[cfg(test)]
tokio::task_local! {
    static TEST_RESEND_RUNTIME: Option<TestResendRuntime>;
}

/// Scope a deterministic env + loopback Resend endpoint map to the current async task without
/// mutating process-wide environment variables.
#[cfg(test)]
pub(crate) async fn with_test_runtime<F, T>(runtime: TestResendRuntime, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    TEST_RESEND_RUNTIME.scope(Some(runtime), fut).await
}

pub(crate) fn env_lookup(key: &str) -> Option<String> {
    #[cfg(test)]
    if let Ok(Some(rt)) = TEST_RESEND_RUNTIME.try_with(Clone::clone) {
        return rt.env.get(key).cloned();
    }
    env::var(key).ok()
}

#[cfg(test)]
pub(crate) fn test_endpoint_for_workspace(workspace_id: Uuid) -> Option<String> {
    TEST_RESEND_RUNTIME
        .try_with(|rt| {
            rt.as_ref().and_then(|r| {
                r.endpoints
                    .get(&workspace_id)
                    .cloned()
                    .or_else(|| r.default_endpoint.clone())
            })
        })
        .ok()
        .flatten()
}

#[derive(Clone, PartialEq, Eq)]
struct ResendApiKey(String);

impl ResendApiKey {
    fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ResendApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Clone, PartialEq, Eq)]
struct WebhookSecret(Vec<u8>);

impl WebhookSecret {
    fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for WebhookSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Sender identity constraint enforced by the transport before making any HTTP call.
#[derive(Clone, Debug, PartialEq, Eq)]
enum SenderConstraint {
    ExactAddress(String),
    ExactDomain(String),
    VerifiedDomainOnly {
        blocked_platform_domain: Option<String>,
    },
}

impl SenderConstraint {
    fn validate_from(&self, validated_from: &str) -> Result<(), String> {
        let (_, domain) = validated_from
            .split_once('@')
            .ok_or_else(|| "Message sender address must contain a valid domain".to_owned())?;
        if domain == "localhost" || domain.ends_with(".localhost") {
            return Err("Message sender domain is invalid".to_owned());
        }
        match self {
            Self::ExactAddress(expected) => {
                if validated_from != expected {
                    return Err(
                        "Message sender address does not match configured exact sender identity"
                            .to_owned(),
                    );
                }
            }
            Self::ExactDomain(expected_domain) => {
                if !domain.eq_ignore_ascii_case(expected_domain) {
                    return Err(
                        "Message sender domain does not match configured workspace Resend domain"
                            .to_owned(),
                    );
                }
            }
            Self::VerifiedDomainOnly {
                blocked_platform_domain,
            } => {
                if blocked_platform_domain
                    .as_deref()
                    .is_some_and(|reserved| reserved.eq_ignore_ascii_case(domain))
                {
                    return Err(
                        "Tenant message sender cannot use the reserved platform domain".to_owned(),
                    );
                }
            }
        }
        Ok(())
    }
}

/// Non-secret policy metadata for one workspace configured in `COMET_RESEND_TENANTS`.
/// Never contains raw API keys, webhook secrets, or environment variable names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TenantRoutePolicy {
    pub enabled: bool,
    pub from: Option<String>,
    pub domain: Option<String>,
    pub require_verified_domain: bool,
    pub broadcasts_enabled: bool,
    pub test_recipient: Option<String>,
    pub api_key_ready: bool,
    pub webhook_secret_ready: bool,
    pub domains_key_configured: bool,
}

impl TenantRoutePolicy {
    /// Statically assigned sending domain, if `domain` or `from` is configured on this route.
    pub(crate) fn pinned_domain(&self) -> Option<&str> {
        if let Some(ref d) = self.domain {
            return Some(d.as_str());
        }
        self.from
            .as_deref()
            .and_then(|f| f.split_once('@').map(|(_, d)| d))
    }

    pub(crate) fn has_sender_config(&self) -> bool {
        self.from.is_some() || self.require_verified_domain
    }

    pub(crate) fn credentials_ready(&self) -> bool {
        self.api_key_ready && self.webhook_secret_ready
    }
}

/// Parsed multi-tenant Resend routing map (`COMET_RESEND_TENANTS`) without secret material.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TenantRoutingMap {
    pub invalid: bool,
    pub platform_domain: Option<String>,
    routes: BTreeMap<Uuid, TenantRoutePolicy>,
}

impl TenantRoutingMap {
    pub(crate) fn from_lookup<F>(lookup: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        ResolvedTenantRegistry::from_lookup(lookup).to_routing_map()
    }

    pub(crate) fn route(&self, workspace_id: Uuid) -> Option<&TenantRoutePolicy> {
        if self.invalid {
            return None;
        }
        self.routes.get(&workspace_id)
    }

    pub(crate) fn workspace_ids(&self) -> Vec<Uuid> {
        if self.invalid {
            return Vec::new();
        }
        self.routes.keys().copied().collect()
    }

    /// Returns `true` if `domain` is statically claimed by any workspace other than `workspace_id`.
    pub(crate) fn domain_claimed_by_other(&self, workspace_id: Uuid, domain: &str) -> bool {
        if self.invalid {
            return false;
        }
        self.routes.iter().any(|(&ws, route)| {
            ws != workspace_id
                && route
                    .pinned_domain()
                    .is_some_and(|claimed| claimed.eq_ignore_ascii_case(domain))
        })
    }
}

/// Resolution result for workspace-specific domain-management API keys in `sender_setup`.
pub(crate) enum DomainsKeyResolution {
    /// Workspace has no per-tenant `domains_key_ref`; caller may use global `COMET_RESEND_DOMAINS_KEY`.
    UseGlobal,
    /// `COMET_RESEND_TENANTS` is invalid or this workspace's `domains_key_ref` is missing/invalid.
    Invalid(&'static str),
    /// Resolved workspace-specific domains API key (strictly separate from sending keys).
    WorkspaceKey(String),
}

#[derive(Clone)]
pub(crate) struct ResolvedTenantRoute {
    pub policy: TenantRoutePolicy,
    api_key: Option<ResendApiKey>,
    webhook_secret: Option<WebhookSecret>,
    domains_key: Option<ResendApiKey>,
}

impl ResolvedTenantRoute {
    pub(crate) fn webhook_secret_bytes(&self) -> Option<&[u8]> {
        self.webhook_secret.as_ref().map(WebhookSecret::as_bytes)
    }
}

impl fmt::Debug for ResolvedTenantRoute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedTenantRoute")
            .field("policy", &self.policy)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field(
                "webhook_secret",
                &self.webhook_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "domains_key",
                &self.domains_key.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ResolvedTenantRegistry {
    pub invalid: bool,
    pub platform_domain: Option<String>,
    pub routes: BTreeMap<Uuid, ResolvedTenantRoute>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTenantRoute {
    #[serde(default)]
    enabled: bool,
    api_key_ref: String,
    webhook_secret_ref: String,
    #[serde(default)]
    domains_key_ref: Option<String>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    domain: Option<String>,
    #[serde(default = "default_require_verified_domain")]
    require_verified_domain: bool,
    #[serde(default)]
    broadcasts_enabled: bool,
    #[serde(default)]
    test_recipient: Option<String>,
}

fn default_require_verified_domain() -> bool {
    true
}

struct UniqueTenantMap(Vec<(String, RawTenantRoute)>);

impl<'de> Deserialize<'de> for UniqueTenantMap {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct MapVisitor;

        impl<'de> Visitor<'de> for MapVisitor {
            type Value = UniqueTenantMap;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object mapping workspace UUIDs to tenant Resend route configs")
            }

            fn visit_map<M>(self, mut access: M) -> Result<Self::Value, M::Error>
            where
                M: MapAccess<'de>,
            {
                let mut entries = Vec::new();
                let mut raw_keys = BTreeSet::new();
                while let Some((key, value)) = access.next_entry::<String, RawTenantRoute>()? {
                    if !raw_keys.insert(key.clone()) {
                        return Err(de::Error::custom(
                            "duplicate workspace key in COMET_RESEND_TENANTS",
                        ));
                    }
                    if entries.len() >= MAX_TENANT_ROUTES {
                        return Err(de::Error::custom(
                            "too many tenant routes in COMET_RESEND_TENANTS",
                        ));
                    }
                    entries.push((key, value));
                }
                Ok(UniqueTenantMap(entries))
            }
        }

        deserializer.deserialize_map(MapVisitor)
    }
}

impl ResolvedTenantRegistry {
    pub(crate) fn from_env() -> Self {
        Self::from_lookup(env_lookup)
    }

    pub(crate) fn from_lookup<F>(lookup: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let platform_domain = lookup(FROM_ENV).and_then(|raw| {
            let email = validate_bare_email(FROM_ENV, raw.trim()).ok()?;
            email.split_once('@').map(|(_, domain)| domain.to_owned())
        });
        let legacy_workspace = lookup(NEWSLETTER_WORKSPACE_ENV)
            .as_deref()
            .and_then(parse_exact_uuid);

        let Some(raw_tenants) = lookup(TENANTS_ENV) else {
            return Self {
                invalid: false,
                platform_domain,
                routes: BTreeMap::new(),
            };
        };
        if raw_tenants.is_empty() {
            return Self {
                invalid: false,
                platform_domain,
                routes: BTreeMap::new(),
            };
        }
        if raw_tenants.trim().is_empty()
            || raw_tenants.len() > MAX_TENANTS_JSON_BYTES
            || raw_tenants.contains('\0')
        {
            return Self::invalid_with(platform_domain);
        }

        let Ok(UniqueTenantMap(entries)) =
            serde_json::from_str::<UniqueTenantMap>(raw_tenants.trim())
        else {
            return Self::invalid_with(platform_domain);
        };

        let mut routes = BTreeMap::new();
        let mut seen_domains = BTreeSet::new();
        let mut seen_api_key_refs = BTreeSet::new();

        for (raw_ws, raw_route) in entries {
            let Some(workspace_id) = parse_exact_uuid(&raw_ws) else {
                return Self::invalid_with(platform_domain);
            };
            if routes.contains_key(&workspace_id) || legacy_workspace == Some(workspace_id) {
                return Self::invalid_with(platform_domain);
            }

            let Ok(api_key_var) = parse_secret_env_ref("api_key_ref", &raw_route.api_key_ref)
            else {
                return Self::invalid_with(platform_domain);
            };
            let Ok(webhook_secret_var) =
                parse_secret_env_ref("webhook_secret_ref", &raw_route.webhook_secret_ref)
            else {
                return Self::invalid_with(platform_domain);
            };
            if api_key_var == webhook_secret_var || !seen_api_key_refs.insert(api_key_var.clone()) {
                return Self::invalid_with(platform_domain);
            }

            let domains_key_var = match raw_route.domains_key_ref.as_deref() {
                None => None,
                Some(raw_dk) => {
                    let Ok(var) = parse_secret_env_ref("domains_key_ref", raw_dk) else {
                        return Self::invalid_with(platform_domain);
                    };
                    if var == api_key_var || var == webhook_secret_var {
                        return Self::invalid_with(platform_domain);
                    }
                    Some(var)
                }
            };

            let from = match raw_route.from.as_deref() {
                None => None,
                Some(raw_from) => {
                    let Ok(addr) = validate_bare_email("from", raw_from) else {
                        return Self::invalid_with(platform_domain);
                    };
                    let Some((_, dom)) = addr.split_once('@') else {
                        return Self::invalid_with(platform_domain);
                    };
                    if dom == "localhost" || dom.ends_with(".localhost") {
                        return Self::invalid_with(platform_domain);
                    }
                    Some(addr)
                }
            };

            let domain = match raw_route.domain.as_deref() {
                None => None,
                Some(raw_dom) => {
                    let Some(dom) = validate_dns_domain_name(raw_dom) else {
                        return Self::invalid_with(platform_domain);
                    };
                    Some(dom)
                }
            };

            if let (Some(from_addr), Some(dom)) = (from.as_deref(), domain.as_deref()) {
                let Some((_, from_dom)) = from_addr.split_once('@') else {
                    return Self::invalid_with(platform_domain);
                };
                if !from_dom.eq_ignore_ascii_case(dom) {
                    return Self::invalid_with(platform_domain);
                }
            }

            if !raw_route.require_verified_domain && from.is_none() {
                return Self::invalid_with(platform_domain);
            }

            let pinned_domain = domain.as_deref().or_else(|| {
                from.as_deref()
                    .and_then(|addr| addr.split_once('@').map(|(_, dom)| dom))
            });
            if let Some(pd) = pinned_domain {
                if platform_domain
                    .as_deref()
                    .is_some_and(|reserved| reserved.eq_ignore_ascii_case(pd))
                {
                    return Self::invalid_with(platform_domain);
                }
                if !seen_domains.insert(pd.to_owned()) {
                    return Self::invalid_with(platform_domain);
                }
            }

            let test_recipient = match raw_route.test_recipient.as_deref() {
                None => None,
                Some(raw_tr) => {
                    let Ok(addr) = validate_bare_email("test_recipient", raw_tr) else {
                        return Self::invalid_with(platform_domain);
                    };
                    let Some((_, dom)) = addr.split_once('@') else {
                        return Self::invalid_with(platform_domain);
                    };
                    if dom == "localhost" || dom.ends_with(".localhost") {
                        return Self::invalid_with(platform_domain);
                    }
                    Some(addr)
                }
            };

            let api_key = lookup(&api_key_var).and_then(|raw| validate_api_key(&raw).ok());
            let webhook_secret = lookup(&webhook_secret_var)
                .and_then(|raw| parse_webhook_secret(&raw))
                .map(WebhookSecret);
            let domains_key = domains_key_var
                .as_deref()
                .and_then(&lookup)
                .and_then(|raw| validate_api_key(&raw).ok());

            let policy = TenantRoutePolicy {
                enabled: raw_route.enabled,
                from,
                domain,
                require_verified_domain: raw_route.require_verified_domain,
                broadcasts_enabled: raw_route.broadcasts_enabled,
                test_recipient,
                api_key_ready: api_key.is_some(),
                webhook_secret_ready: webhook_secret.is_some(),
                domains_key_configured: domains_key_var.is_some(),
            };

            routes.insert(
                workspace_id,
                ResolvedTenantRoute {
                    policy,
                    api_key,
                    webhook_secret,
                    domains_key,
                },
            );
        }

        Self {
            invalid: false,
            platform_domain,
            routes,
        }
    }

    fn invalid_with(platform_domain: Option<String>) -> Self {
        Self {
            invalid: true,
            platform_domain,
            routes: BTreeMap::new(),
        }
    }

    pub(crate) fn to_routing_map(&self) -> TenantRoutingMap {
        TenantRoutingMap {
            invalid: self.invalid,
            platform_domain: self.platform_domain.clone(),
            routes: self
                .routes
                .iter()
                .map(|(&ws, resolved)| (ws, resolved.policy.clone()))
                .collect(),
        }
    }

    pub(crate) fn domains_key_for_workspace(&self, workspace_id: Uuid) -> DomainsKeyResolution {
        if self.invalid {
            return DomainsKeyResolution::Invalid(
                "Multi-tenant Resend routing configuration is invalid",
            );
        }
        let Some(route) = self.routes.get(&workspace_id) else {
            return DomainsKeyResolution::UseGlobal;
        };
        if !route.policy.domains_key_configured {
            return DomainsKeyResolution::UseGlobal;
        }
        match route.domains_key.as_ref() {
            Some(key) => DomainsKeyResolution::WorkspaceKey(key.as_str().to_owned()),
            None => DomainsKeyResolution::Invalid(
                "Configured workspace Resend domains key reference is missing or invalid",
            ),
        }
    }
}

#[derive(Clone)]
struct WorkspaceTransportConfig {
    endpoint: Url,
    endpoint_mode: EndpointMode,
    api_key: ResendApiKey,
    sender_constraint: SenderConstraint,
    workspace_tag: Option<Uuid>,
    connect_timeout: Duration,
    request_timeout: Duration,
}

impl fmt::Debug for WorkspaceTransportConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkspaceTransportConfig")
            .field("endpoint", &self.endpoint.as_str())
            .field("endpoint_mode", &self.endpoint_mode)
            .field("api_key", &self.api_key)
            .field("sender_constraint", &self.sender_constraint)
            .field("workspace_tag", &self.workspace_tag)
            .field("connect_timeout", &self.connect_timeout)
            .field("request_timeout", &self.request_timeout)
            .finish()
    }
}

impl WorkspaceTransportConfig {
    fn send_url(&self) -> Result<Url, String> {
        verify_send_url(&self.endpoint, self.endpoint_mode)
    }
}

fn verify_send_url(endpoint: &Url, endpoint_mode: EndpointMode) -> Result<Url, String> {
    let url = endpoint
        .join(RESEND_SEND_EMAIL_PATH)
        .map_err(|_| "Failed to construct Resend send endpoint URL".to_owned())?;
    if url.path() != RESEND_SEND_EMAIL_PATH || url.query().is_some() || url.fragment().is_some() {
        return Err("Resend send endpoint path validation failed".to_owned());
    }
    match endpoint_mode {
        EndpointMode::ProductionHttpsOnly => {
            if url.scheme() != "https"
                || url.host_str() != Some(RESEND_API_HOST)
                || url.port().is_some()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.as_str() != RESEND_SEND_EMAIL_URL
            {
                return Err("Resend production endpoint failed host pinning check".to_owned());
            }
        }
        #[cfg(test)]
        EndpointMode::LoopbackHttpOnly => {
            if url.scheme() != "http" || !is_loopback_host(&url) {
                return Err("Resend test endpoint must remain on loopback HTTP".to_owned());
            }
        }
    }
    Ok(url)
}

fn resolve_workspace_endpoint(workspace_id: Uuid) -> Result<(Url, EndpointMode), String> {
    #[cfg(test)]
    if let Some(raw_loopback) = test_endpoint_for_workspace(workspace_id) {
        let endpoint = validate_loopback_endpoint(&raw_loopback)?;
        return Ok((endpoint, EndpointMode::LoopbackHttpOnly));
    }
    let _ = workspace_id;
    Ok((
        pinned_production_endpoint()?,
        EndpointMode::ProductionHttpsOnly,
    ))
}

fn resolve_workspace_transport(workspace_id: Uuid) -> Result<WorkspaceTransportConfig, String> {
    if workspace_id.is_nil() {
        return Err("Workspace identifier must be a non-nil UUID".to_owned());
    }
    if env_lookup(DELIVERY_ENV).as_deref() != Some("enabled") {
        return Err(format!(
            "Resend delivery is disabled (set {DELIVERY_ENV}=enabled to enable)"
        ));
    }

    let registry = ResolvedTenantRegistry::from_env();
    if registry.invalid {
        return Err(
            "Multi-tenant Resend routing configuration (COMET_RESEND_TENANTS) is invalid"
                .to_owned(),
        );
    }

    if let Some(tenant) = registry.routes.get(&workspace_id) {
        if !tenant.policy.enabled {
            return Err("Workspace Resend delivery is disabled".to_owned());
        }
        let api_key = tenant
            .api_key
            .clone()
            .ok_or_else(|| "Workspace Resend API key reference is missing or invalid".to_owned())?;
        if tenant.webhook_secret.is_none() {
            return Err(
                "Workspace Resend webhook secret reference is missing or invalid".to_owned(),
            );
        }
        let sender_constraint = if let Some(ref exact_from) = tenant.policy.from {
            SenderConstraint::ExactAddress(exact_from.clone())
        } else if let Some(ref exact_domain) = tenant.policy.domain {
            SenderConstraint::ExactDomain(exact_domain.clone())
        } else {
            SenderConstraint::VerifiedDomainOnly {
                blocked_platform_domain: registry.platform_domain.clone(),
            }
        };
        let (endpoint, endpoint_mode) = resolve_workspace_endpoint(workspace_id)?;
        return Ok(WorkspaceTransportConfig {
            endpoint,
            endpoint_mode,
            api_key,
            sender_constraint,
            workspace_tag: Some(workspace_id),
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
        });
    }

    // Legacy single-workspace fallback: only when COMET_NEWSLETTER_WORKSPACE matches exactly.
    let legacy_ws = env_lookup(NEWSLETTER_WORKSPACE_ENV)
        .as_deref()
        .and_then(parse_exact_uuid);
    if legacy_ws != Some(workspace_id) {
        return Err("Workspace is not authorized for Resend delivery".to_owned());
    }

    let legacy_cfg = resolve_runtime_config_with_lookup(env_lookup)?;
    let (endpoint, endpoint_mode) = match legacy_cfg.endpoint_mode {
        #[cfg(test)]
        EndpointMode::LoopbackHttpOnly => (legacy_cfg.endpoint, legacy_cfg.endpoint_mode),
        EndpointMode::ProductionHttpsOnly => resolve_workspace_endpoint(workspace_id)?,
    };
    Ok(WorkspaceTransportConfig {
        endpoint,
        endpoint_mode,
        api_key: legacy_cfg.api_key,
        sender_constraint: SenderConstraint::ExactAddress(legacy_cfg.from),
        workspace_tag: Some(workspace_id),
        connect_timeout: legacy_cfg.connect_timeout,
        request_timeout: legacy_cfg.request_timeout,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EndpointMode {
    ProductionHttpsOnly,
    #[cfg(test)]
    LoopbackHttpOnly,
}

#[derive(Clone)]
pub(super) struct ResendConfig {
    endpoint: Url,
    endpoint_mode: EndpointMode,
    api_key: ResendApiKey,
    from: String,
    connect_timeout: Duration,
    request_timeout: Duration,
}

impl fmt::Debug for ResendConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResendConfig")
            .field("endpoint", &self.endpoint.as_str())
            .field("endpoint_mode", &self.endpoint_mode)
            .field("api_key", &self.api_key)
            .field("from", &self.from)
            .field("connect_timeout", &self.connect_timeout)
            .field("request_timeout", &self.request_timeout)
            .finish()
    }
}

impl ResendConfig {
    pub(super) fn from_env() -> Result<Self, String> {
        Self::from_lookup(|key| env::var(key).ok())
    }

    fn from_lookup<F>(lookup: F) -> Result<Self, String>
    where
        F: Fn(&str) -> Option<String>,
    {
        if lookup(DELIVERY_ENV).as_deref() != Some("enabled") {
            return Err(format!(
                "Resend delivery is disabled (set {DELIVERY_ENV}=enabled to enable)"
            ));
        }

        let endpoint = pinned_production_endpoint()?;
        let api_key = validate_api_key(
            lookup(API_KEY_ENV)
                .as_deref()
                .ok_or_else(|| format!("{API_KEY_ENV} is required"))?,
        )?;
        let from = validate_bare_email(
            FROM_ENV,
            lookup(FROM_ENV)
                .as_deref()
                .ok_or_else(|| format!("{FROM_ENV} is required"))?,
        )?;

        Ok(Self {
            endpoint,
            endpoint_mode: EndpointMode::ProductionHttpsOnly,
            api_key,
            from,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
        })
    }

    #[cfg(test)]
    pub(super) fn loopback_for_testing(
        base_url: &str,
        api_key: &str,
        from: &str,
    ) -> Result<Self, String> {
        let endpoint = validate_loopback_endpoint(base_url)?;
        let api_key = validate_api_key(api_key)?;
        let from = validate_bare_email(FROM_ENV, from)?;
        Ok(Self {
            endpoint,
            endpoint_mode: EndpointMode::LoopbackHttpOnly,
            api_key,
            from,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
        })
    }

    #[cfg(test)]
    fn with_request_timeout(mut self, request_timeout: Duration) -> Self {
        self.request_timeout = request_timeout;
        self
    }

    fn send_url(&self) -> Result<Url, String> {
        verify_send_url(&self.endpoint, self.endpoint_mode)
    }
}

#[cfg(test)]
tokio::task_local! {
    static TEST_CONFIG_OVERRIDE: Option<Result<ResendConfig, String>>;
}

#[cfg(test)]
async fn with_test_config<F, T>(config: Result<ResendConfig, String>, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    TEST_CONFIG_OVERRIDE.scope(Some(config), fut).await
}

fn resolve_runtime_config() -> Result<ResendConfig, String> {
    resolve_runtime_config_with_lookup(|key| env::var(key).ok())
}

fn resolve_runtime_config_with_lookup<F>(lookup: F) -> Result<ResendConfig, String>
where
    F: Fn(&str) -> Option<String>,
{
    #[cfg(test)]
    if let Ok(Some(override_cfg)) = TEST_CONFIG_OVERRIDE.try_with(Clone::clone) {
        return override_cfg;
    }
    ResendConfig::from_lookup(lookup)
}

fn pinned_production_endpoint() -> Result<Url, String> {
    let url = Url::parse(RESEND_API_ORIGIN)
        .map_err(|_| "Failed to parse pinned Resend HTTPS endpoint".to_owned())?;
    if url.scheme() != "https"
        || url.host_str() != Some(RESEND_API_HOST)
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("Failed to pin HTTPS Resend endpoint".to_owned());
    }
    Ok(url)
}

#[cfg(test)]
fn is_loopback_host(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

#[cfg(test)]
fn validate_loopback_endpoint(raw: &str) -> Result<Url, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed != raw {
        return Err("Loopback Resend test endpoint must not be empty or padded".to_owned());
    }
    let url = Url::parse(trimmed)
        .map_err(|_| "Loopback Resend test endpoint must be a valid URL".to_owned())?;
    if url.scheme() != "http"
        || !is_loopback_host(&url)
        || url.port().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(
            "Loopback Resend test endpoint must be http://<loopback>:<port> without path or credentials"
                .to_owned(),
        );
    }
    Ok(url)
}

fn is_printable_non_whitespace_ascii(s: &str) -> bool {
    s.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

fn validate_api_key(raw: &str) -> Result<ResendApiKey, String> {
    if raw.len() < MIN_API_KEY_BYTES
        || raw.len() > MAX_API_KEY_BYTES
        || raw != raw.trim()
        || !is_printable_non_whitespace_ascii(raw)
        || !raw.starts_with("re_")
    {
        return Err(format!(
            "{API_KEY_ENV} must be a printable non-whitespace ASCII API key ({MIN_API_KEY_BYTES}..={MAX_API_KEY_BYTES} bytes)"
        ));
    }
    if HeaderValue::from_str(&format!("Bearer {raw}")).is_err() {
        return Err(format!(
            "{API_KEY_ENV} cannot be formatted as an HTTP Bearer credential"
        ));
    }
    Ok(ResendApiKey(raw.to_owned()))
}

pub(crate) fn parse_exact_uuid(raw: &str) -> Option<Uuid> {
    if raw.len() != 36 || raw != raw.trim() {
        return None;
    }
    Uuid::parse_str(raw).ok().filter(|u| !u.is_nil())
}

fn parse_secret_env_ref(field: &str, raw: &str) -> Result<String, String> {
    if raw.is_empty() || raw != raw.trim() || !is_printable_non_whitespace_ascii(raw) {
        return Err(format!(
            "{field} must be a trimmed server environment variable reference (env:COMET_RESEND_* or env:RESEND_*)"
        ));
    }
    let Some(var_name) = raw.strip_prefix("env:") else {
        return Err(format!(
            "{field} must be an env: server variable reference, never a raw secret"
        ));
    };
    if var_name.is_empty()
        || var_name.len() > MAX_ENV_REF_NAME_BYTES
        || !var_name.as_bytes()[0].is_ascii_uppercase()
        || !var_name
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(format!(
            "{field} must name an uppercase server environment variable"
        ));
    }
    let has_allowed_prefix = var_name
        .strip_prefix("COMET_RESEND_")
        .is_some_and(|rest| !rest.is_empty())
        || var_name
            .strip_prefix("RESEND_")
            .is_some_and(|rest| !rest.is_empty());
    if !has_allowed_prefix {
        return Err(format!(
            "{field} must reference a dedicated COMET_RESEND_* or RESEND_* variable"
        ));
    }
    if RESERVED_GLOBAL_RESEND_VARS.contains(&var_name) {
        return Err(format!(
            "{field} cannot reuse a reserved global or transactional Resend variable"
        ));
    }
    Ok(var_name.to_owned())
}

/// Validate and decode a Resend Svix webhook signing secret (`whsec_<standard-base64>`).
/// Rejects missing prefix, whitespace, invalid base64, short keys, periodic repeats,
/// sequential runs, and low-entropy placeholders.
pub(crate) fn parse_webhook_secret(raw: &str) -> Option<Vec<u8>> {
    if raw.len() > MAX_WEBHOOK_SECRET_LEN
        || raw != raw.trim()
        || !raw.bytes().all(|b| (0x21..=0x7e).contains(&b))
    {
        return None;
    }
    let encoded = raw.strip_prefix(WEBHOOK_SECRET_PREFIX)?;
    if encoded.is_empty() {
        return None;
    }
    let decoded = STANDARD.decode(encoded).ok()?;
    if !is_high_entropy_key(&decoded) {
        return None;
    }
    Some(decoded)
}

fn is_high_entropy_key(bytes: &[u8]) -> bool {
    let len = bytes.len();
    if !(MIN_DECODED_SECRET_BYTES..=MAX_DECODED_SECRET_BYTES).contains(&len) {
        return false;
    }

    let mut counts = [0usize; 256];
    let mut distinct = 0usize;
    for &b in bytes {
        if counts[b as usize] == 0 {
            distinct += 1;
        }
        counts[b as usize] += 1;
    }
    if distinct < MIN_SECRET_DISTINCT_BYTES {
        return false;
    }

    for period in 1..=(len / 2) {
        if len.is_multiple_of(period) && bytes.chunks(period).all(|chunk| chunk == &bytes[..period])
        {
            return false;
        }
    }

    let sequential_pairs = bytes
        .windows(2)
        .filter(|w| w[0].abs_diff(w[1]) <= 1)
        .count();
    if sequential_pairs * 4 >= (len - 1) * 3 {
        return false;
    }

    let total = len as f64;
    let shannon: f64 = counts
        .iter()
        .filter(|&&c| c > 0)
        .map(|&c| {
            let p = (c as f64) / total;
            -p * p.log2()
        })
        .sum();

    shannon >= MIN_SECRET_SHANNON_BITS_PER_BYTE
}

fn validate_dns_domain_name(raw: &str) -> Option<String> {
    if raw.is_empty() || raw != raw.trim() || raw.bytes().any(|b| b <= 0x20 || b >= 0x7f) {
        return None;
    }
    let lower = raw.to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".localhost") || !validate_dns_domain(&lower) {
        return None;
    }
    Some(lower)
}

fn validate_dns_domain(domain: &str) -> bool {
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
    // Reject all-numeric final labels (e.g. IPv4 literals like 127.0.0.1).
    last_label.len() >= 2 && !last_label.bytes().all(|b| b.is_ascii_digit())
}

pub(crate) fn validate_bare_email(label: &str, raw: &str) -> Result<String, String> {
    if raw.is_empty()
        || raw.len() > MAX_EMAIL_BYTES
        || raw != raw.trim()
        || raw.bytes().any(|b| b <= 0x20 || b >= 0x7f)
    {
        return Err(format!(
            "{label} must be a single bare ASCII email address without whitespace or control characters"
        ));
    }
    let mut parts = raw.split('@');
    let (Some(local), Some(domain), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(format!("{label} must be a single bare email address"));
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
        return Err(format!("{label} local part is invalid"));
    }
    if !validate_dns_domain(domain) {
        return Err(format!("{label} domain is invalid"));
    }
    Ok(raw.to_ascii_lowercase())
}

// ---------------------------------------------------------------------------
// Message & header validation + Resend POST /emails payload
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct SendEmailRequest<'a> {
    from: &'a str,
    to: [&'a str; 1],
    subject: &'a str,
    text: &'a str,
    html: &'a str,
    headers: BTreeMap<String, String>,
    tags: Vec<EmailTag<'a>>,
}

#[derive(Serialize)]
struct EmailTag<'a> {
    name: &'a str,
    value: String,
}

struct PreparedSend {
    body_bytes: Vec<u8>,
    idempotency_key: String,
}

#[derive(Deserialize)]
struct SendEmailResponse {
    id: Option<String>,
}

#[derive(Deserialize)]
struct ResendErrorBody {
    name: Option<String>,
    message: Option<String>,
}

fn validate_subject(subject: &str) -> Result<(), String> {
    if subject.trim().is_empty() {
        return Err("Email subject must not be empty".to_owned());
    }
    if subject.len() > MAX_SUBJECT_BYTES {
        return Err(format!(
            "Email subject exceeds {MAX_SUBJECT_BYTES}-byte limit"
        ));
    }
    if subject
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return Err(
            "Email subject must not contain control or line-separator characters".to_owned(),
        );
    }
    Ok(())
}

fn validate_body_part(label: &str, body: &str) -> Result<(), String> {
    if body.trim().is_empty() {
        return Err(format!(
            "Email {label} body must not be empty for multipart delivery"
        ));
    }
    if body.len() > MAX_BODY_PART_BYTES {
        return Err(format!(
            "Email {label} body exceeds {MAX_BODY_PART_BYTES}-byte limit"
        ));
    }
    if body.contains('\0') {
        return Err(format!("Email {label} body must not contain NUL bytes"));
    }
    Ok(())
}

fn validate_unsubscribe_url(raw: &str) -> Result<String, String> {
    if raw.is_empty() || raw != raw.trim() {
        return Err("unsubscribe_url must be a non-empty trimmed HTTPS URL".to_owned());
    }
    if !is_printable_non_whitespace_ascii(raw)
        || raw
            .bytes()
            .any(|b| matches!(b, b'<' | b'>' | b',' | b'"' | b'\\'))
    {
        return Err(
            "unsubscribe_url contains disallowed whitespace, control, or header-framing characters"
                .to_owned(),
        );
    }
    let parsed = Url::parse(raw)
        .map_err(|_| "unsubscribe_url must be a valid RFC 8058 https:// URL".to_owned())?;
    if parsed.scheme() != "https" {
        return Err(
            "unsubscribe_url must use https:// for RFC 8058 one-click unsubscribe".to_owned(),
        );
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("unsubscribe_url must not contain embedded credentials".to_owned());
    }
    if parsed.fragment().is_some() {
        return Err("unsubscribe_url must not contain a URL fragment".to_owned());
    }
    match parsed.host() {
        Some(url::Host::Domain(domain))
            if !domain.eq_ignore_ascii_case("localhost") && validate_dns_domain(domain) => {}
        _ => {
            return Err(
                "unsubscribe_url must target a valid domain name (not localhost or an IP literal)"
                    .to_owned(),
            );
        }
    }
    let header_value = format!("<{raw}>");
    if LIST_UNSUBSCRIBE_HEADER_NAME.len() + header_value.len() > MAX_MESSAGE_HEADER_COMBINED_BYTES {
        return Err("unsubscribe_url exceeds List-Unsubscribe header length limit".to_owned());
    }
    Ok(header_value)
}

fn validate_message_headers(headers: &[(&str, &str)]) -> Result<(), String> {
    let mut seen = BTreeSet::new();
    for &(name, value) in headers {
        if name.is_empty()
            || name.len() > MAX_MESSAGE_HEADER_NAME_BYTES
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err("Invalid email message header name".to_owned());
        }
        if value.is_empty()
            || value.len() > MAX_MESSAGE_HEADER_VALUE_BYTES
            || value != value.trim()
            || !value.bytes().all(|b| (0x20..=0x7e).contains(&b))
        {
            return Err(format!("Invalid email message header value for {name}"));
        }
        if name.len() + value.len() > MAX_MESSAGE_HEADER_COMBINED_BYTES {
            return Err(format!(
                "Email message header {name} exceeds combined {MAX_MESSAGE_HEADER_COMBINED_BYTES}-byte limit"
            ));
        }
        if !seen.insert(name.to_ascii_lowercase()) {
            return Err(format!("Duplicate email message header {name}"));
        }
    }
    Ok(())
}

fn validate_email_tag(name: &str, value: &str) -> Result<(), String> {
    let valid_part = |s: &str| {
        !s.is_empty()
            && s.len() <= MAX_TAG_BYTES
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    };
    if !valid_part(name) || !valid_part(value) {
        return Err("Invalid Resend email tag name or value".to_owned());
    }
    Ok(())
}

fn delivery_idempotency_key(delivery_id: Uuid) -> Result<String, String> {
    if delivery_id.is_nil() {
        return Err("Message delivery_id must be a non-nil UUID".to_owned());
    }
    let key = format!("{IDEMPOTENCY_KEY_PREFIX}{}", delivery_id.hyphenated());
    if key.is_empty()
        || key.len() > MAX_IDEMPOTENCY_KEY_BYTES
        || !is_printable_non_whitespace_ascii(&key)
    {
        return Err("Invalid Resend idempotency key".to_owned());
    }
    Ok(key)
}

fn prepare_send_with(
    sender_constraint: &SenderConstraint,
    workspace_tag: Option<Uuid>,
    m: &Message,
) -> Result<PreparedSend, String> {
    let validated_from = validate_bare_email("from", &m.from)?;
    sender_constraint.validate_from(&validated_from)?;
    let validated_to = validate_bare_email("to", &m.to)?;
    validate_subject(&m.subject)?;
    validate_body_part("text", &m.text)?;
    validate_body_part("html", &m.html)?;
    let idempotency_key = delivery_idempotency_key(m.delivery_id)?;

    let list_unsubscribe_value = validate_unsubscribe_url(&m.unsubscribe_url)?;
    let header_entries = [
        (
            LIST_UNSUBSCRIBE_HEADER_NAME,
            list_unsubscribe_value.as_str(),
        ),
        (ONE_CLICK_HEADER_NAME, ONE_CLICK_HEADER_VALUE),
    ];
    validate_message_headers(&header_entries)?;

    let mut headers = BTreeMap::new();
    for (name, value) in header_entries {
        headers.insert(name.to_owned(), value.to_owned());
    }

    let delivery_id_value = m.delivery_id.hyphenated().to_string();
    validate_email_tag(DELIVERY_ID_TAG_NAME, &delivery_id_value)?;

    let mut tags = Vec::with_capacity(if workspace_tag.is_some() { 2 } else { 1 });
    tags.push(EmailTag {
        name: DELIVERY_ID_TAG_NAME,
        value: delivery_id_value,
    });
    if let Some(workspace_id) = workspace_tag {
        if workspace_id.is_nil() {
            return Err("Workspace tag must be a non-nil UUID".to_owned());
        }
        let ws_val = workspace_id.hyphenated().to_string();
        validate_email_tag(WORKSPACE_ID_TAG_NAME, &ws_val)?;
        tags.push(EmailTag {
            name: WORKSPACE_ID_TAG_NAME,
            value: ws_val,
        });
    }

    let request = SendEmailRequest {
        from: &validated_from,
        to: [&validated_to],
        subject: &m.subject,
        text: &m.text,
        html: &m.html,
        headers,
        tags,
    };

    let body_bytes = serde_json::to_vec(&request)
        .map_err(|_| "Failed to serialize Resend send-email payload".to_owned())?;
    if body_bytes.len() > MAX_REQUEST_BODY_BYTES {
        return Err(format!(
            "Serialized Resend request payload exceeds {MAX_REQUEST_BODY_BYTES}-byte limit"
        ));
    }

    Ok(PreparedSend {
        body_bytes,
        idempotency_key,
    })
}

// ---------------------------------------------------------------------------
// HTTP transport & conservative response classification
// ---------------------------------------------------------------------------

fn build_http_client(
    mode: EndpointMode,
    connect_timeout: Duration,
    request_timeout: Duration,
) -> Result<Client, String> {
    let builder = Client::builder()
        .user_agent(concat!("Harksome/", env!("CARGO_PKG_VERSION")))
        .https_only(mode == EndpointMode::ProductionHttpsOnly)
        .redirect(redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(connect_timeout)
        .timeout(request_timeout);
    #[cfg(test)]
    let builder = if mode == EndpointMode::LoopbackHttpOnly {
        builder.no_proxy()
    } else {
        builder
    };
    builder
        .build()
        .map_err(|_| "Failed to initialize Resend HTTP client".to_owned())
}

fn production_http_client() -> Result<&'static Client, String> {
    static CLIENT: OnceLock<Result<Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            build_http_client(
                EndpointMode::ProductionHttpsOnly,
                DEFAULT_CONNECT_TIMEOUT,
                DEFAULT_REQUEST_TIMEOUT,
            )
        })
        .as_ref()
        .map_err(Clone::clone)
}

struct TransportTarget<'a> {
    url: Url,
    endpoint_mode: EndpointMode,
    api_key: &'a ResendApiKey,
    #[cfg(test)]
    connect_timeout: Duration,
    #[cfg(test)]
    request_timeout: Duration,
}

fn resolve_http_client(target: &TransportTarget<'_>) -> Result<Client, String> {
    match target.endpoint_mode {
        EndpointMode::ProductionHttpsOnly => production_http_client().cloned(),
        #[cfg(test)]
        EndpointMode::LoopbackHttpOnly => build_http_client(
            target.endpoint_mode,
            target.connect_timeout,
            target.request_timeout,
        ),
    }
}

async fn send_with_config(config: &ResendConfig, m: &Message) -> Outcome {
    let constraint = SenderConstraint::ExactAddress(config.from.clone());
    let prepared = match prepare_send_with(&constraint, None, m) {
        Ok(p) => p,
        Err(reason) => return Outcome::Rejected(reason),
    };
    submit(config, prepared).await
}

async fn send_with_workspace_config(config: &WorkspaceTransportConfig, m: &Message) -> Outcome {
    let prepared = match prepare_send_with(&config.sender_constraint, config.workspace_tag, m) {
        Ok(p) => p,
        Err(reason) => return Outcome::Rejected(reason),
    };
    let url = match config.send_url() {
        Ok(u) => u,
        Err(reason) => return Outcome::Paused(reason),
    };
    let target = TransportTarget {
        url,
        endpoint_mode: config.endpoint_mode,
        api_key: &config.api_key,
        #[cfg(test)]
        connect_timeout: config.connect_timeout,
        #[cfg(test)]
        request_timeout: config.request_timeout,
    };
    submit_target(&target, prepared).await
}

fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(ch),
        }
    }
    out
}

fn login_brand_icon_url(link: &str) -> Option<String> {
    let parsed = Url::parse(link).ok()?;
    if parsed.scheme() != "https"
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return None;
    }
    Some(format!(
        "{}/brand/apple-touch-icon.png",
        parsed.origin().ascii_serialization()
    ))
}

fn render_login_html(link: &str) -> String {
    let escaped_link = escape_html(link);
    let icon_cell = match login_brand_icon_url(link) {
        Some(icon_url) => format!(
            r#"<td style="padding:0 10px 0 0;vertical-align:middle"><img src="{}" width="32" height="32" alt="" style="display:block;width:32px;height:32px;border-radius:8px;border:0"></td>"#,
            escape_html(&icon_url),
        ),
        None => String::new(),
    };
    format!(
        concat!(
            r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Sign in to Harksome</title></head>"#,
            r#"<body style="margin:0;padding:32px 16px;background-color:#F6F5F2;font-family:'Public Sans','Helvetica Neue',Arial,sans-serif;color:#171719;-webkit-font-smoothing:antialiased">"#,
            r#"<table role="presentation" cellpadding="0" cellspacing="0" width="100%" style="max-width:520px;margin:0 auto;background-color:#FFFFFF;border:1px solid #E6E2DC;border-radius:16px;overflow:hidden">"#,
            r#"<tr><td style="height:4px;background-color:#FF542B;font-size:0;line-height:0">&nbsp;</td></tr>"#,
            r#"<tr><td style="padding:28px 28px 32px">"#,
            r#"<table role="presentation" cellpadding="0" cellspacing="0" style="margin:0 0 22px"><tr>{icon_cell}<td style="vertical-align:middle;font-size:17px;font-weight:700;letter-spacing:-0.025em;color:#171719">Harksome</td></tr></table>"#,
            r#"<h1 style="margin:0 0 12px;font-size:24px;line-height:1.2;font-weight:700;letter-spacing:-0.03em;color:#171719">Sign in to Harksome</h1>"#,
            r#"<p style="margin:0 0 24px;font-size:15px;line-height:1.55;color:#5E5C59">Open your Harksome workspace and select Continue to sign in.</p>"#,
            r#"<p style="margin:0 0 24px"><a href="{escaped_link}" style="display:inline-block;padding:12px 20px;background-color:#B63310;color:#FFFFFF;text-decoration:none;border-radius:8px;font-size:15px;font-weight:600;line-height:1.33">Open Harksome</a></p>"#,
            r#"<div style="margin:0 0 16px;padding:12px 14px;background-color:#FFF2DF;border-radius:8px;font-size:13px;line-height:1.5;color:#171719">This link works once and expires in 15 minutes.</div>"#,
            r#"<p style="margin:0;font-size:13px;line-height:1.5;color:#5E5C59">If you did not request this link, you can ignore this email.</p>"#,
            r#"</td></tr></table></body></html>"#
        ),
        icon_cell = icon_cell,
        escaped_link = escaped_link,
    )
}

// Transactional owner mail has a fixed purpose and no campaign hooks,
// unsubscribe headers, CRM records or caller-supplied content.
pub(super) async fn send_login(config: &ResendConfig, email: &str, link: &str) -> bool {
    let body = serde_json::json!({
        "from": format!("Harksome <{}>", config.from),
        "to": [email],
        "subject": "Sign in to Harksome",
        "text": format!("Open your Harksome workspace and select Continue to sign in. This link works once and expires in 15 minutes.\n\n{link}\n\nIf you did not request this link, you can ignore this email."),
        "html": render_login_html(link)
    });
    let prepared = PreparedSend {
        body_bytes: body.to_string().into_bytes(),
        idempotency_key: format!("comet-login/{}", Uuid::new_v4()),
    };
    matches!(submit(config, prepared).await, Outcome::Accepted(_))
}

async fn submit(config: &ResendConfig, prepared: PreparedSend) -> Outcome {
    let url = match config.send_url() {
        Ok(u) => u,
        Err(reason) => return Outcome::Paused(reason),
    };
    let target = TransportTarget {
        url,
        endpoint_mode: config.endpoint_mode,
        api_key: &config.api_key,
        #[cfg(test)]
        connect_timeout: config.connect_timeout,
        #[cfg(test)]
        request_timeout: config.request_timeout,
    };
    submit_target(&target, prepared).await
}

async fn submit_target(target: &TransportTarget<'_>, prepared: PreparedSend) -> Outcome {
    let mut http_headers = HeaderMap::new();
    http_headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    http_headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

    let Ok(mut auth_val) = HeaderValue::from_str(&format!("Bearer {}", target.api_key.as_str()))
    else {
        return Outcome::Paused("Invalid Authorization header value".to_owned());
    };
    auth_val.set_sensitive(true);
    http_headers.insert(AUTHORIZATION, auth_val);

    let Ok(idem_val) = HeaderValue::from_str(&prepared.idempotency_key) else {
        return Outcome::Paused("Invalid Idempotency-Key header value".to_owned());
    };
    http_headers.insert(
        HeaderName::from_static(IDEMPOTENCY_KEY_HEADER_NAME),
        idem_val,
    );

    let client = match resolve_http_client(target) {
        Ok(c) => c,
        Err(reason) => return Outcome::Paused(reason),
    };

    // Single attempt only; redirects and retries are disabled at the HTTP client level.
    let response = match client
        .post(target.url.clone())
        .headers(http_headers)
        .body(prepared.body_bytes)
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(_) => return Outcome::Unknown,
    };

    let status = response.status();
    let body = match read_bounded_body(response, MAX_RESPONSE_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(()) => return Outcome::Unknown,
    };

    classify_response(status, &body)
}

async fn read_bounded_body(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, ()> {
    if response
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(());
    }
    let mut buf = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| ())? {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(());
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

fn parse_resend_message_id(raw: &str) -> Option<String> {
    if raw.len() != 36 {
        return None;
    }
    let parsed = Uuid::parse_str(raw).ok()?;
    if parsed.is_nil() {
        return None;
    }
    let canonical = parsed.hyphenated().to_string();
    if !raw.eq_ignore_ascii_case(&canonical) {
        return None;
    }
    Some(canonical)
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|&needle| haystack.contains(needle))
}

fn paused_reason_for_error(
    err_name: Option<&str>,
    err_msg_lower: Option<&str>,
) -> Option<&'static str> {
    if let Some(name) = err_name {
        let by_name = match name {
            "missing_api_key" => Some("Resend authentication failed (missing_api_key)"),
            "invalid_api_key" => Some("Resend authentication failed (invalid_api_key)"),
            "restricted_api_key" => Some("Resend authorization failed (restricted_api_key)"),
            "suspended_api_key" => Some("Resend account API key suspended (suspended_api_key)"),
            "invalid_access" | "security_error" => {
                Some("Resend authorization failed (security_error)")
            }
            "invalid_from_address" => {
                Some("Resend sender identity rejected (invalid_from_address)")
            }
            "invalid_idempotency_key" => {
                Some("Resend rejected idempotency key (invalid_idempotency_key)")
            }
            "daily_quota_exceeded" | "monthly_quota_exceeded" => {
                Some("Resend sending quota exceeded")
            }
            "account_suspended" | "sending_paused" => Some("Resend account sending paused"),
            "missing_required_field" | "missing_required_parameter" => {
                Some("Resend rejected request configuration (missing_required_field)")
            }
            "not_found" => Some("Resend resource not found (not_found)"),
            "method_not_allowed" => {
                Some("Resend endpoint configuration error (method_not_allowed)")
            }
            _ => None,
        };
        if by_name.is_some() {
            return by_name;
        }
    }

    let msg = err_msg_lower?;

    // Check account, domain verification, sandbox, API key, sender, and idempotency signals
    // BEFORE recipient patterns so messages like "To send emails to other recipients, please
    // verify a domain" always pause the account instead of failing individual recipients.
    if contains_any(
        msg,
        &[
            "not verified",
            "unverified",
            "verify a domain",
            "verify your domain",
            "testing emails",
            "own email address",
        ],
    ) {
        return Some("Resend sender domain or identity not verified");
    }
    if contains_any(
        msg,
        &[
            "api key",
            "api_key",
            "unauthorized",
            "forbidden",
            "permission",
        ],
    ) {
        return Some("Resend authentication or authorization failed");
    }
    if contains_any(
        msg,
        &[
            "sending is paused",
            "sending paused",
            "sending disabled",
            "account suspended",
            "quota exceeded",
            "plan limit",
            "billing",
            "subscription",
        ],
    ) || (msg.contains("account")
        && contains_any(
            msg,
            &[
                "suspend", "pause", "disable", "block", "restrict", "lock", "limit", "quota",
                "payment",
            ],
        ))
    {
        return Some("Resend account sending paused or restricted");
    }
    if contains_any(
        msg,
        &[
            "`from`",
            "'from'",
            "\"from\"",
            "from field",
            "from address",
            "from domain",
            "sender address",
            "sender domain",
            "sender email",
        ],
    ) {
        return Some("Resend sender identity rejected");
    }
    if msg.contains("idempotency") {
        return Some("Resend rejected idempotency key");
    }

    None
}

fn rejected_reason_for_message(err_msg_lower: Option<&str>) -> Option<&'static str> {
    let msg = err_msg_lower?;

    if contains_any(
        msg,
        &[
            "`to`",
            "'to'",
            "\"to\"",
            "to field",
            "to address",
            "to email",
            "recipient",
            "suppress",
            "bounce",
            "complaint",
            "complained",
            "unsubscribed",
            "mailbox",
            "invalid email",
            "invalid address",
        ],
    ) {
        return Some("Resend rejected recipient address");
    }

    if contains_any(
        msg,
        &[
            "`subject`",
            "'subject'",
            "\"subject\"",
            "subject field",
            "subject line",
            "`html`",
            "'html'",
            "\"html\"",
            "html body",
            "html content",
            "`text`",
            "'text'",
            "\"text\"",
            "text body",
            "text content",
            "too large",
            "size limit",
            "exceeds maximum",
        ],
    ) {
        return Some("Resend rejected message content");
    }

    None
}

fn classify_response(status: StatusCode, body: &[u8]) -> Outcome {
    if status.is_success() {
        let Ok(parsed) = serde_json::from_slice::<SendEmailResponse>(body) else {
            return Outcome::Unknown;
        };
        return match parsed.id.as_deref().and_then(parse_resend_message_id) {
            Some(id) => Outcome::Accepted(id),
            None => Outcome::Unknown,
        };
    }

    if status.is_redirection()
        || status.is_server_error()
        || matches!(status, StatusCode::REQUEST_TIMEOUT | StatusCode::CONFLICT)
    {
        return Outcome::Unknown;
    }

    let parsed_err = serde_json::from_slice::<ResendErrorBody>(body).ok();
    let err_name = parsed_err
        .as_ref()
        .and_then(|e| e.name.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let err_msg_lower = parsed_err
        .as_ref()
        .and_then(|e| e.message.as_deref())
        .map(str::to_ascii_lowercase);

    // All 401/403 authentication and authorization failures pause delivery without echoing body text.
    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        let reason = paused_reason_for_error(err_name, err_msg_lower.as_deref()).unwrap_or(
            if status == StatusCode::UNAUTHORIZED {
                "Resend authentication failed (HTTP 401)"
            } else {
                "Resend authorization failed (HTTP 403)"
            },
        );
        return Outcome::Paused(reason.to_owned());
    }

    // Resend reports both temporary throughput limits and exhausted plan
    // quotas as 429. Only temporary limits should consume retry attempts.
    if status == StatusCode::TOO_MANY_REQUESTS {
        return match paused_reason_for_error(err_name, None) {
            Some(reason) => Outcome::Paused(reason.to_owned()),
            None => Outcome::Throttled,
        };
    }
    if matches!(err_name, Some("rate_limit_exceeded")) {
        return Outcome::Throttled;
    }

    if matches!(
        err_name,
        Some("concurrent_idempotent_requests" | "invalid_idempotent_request")
    ) {
        return Outcome::Unknown;
    }

    if matches!(
        status,
        StatusCode::PAYMENT_REQUIRED
            | StatusCode::NOT_FOUND
            | StatusCode::METHOD_NOT_ALLOWED
            | StatusCode::UNSUPPORTED_MEDIA_TYPE
    ) {
        let reason =
            paused_reason_for_error(err_name, err_msg_lower.as_deref()).unwrap_or(match status {
                StatusCode::PAYMENT_REQUIRED => {
                    "Resend account billing or quota requires attention (HTTP 402)"
                }
                StatusCode::NOT_FOUND => "Resend resource not found (HTTP 404)",
                StatusCode::METHOD_NOT_ALLOWED => "Resend endpoint configuration error (HTTP 405)",
                _ => "Resend endpoint configuration error (HTTP 415)",
            });
        return Outcome::Paused(reason.to_owned());
    }

    if status == StatusCode::PAYLOAD_TOO_LARGE {
        return Outcome::Rejected("Resend rejected oversized message (HTTP 413)".to_owned());
    }

    if matches!(
        status,
        StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
    ) {
        if let Some(reason) = paused_reason_for_error(err_name, err_msg_lower.as_deref()) {
            return Outcome::Paused(reason.to_owned());
        }
        if let Some(reason) = rejected_reason_for_message(err_msg_lower.as_deref()) {
            return Outcome::Rejected(reason.to_owned());
        }
        // Conservative fallback: never permanently fail individual recipients on an
        // unclassified 400/422 that could reflect an account or configuration error.
        let reason = if status == StatusCode::BAD_REQUEST {
            "Resend rejected request (unclassified HTTP 400)"
        } else {
            "Resend rejected request (unclassified HTTP 422)"
        };
        return Outcome::Paused(reason.to_owned());
    }

    Outcome::Unknown
}
