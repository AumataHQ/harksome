//! Deployable Stripe REST client, webhook signature verification, and durable subscription
//! reconciliation for Harksome organizations with strict test/live environment separation.
//!
//! Security and billing invariants:
//! - Disabled by default. Existing test mode requires all four `COMET_STRIPE_TEST_KEY`
//!   (`sk_test_...`), `COMET_STRIPE_WEBHOOK_SECRET`, `COMET_STRIPE_STARTER_PRICE`, and
//!   `COMET_STRIPE_AGENCY_PRICE` variables with no live Stripe configuration mixed in.
//! - Live mode defaults fail closed and requires the explicit operator opt-in
//!   `COMET_STRIPE_LIVE_BILLING=enabled`, all four separate live variables
//!   (`COMET_STRIPE_LIVE_KEY` starting with `sk_live_`, `COMET_STRIPE_LIVE_WEBHOOK_SECRET`,
//!   `COMET_STRIPE_LIVE_STARTER_PRICE`, `COMET_STRIPE_LIVE_AGENCY_PRICE`), a valid
//!   `RAILWAY_PUBLIC_DOMAIN`, and zero test Stripe variables present.
//! - `COMET_STRIPE_BILLING_DISABLED` immediately disables all billing actions and webhooks.
//! - Test and live environments are strictly isolated at configuration, API (`livemode`),
//!   checkout session prefix (`cs_live_` vs test), webhook signature/envelope, and PostgreSQL
//!   schema (`stripe_mode` + composite foreign keys) boundaries. Organizations bound to one
//!   Stripe mode can never mix with the other mode or old untracked subscriptions.
//! - Production Stripe calls are strictly pinned to `https://api.stripe.com/v1/...` with TLS-only
//!   enforcement, redirects disabled, automatic retries disabled, explicit timeouts, and bounded
//!   response reads.
//! - Checkout and Billing Portal return URLs are derived exclusively from `RAILWAY_PUBLIC_DOMAIN`.
//!   Redirect returns never grant or modify access.
//! - Organization ownership is verified server-side from the authenticated `org` argument,
//!   `organizations`, `workspaces`, `workspace_members`, and `actors.enabled`. Client input never
//!   controls organization, customer, price, or redirect destinations.
//! - Plans are mapped exclusively from trusted Starter and Agency price IDs for the active mode;
//!   metadata plan names are never trusted.
//! - `internal` organizations are immutable to all billing actions and webhooks.
//! - Webhook processing verifies `Stripe-Signature` HMAC-SHA256 in constant time before JSON
//!   parsing, deduplicates durably by Stripe event ID, rejects stale/out-of-order overwrites, and
//!   prevents duplicate active customer subscriptions.

#[cfg(test)]
#[path = "billing_test.rs"]
mod tests;

use anyhow::{Result, anyhow, bail, ensure};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use hmac::{Hmac, Mac};
use reqwest::{
    Client,
    header::{
        ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap as ReqHeaderMap,
        HeaderName as ReqHeaderName, HeaderValue as ReqHeaderValue,
    },
    redirect,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use std::env;
use std::fmt;
use std::sync::OnceLock;
use std::time::Duration;
use url::Url;
use uuid::Uuid;

type HmacSha256 = Hmac<Sha256>;

const STRIPE_WEBHOOK_PATH: &str = "/webhooks/stripe";
const STRIPE_SIGNATURE_HEADER: &str = "stripe-signature";
const STRIPE_API_HOST: &str = "api.stripe.com";
const STRIPE_API_ORIGIN: &str = "https://api.stripe.com";
const IDEMPOTENCY_KEY_HEADER: &str = "idempotency-key";

const STRIPE_BILLING_DISABLED_ENV: &str = "COMET_STRIPE_BILLING_DISABLED";

const STRIPE_KEY_ENV: &str = "COMET_STRIPE_TEST_KEY";
const STRIPE_WEBHOOK_SECRET_ENV: &str = "COMET_STRIPE_WEBHOOK_SECRET";
const STRIPE_STARTER_PRICE_ENV: &str = "COMET_STRIPE_STARTER_PRICE";
const STRIPE_AGENCY_PRICE_ENV: &str = "COMET_STRIPE_AGENCY_PRICE";

const STRIPE_LIVE_BILLING_ENV: &str = "COMET_STRIPE_LIVE_BILLING";
const STRIPE_LIVE_KEY_ENV: &str = "COMET_STRIPE_LIVE_KEY";
const STRIPE_LIVE_WEBHOOK_SECRET_ENV: &str = "COMET_STRIPE_LIVE_WEBHOOK_SECRET";
const STRIPE_LIVE_STARTER_PRICE_ENV: &str = "COMET_STRIPE_LIVE_STARTER_PRICE";
const STRIPE_LIVE_AGENCY_PRICE_ENV: &str = "COMET_STRIPE_LIVE_AGENCY_PRICE";

const RAILWAY_PUBLIC_DOMAIN_ENV: &str = "RAILWAY_PUBLIC_DOMAIN";

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

const MAX_WEBHOOK_BODY_BYTES: usize = 524_288;
const MAX_STRIPE_RESPONSE_BYTES: usize = 262_144;
const MAX_SIGNATURE_HEADER_BYTES: usize = 4_096;
const MAX_SIGNATURE_ITEMS: usize = 32;
const MAX_REMOTE_SUB_PAGES: usize = 5;
const STRIPE_TIMESTAMP_TOLERANCE_SECS: u64 = 300;
const MIN_OPEN_CHECKOUT_TTL_MINS: i64 = 5;
const MAX_EMAIL_BYTES: usize = 320;
const MAX_LOCAL_PART_BYTES: usize = 64;
const MAX_DOMAIN_BYTES: usize = 253;
const MAX_REDIRECT_URL_BYTES: usize = 2_048;

/// Public router exposing the signed Stripe webhook endpoint (`POST /webhooks/stripe`).
pub(crate) fn routes(db: PgPool) -> Router {
    routes_with_source(db, ConfigSource::Env)
}

#[cfg(test)]
fn routes_with_config(db: PgPool, config: Option<StripeConfig>) -> Router {
    let resolution = match config {
        Some(cfg) => ConfigResolution::Active(Box::new(cfg)),
        None => ConfigResolution::Inactive(ConfigIssue::Unconfigured),
    };
    routes_with_source(db, ConfigSource::Fixed(Box::new(resolution)))
}

#[cfg(test)]
fn routes_with_resolution(db: PgPool, resolution: ConfigResolution) -> Router {
    routes_with_source(db, ConfigSource::Fixed(Box::new(resolution)))
}

fn routes_with_source(db: PgPool, config: ConfigSource) -> Router {
    Router::new()
        .route(STRIPE_WEBHOOK_PATH, post(stripe_webhook_handler))
        .layer(DefaultBodyLimit::max(MAX_WEBHOOK_BODY_BYTES))
        .with_state(BillingWebhookState { db, config })
}

/// Execute an authorized organization owner billing action:
/// - `"billing_status"` -> `{"mode": "test" | "live" | "unconfigured", "customer": bool, ...}`
/// - `"checkout"` `{"plan": "starter" | "agency"}` -> `{"url": "https://...", "mode": ..., ...}`
/// - `"portal"` `{}` -> `{"url": "https://...", "mode": ...}`
pub(crate) async fn manage(
    db: &PgPool,
    org: Uuid,
    email: &str,
    action: &str,
    input: &Value,
) -> Result<Value> {
    let resolution = resolve_runtime_config_resolution();
    manage_with_resolution(db, org, email, action, input, &resolution).await
}

// ---------------------------------------------------------------------------
// Configuration & strict test/live environment separation
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StripeMode {
    Test,
    Live,
}

impl StripeMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Test => "test",
            Self::Live => "live",
        }
    }

    fn is_live(self) -> bool {
        self == Self::Live
    }

    fn parse_db(raw: &str) -> Option<Self> {
        match raw {
            "test" => Some(Self::Test),
            "live" => Some(Self::Live),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConfigIssue {
    Disabled,
    Unconfigured,
    MissingDomain,
    Misconfigured,
}

impl ConfigIssue {
    fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Unconfigured => "unconfigured",
            Self::MissingDomain => "missing_domain",
            Self::Misconfigured => "misconfigured",
        }
    }

    fn action_error(self) -> &'static str {
        match self {
            Self::Disabled => "Stripe billing is disabled",
            Self::Unconfigured => "Stripe billing is not configured",
            Self::MissingDomain => "Stripe billing requires RAILWAY_PUBLIC_DOMAIN",
            Self::Misconfigured => "Stripe billing configuration is invalid",
        }
    }
}

#[derive(Clone, Debug)]
enum ConfigResolution {
    Active(Box<StripeConfig>),
    Inactive(ConfigIssue),
}

#[derive(Clone, PartialEq, Eq)]
struct StripeApiKey(String);

impl StripeApiKey {
    fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for StripeApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Clone, PartialEq, Eq)]
struct StripeWebhookSecret(String);

impl StripeWebhookSecret {
    fn as_bytes(&self) -> &[u8] {
        self.0.as_bytes()
    }
}

impl fmt::Debug for StripeWebhookSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EndpointMode {
    ProductionHttpsOnly,
    #[cfg(test)]
    LoopbackHttpOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BillingPlan {
    Starter,
    Agency,
}

impl BillingPlan {
    fn parse_requested(value: &Value) -> Result<Self> {
        match value.get("plan").and_then(Value::as_str) {
            Some("starter") => Ok(Self::Starter),
            Some("agency") => Ok(Self::Agency),
            _ => bail!("Plan must be either 'starter' or 'agency'"),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Starter => "starter",
            Self::Agency => "agency",
        }
    }
}

#[derive(Clone)]
struct StripeConfig {
    mode: StripeMode,
    endpoint: Url,
    endpoint_mode: EndpointMode,
    api_key: StripeApiKey,
    webhook_secret: StripeWebhookSecret,
    starter_price: String,
    agency_price: String,
    origin: Option<String>,
    connect_timeout: Duration,
    request_timeout: Duration,
}

impl fmt::Debug for StripeConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StripeConfig")
            .field("mode", &self.mode)
            .field("endpoint", &self.endpoint.as_str())
            .field("endpoint_mode", &self.endpoint_mode)
            .field("api_key", &self.api_key)
            .field("webhook_secret", &self.webhook_secret)
            .field("starter_price", &self.starter_price)
            .field("agency_price", &self.agency_price)
            .field("origin", &self.origin)
            .field("connect_timeout", &self.connect_timeout)
            .field("request_timeout", &self.request_timeout)
            .finish()
    }
}

fn is_non_empty(val: Option<&str>) -> bool {
    val.is_some_and(|s| !s.is_empty())
}

fn is_billing_disabled_flag(raw: Option<&str>) -> bool {
    !matches!(raw, None | Some("") | Some("0") | Some("false"))
}

impl StripeConfig {
    fn resolve_from_env() -> ConfigResolution {
        Self::resolve_from_lookup(|key| env::var(key).ok())
    }

    #[cfg(test)]
    fn from_lookup<F>(lookup: F) -> Option<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        match Self::resolve_from_lookup(lookup) {
            ConfigResolution::Active(cfg) => Some(*cfg),
            ConfigResolution::Inactive(_) => None,
        }
    }

    fn resolve_from_lookup<F>(lookup: F) -> ConfigResolution
    where
        F: Fn(&str) -> Option<String>,
    {
        if is_billing_disabled_flag(lookup(STRIPE_BILLING_DISABLED_ENV).as_deref()) {
            return ConfigResolution::Inactive(ConfigIssue::Disabled);
        }

        let raw_test_key = lookup(STRIPE_KEY_ENV);
        let raw_test_secret = lookup(STRIPE_WEBHOOK_SECRET_ENV);
        let raw_test_starter = lookup(STRIPE_STARTER_PRICE_ENV);
        let raw_test_agency = lookup(STRIPE_AGENCY_PRICE_ENV);

        let raw_live_opt_in = lookup(STRIPE_LIVE_BILLING_ENV);
        let raw_live_key = lookup(STRIPE_LIVE_KEY_ENV);
        let raw_live_secret = lookup(STRIPE_LIVE_WEBHOOK_SECRET_ENV);
        let raw_live_starter = lookup(STRIPE_LIVE_STARTER_PRICE_ENV);
        let raw_live_agency = lookup(STRIPE_LIVE_AGENCY_PRICE_ENV);

        let any_test_var = is_non_empty(raw_test_key.as_deref())
            || is_non_empty(raw_test_secret.as_deref())
            || is_non_empty(raw_test_starter.as_deref())
            || is_non_empty(raw_test_agency.as_deref());
        let any_live_var = is_non_empty(raw_live_key.as_deref())
            || is_non_empty(raw_live_secret.as_deref())
            || is_non_empty(raw_live_starter.as_deref())
            || is_non_empty(raw_live_agency.as_deref());

        // Never allow test and live Stripe credentials or prices to coexist in one service.
        if any_test_var && any_live_var {
            return ConfigResolution::Inactive(ConfigIssue::Misconfigured);
        }

        let live_requested = match raw_live_opt_in.as_deref() {
            None | Some("") | Some("disabled") | Some("off") => false,
            Some("enabled") => true,
            Some(_) => return ConfigResolution::Inactive(ConfigIssue::Misconfigured),
        };

        let raw_domain = lookup(RAILWAY_PUBLIC_DOMAIN_ENV);
        let origin = match raw_domain.as_deref() {
            None | Some("") => None,
            Some(raw) if crate::site::production(raw) => {
                Some(format!("https://{}", crate::site::APP))
            }
            Some(raw) => match validate_railway_origin(raw) {
                Some(valid) => Some(valid),
                None => return ConfigResolution::Inactive(ConfigIssue::Misconfigured),
            },
        };

        let Some(endpoint) = pinned_stripe_endpoint() else {
            return ConfigResolution::Inactive(ConfigIssue::Misconfigured);
        };

        if live_requested {
            if any_test_var {
                return ConfigResolution::Inactive(ConfigIssue::Misconfigured);
            }
            if origin.is_none() {
                return ConfigResolution::Inactive(ConfigIssue::MissingDomain);
            }
            let (Some(raw_key), Some(raw_secret), Some(raw_starter), Some(raw_agency)) = (
                raw_live_key,
                raw_live_secret,
                raw_live_starter,
                raw_live_agency,
            ) else {
                return ConfigResolution::Inactive(ConfigIssue::Misconfigured);
            };
            let Some(api_key) = validate_stripe_api_key(StripeMode::Live, &raw_key) else {
                return ConfigResolution::Inactive(ConfigIssue::Misconfigured);
            };
            let Some(webhook_secret) = validate_webhook_secret(&raw_secret) else {
                return ConfigResolution::Inactive(ConfigIssue::Misconfigured);
            };
            let Some(starter_price) = validate_price_id(&raw_starter) else {
                return ConfigResolution::Inactive(ConfigIssue::Misconfigured);
            };
            let Some(agency_price) = validate_price_id(&raw_agency) else {
                return ConfigResolution::Inactive(ConfigIssue::Misconfigured);
            };
            if starter_price == agency_price {
                return ConfigResolution::Inactive(ConfigIssue::Misconfigured);
            }
            return ConfigResolution::Active(Box::new(Self {
                mode: StripeMode::Live,
                endpoint,
                endpoint_mode: EndpointMode::ProductionHttpsOnly,
                api_key,
                webhook_secret,
                starter_price,
                agency_price,
                origin,
                connect_timeout: DEFAULT_CONNECT_TIMEOUT,
                request_timeout: DEFAULT_REQUEST_TIMEOUT,
            }));
        }

        if any_live_var {
            let issue = if matches!(raw_live_opt_in.as_deref(), Some("disabled" | "off")) {
                ConfigIssue::Disabled
            } else {
                ConfigIssue::Unconfigured
            };
            return ConfigResolution::Inactive(issue);
        }

        if !any_test_var {
            return ConfigResolution::Inactive(ConfigIssue::Unconfigured);
        }

        let (Some(raw_key), Some(raw_secret), Some(raw_starter), Some(raw_agency)) = (
            raw_test_key,
            raw_test_secret,
            raw_test_starter,
            raw_test_agency,
        ) else {
            return ConfigResolution::Inactive(ConfigIssue::Misconfigured);
        };
        let Some(api_key) = validate_stripe_api_key(StripeMode::Test, &raw_key) else {
            return ConfigResolution::Inactive(ConfigIssue::Misconfigured);
        };
        let Some(webhook_secret) = validate_webhook_secret(&raw_secret) else {
            return ConfigResolution::Inactive(ConfigIssue::Misconfigured);
        };
        let Some(starter_price) = validate_price_id(&raw_starter) else {
            return ConfigResolution::Inactive(ConfigIssue::Misconfigured);
        };
        let Some(agency_price) = validate_price_id(&raw_agency) else {
            return ConfigResolution::Inactive(ConfigIssue::Misconfigured);
        };
        if starter_price == agency_price {
            return ConfigResolution::Inactive(ConfigIssue::Misconfigured);
        }

        ConfigResolution::Active(Box::new(Self {
            mode: StripeMode::Test,
            endpoint,
            endpoint_mode: EndpointMode::ProductionHttpsOnly,
            api_key,
            webhook_secret,
            starter_price,
            agency_price,
            origin,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
        }))
    }

    #[cfg(test)]
    fn loopback_for_testing(
        base_url: &str,
        api_key: &str,
        webhook_secret: &str,
        starter_price: &str,
        agency_price: &str,
        railway_domain: Option<&str>,
    ) -> Result<Self> {
        Self::loopback_for_testing_with_mode(
            StripeMode::Test,
            base_url,
            api_key,
            webhook_secret,
            starter_price,
            agency_price,
            railway_domain,
        )
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn loopback_for_testing_with_mode(
        mode: StripeMode,
        base_url: &str,
        api_key: &str,
        webhook_secret: &str,
        starter_price: &str,
        agency_price: &str,
        railway_domain: Option<&str>,
    ) -> Result<Self> {
        let endpoint = validate_loopback_endpoint(base_url)
            .ok_or_else(|| anyhow!("Invalid loopback Stripe endpoint"))?;
        let api_key = validate_stripe_api_key(mode, api_key)
            .ok_or_else(|| anyhow!("Invalid Stripe API key for mode"))?;
        let webhook_secret = validate_webhook_secret(webhook_secret)
            .ok_or_else(|| anyhow!("Invalid Stripe webhook secret"))?;
        let starter_price = validate_price_id(starter_price)
            .ok_or_else(|| anyhow!("Invalid Stripe starter price ID"))?;
        let agency_price = validate_price_id(agency_price)
            .ok_or_else(|| anyhow!("Invalid Stripe agency price ID"))?;
        ensure!(
            starter_price != agency_price,
            "Starter and agency Stripe price IDs must differ"
        );
        let origin = match railway_domain {
            None | Some("") => None,
            Some(domain) => Some(
                validate_railway_origin(domain)
                    .ok_or_else(|| anyhow!("Invalid RAILWAY_PUBLIC_DOMAIN"))?,
            ),
        };
        Ok(Self {
            mode,
            endpoint,
            endpoint_mode: EndpointMode::LoopbackHttpOnly,
            api_key,
            webhook_secret,
            starter_price,
            agency_price,
            origin,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
        })
    }

    fn manage_origin(&self) -> Option<&str> {
        self.origin.as_deref()
    }

    fn price_for_plan(&self, plan: BillingPlan) -> &str {
        match plan {
            BillingPlan::Starter => &self.starter_price,
            BillingPlan::Agency => &self.agency_price,
        }
    }

    fn plan_for_price(&self, price_id: &str) -> Option<BillingPlan> {
        if price_id == self.starter_price {
            Some(BillingPlan::Starter)
        } else if price_id == self.agency_price {
            Some(BillingPlan::Agency)
        } else {
            None
        }
    }

    fn api_url(&self, path_and_query: &str) -> Result<Url> {
        ensure!(
            path_and_query.starts_with("/v1/"),
            "Stripe API path must start with /v1/"
        );
        let url = self
            .endpoint
            .join(path_and_query)
            .map_err(|_| anyhow!("Failed to build Stripe API URL"))?;
        ensure!(
            url.path().starts_with("/v1/")
                && url.fragment().is_none()
                && url.username().is_empty()
                && url.password().is_none(),
            "Stripe API URL failed validation"
        );
        match self.endpoint_mode {
            EndpointMode::ProductionHttpsOnly => {
                ensure!(
                    url.scheme() == "https"
                        && url.host_str() == Some(STRIPE_API_HOST)
                        && url.port().is_none(),
                    "Stripe production endpoint failed host pinning check"
                );
            }
            #[cfg(test)]
            EndpointMode::LoopbackHttpOnly => {
                ensure!(
                    url.scheme() == "http" && is_loopback_host(&url),
                    "Stripe test endpoint must remain on loopback HTTP"
                );
            }
        }
        Ok(url)
    }
}

#[derive(Clone)]
enum ConfigSource {
    Env,
    #[cfg(test)]
    Fixed(Box<ConfigResolution>),
}

impl ConfigSource {
    fn load(&self) -> ConfigResolution {
        match self {
            Self::Env => resolve_runtime_config_resolution(),
            #[cfg(test)]
            Self::Fixed(res) => (**res).clone(),
        }
    }
}

#[derive(Clone)]
struct BillingWebhookState {
    db: PgPool,
    config: ConfigSource,
}

#[cfg(test)]
tokio::task_local! {
    static TEST_CONFIG_OVERRIDE: Option<ConfigResolution>;
}

#[cfg(test)]
async fn with_test_config<F, T>(config: Option<StripeConfig>, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    let res = match config {
        Some(cfg) => ConfigResolution::Active(Box::new(cfg)),
        None => ConfigResolution::Inactive(ConfigIssue::Unconfigured),
    };
    with_test_resolution(res, fut).await
}

#[cfg(test)]
async fn with_test_resolution<F, T>(resolution: ConfigResolution, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    TEST_CONFIG_OVERRIDE.scope(Some(resolution), fut).await
}

fn resolve_runtime_config_resolution() -> ConfigResolution {
    #[cfg(test)]
    if let Ok(Some(override_res)) = TEST_CONFIG_OVERRIDE.try_with(Clone::clone) {
        return override_res;
    }
    StripeConfig::resolve_from_env()
}

fn pinned_stripe_endpoint() -> Option<Url> {
    let url = Url::parse(STRIPE_API_ORIGIN).ok()?;
    if url.scheme() != "https"
        || url.host_str() != Some(STRIPE_API_HOST)
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    Some(url)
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
fn validate_loopback_endpoint(raw: &str) -> Option<Url> {
    if raw.is_empty() || raw != raw.trim() {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    if url.scheme() != "http"
        || !is_loopback_host(&url)
        || url.port().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    Some(url)
}

fn is_printable_non_whitespace_ascii(s: &str) -> bool {
    s.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

fn validate_stripe_api_key(mode: StripeMode, raw: &str) -> Option<StripeApiKey> {
    let prefix = match mode {
        StripeMode::Test => "sk_test_",
        StripeMode::Live => "sk_live_",
    };
    if !(12..=256).contains(&raw.len())
        || raw != raw.trim()
        || !is_printable_non_whitespace_ascii(raw)
        || !raw.starts_with(prefix)
    {
        return None;
    }
    ReqHeaderValue::from_str(&format!("Bearer {raw}")).ok()?;
    Some(StripeApiKey(raw.to_owned()))
}

fn validate_webhook_secret(raw: &str) -> Option<StripeWebhookSecret> {
    if !(14..=256).contains(&raw.len())
        || raw != raw.trim()
        || !is_printable_non_whitespace_ascii(raw)
        || !raw.starts_with("whsec_")
    {
        return None;
    }
    Some(StripeWebhookSecret(raw.to_owned()))
}

fn validate_price_id(raw: &str) -> Option<String> {
    validate_stripe_id(raw, "price_", 8).map(str::to_owned)
}

fn validate_checkout_session_id(mode: StripeMode, raw: &str) -> Option<&str> {
    match mode {
        StripeMode::Test => {
            validate_stripe_id(raw, "cs_", 5).filter(|s| !s.starts_with("cs_live_"))
        }
        StripeMode::Live => validate_stripe_id(raw, "cs_live_", 9),
    }
}

fn validate_stripe_id<'a>(raw: &'a str, prefix: &str, min_len: usize) -> Option<&'a str> {
    if !(min_len..=128).contains(&raw.len())
        || raw != raw.trim()
        || !raw.starts_with(prefix)
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return None;
    }
    Some(raw)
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
    last_label.len() >= 2 && !last_label.bytes().all(|b| b.is_ascii_digit())
}

fn validate_railway_origin(raw: &str) -> Option<String> {
    if raw.is_empty() || raw != raw.trim() || !validate_dns_domain(raw) {
        return None;
    }
    let lower = raw.to_ascii_lowercase();
    let origin = format!("https://{lower}");
    let parsed = Url::parse(&origin).ok()?;
    if parsed.scheme() != "https"
        || parsed.host_str() != Some(lower.as_str())
        || parsed.port().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    Some(origin)
}

fn validate_bare_email(raw: &str) -> Option<String> {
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
    if !validate_dns_domain(domain) {
        return None;
    }
    Some(lower)
}

fn validate_stripe_redirect_url(raw: &str, expected_host: &str) -> Result<String> {
    ensure!(
        !raw.is_empty()
            && raw.len() <= MAX_REDIRECT_URL_BYTES
            && raw == raw.trim()
            && is_printable_non_whitespace_ascii(raw),
        "Stripe returned an invalid redirect URL"
    );
    let parsed = Url::parse(raw).map_err(|_| anyhow!("Stripe returned an unparseable URL"))?;
    let host_ok = parsed.host_str().is_some_and(|host| {
        let lower = host.to_ascii_lowercase();
        validate_dns_domain(&lower)
            && (lower == expected_host || lower.ends_with(&format!(".{expected_host}")))
    });
    ensure!(
        parsed.scheme() == "https"
            && host_ok
            && parsed.username().is_empty()
            && parsed.password().is_none(),
        "Stripe redirect URL failed host validation"
    );
    Ok(raw.to_owned())
}

fn parse_exact_uuid(raw: &str) -> Option<Uuid> {
    if raw.len() != 36 || raw != raw.trim() {
        return None;
    }
    Uuid::parse_str(raw).ok().filter(|u| !u.is_nil())
}

// ---------------------------------------------------------------------------
// Stripe REST HTTP transport (pinned HTTPS in production, loopback in tests)
// ---------------------------------------------------------------------------

fn build_http_client(
    mode: EndpointMode,
    connect_timeout: Duration,
    request_timeout: Duration,
) -> Result<Client> {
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
        .map_err(|_| anyhow!("Failed to initialize Stripe HTTP client"))
}

fn production_http_client() -> Result<&'static Client> {
    static CLIENT: OnceLock<std::result::Result<Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            build_http_client(
                EndpointMode::ProductionHttpsOnly,
                DEFAULT_CONNECT_TIMEOUT,
                DEFAULT_REQUEST_TIMEOUT,
            )
            .map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(|msg| anyhow!("{msg}"))
}

fn resolve_http_client(config: &StripeConfig) -> Result<Client> {
    match config.endpoint_mode {
        EndpointMode::ProductionHttpsOnly => production_http_client().cloned(),
        #[cfg(test)]
        EndpointMode::LoopbackHttpOnly => build_http_client(
            config.endpoint_mode,
            config.connect_timeout,
            config.request_timeout,
        ),
    }
}

fn encode_form(pairs: &[(&str, &str)]) -> Vec<u8> {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for &(k, v) in pairs {
        serializer.append_pair(k, v);
    }
    serializer.finish().into_bytes()
}

fn stripe_auth_headers(
    config: &StripeConfig,
    form_body: bool,
    idempotency_key: Option<&str>,
) -> Result<ReqHeaderMap> {
    let mut headers = ReqHeaderMap::new();
    headers.insert(ACCEPT, ReqHeaderValue::from_static("application/json"));
    if form_body {
        headers.insert(
            CONTENT_TYPE,
            ReqHeaderValue::from_static("application/x-www-form-urlencoded"),
        );
    }
    let mut auth = ReqHeaderValue::from_str(&format!("Bearer {}", config.api_key.as_str()))
        .map_err(|_| anyhow!("Invalid Stripe API key header"))?;
    auth.set_sensitive(true);
    headers.insert(AUTHORIZATION, auth);
    if let Some(key) = idempotency_key {
        let idem =
            ReqHeaderValue::from_str(key).map_err(|_| anyhow!("Invalid Stripe idempotency key"))?;
        headers.insert(ReqHeaderName::from_static(IDEMPOTENCY_KEY_HEADER), idem);
    }
    Ok(headers)
}

async fn read_bounded_body(mut response: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        bail!("Stripe API response exceeded size limit");
    }
    let mut buf = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow!("Failed to read Stripe API response"))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            bail!("Stripe API response exceeded size limit");
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

struct StripeApiReply {
    status_code: u16,
    body: Value,
}

fn ensure_stripe_success(action: &str, status_code: u16) -> Result<()> {
    if (200..300).contains(&status_code) {
        return Ok(());
    }
    match status_code {
        401 | 403 => bail!("Stripe API authentication failed during {action}"),
        429 => bail!("Stripe API rate limit exceeded during {action}; retry shortly"),
        500..=599 => bail!("Stripe API temporarily unavailable during {action}; retry shortly"),
        _ => bail!("Stripe {action} failed"),
    }
}

async fn stripe_post_form(
    config: &StripeConfig,
    path: &str,
    pairs: &[(&str, &str)],
    idempotency_key: Option<&str>,
) -> Result<StripeApiReply> {
    let url = config.api_url(path)?;
    let headers = stripe_auth_headers(config, true, idempotency_key)?;
    let client = resolve_http_client(config)?;
    let response = client
        .post(url)
        .headers(headers)
        .body(encode_form(pairs))
        .send()
        .await
        .map_err(|_| anyhow!("Stripe API request failed"))?;
    let status_code = response.status().as_u16();
    let bytes = read_bounded_body(response, MAX_STRIPE_RESPONSE_BYTES).await?;
    let body: Value = if (200..300).contains(&status_code) {
        serde_json::from_slice(&bytes).map_err(|_| anyhow!("Stripe returned invalid JSON"))?
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    Ok(StripeApiReply { status_code, body })
}

async fn stripe_get(config: &StripeConfig, path_and_query: &str) -> Result<StripeApiReply> {
    let url = config.api_url(path_and_query)?;
    let headers = stripe_auth_headers(config, false, None)?;
    let client = resolve_http_client(config)?;
    let response = client
        .get(url)
        .headers(headers)
        .send()
        .await
        .map_err(|_| anyhow!("Stripe API request failed"))?;
    let status_code = response.status().as_u16();
    let bytes = read_bounded_body(response, MAX_STRIPE_RESPONSE_BYTES).await?;
    let body: Value = if (200..300).contains(&status_code) {
        serde_json::from_slice(&bytes).map_err(|_| anyhow!("Stripe returned invalid JSON"))?
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    Ok(StripeApiReply { status_code, body })
}

fn require_expected_mode_object(mode: StripeMode, body: &Value) -> Result<()> {
    ensure!(
        body.get("livemode").and_then(Value::as_bool) == Some(mode.is_live()),
        "Refusing Stripe API response with mismatched billing mode"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Organization owner management actions & over-limit reporting
// ---------------------------------------------------------------------------

#[derive(sqlx::FromRow)]
struct OrgRow {
    name: String,
    owner_email: Option<String>,
    plan: String,
    status: String,
    trial_ends_at: Option<DateTime<Utc>>,
}

#[derive(sqlx::FromRow)]
struct OwnerAuthRow {
    has_any_owner: bool,
    caller_enabled_owner: bool,
    caller_any_member: bool,
}

#[derive(sqlx::FromRow, Clone, Copy, Debug)]
struct OrgUsageRow {
    workspaces: i64,
    seats: i64,
    contacts: i64,
}

#[derive(sqlx::FromRow)]
struct StripeCustomerRow {
    stripe_customer_id: String,
    stripe_mode: String,
}

#[derive(sqlx::FromRow)]
struct OpenCheckoutRow {
    stripe_session_id: String,
    plan: String,
    checkout_url: String,
    expires_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct ProjectionSubRow {
    stripe_subscription_id: String,
    plan: String,
    status: String,
    cancel_at_period_end: bool,
    current_period_end: Option<DateTime<Utc>>,
    stripe_created: i64,
    last_event_created: i64,
}

async fn load_authorized_org(
    conn: &mut PgConnection,
    org: Uuid,
    raw_email: &str,
) -> Result<(OrgRow, Option<String>)> {
    ensure!(!org.is_nil(), "Invalid organization");
    let org_row: OrgRow = sqlx::query_as(
        "SELECT name, owner_email, plan, status, trial_ends_at \
         FROM organizations \
         WHERE id = $1",
    )
    .bind(org)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| anyhow!("Organization not found"))?;

    let trimmed_email = raw_email.trim();
    let caller_email = if trimmed_email.is_empty() {
        None
    } else {
        Some(validate_bare_email(trimmed_email).ok_or_else(|| anyhow!("Invalid owner email"))?)
    };

    let auth_row: OwnerAuthRow = sqlx::query_as(
        "SELECT \
            EXISTS( \
                SELECT 1 \
                FROM workspaces w \
                JOIN workspace_members wm ON wm.workspace_id = w.id \
                WHERE w.organization_id = $1 AND wm.role = 'owner' \
            ) AS has_any_owner, \
            EXISTS( \
                SELECT 1 \
                FROM workspaces w \
                JOIN workspace_members wm ON wm.workspace_id = w.id \
                JOIN actors a ON a.workspace_id = wm.workspace_id AND a.id = wm.actor_id \
                WHERE w.organization_id = $1 \
                  AND lower(wm.email) = $2 \
                  AND wm.role = 'owner' \
                  AND a.enabled \
            ) AS caller_enabled_owner, \
            EXISTS( \
                SELECT 1 \
                FROM workspaces w \
                JOIN workspace_members wm ON wm.workspace_id = w.id \
                WHERE w.organization_id = $1 \
                  AND lower(wm.email) = $2 \
            ) AS caller_any_member",
    )
    .bind(org)
    .bind(caller_email.as_deref().unwrap_or(""))
    .fetch_one(&mut *conn)
    .await?;

    let authorized = match caller_email.as_deref() {
        Some(email) => {
            if auth_row.caller_enabled_owner {
                true
            } else if auth_row.caller_any_member {
                false
            } else if let Some(ref owner_email) = org_row.owner_email {
                owner_email.trim().eq_ignore_ascii_case(email)
            } else {
                !auth_row.has_any_owner
            }
        }
        None => org_row.owner_email.is_none() && !auth_row.has_any_owner,
    };

    ensure!(authorized, "Organization owner access required");

    let effective_email = caller_email.or_else(|| {
        org_row
            .owner_email
            .as_deref()
            .and_then(|e| validate_bare_email(e.trim()))
    });

    Ok((org_row, effective_email))
}

async fn load_org_usage(conn: &mut PgConnection, org: Uuid) -> Result<OrgUsageRow> {
    let row = sqlx::query_as::<_, OrgUsageRow>(
        "WITH org_workspaces AS ( \
             SELECT id FROM workspaces WHERE organization_id = $1 \
         ) \
         SELECT \
             (SELECT count(*) FROM org_workspaces)::bigint AS workspaces, \
             (SELECT count(DISTINCT lower(m.email)) \
              FROM workspace_members m \
              JOIN actors a \
                ON a.workspace_id = m.workspace_id \
               AND a.id = m.actor_id \
              WHERE m.workspace_id IN (SELECT id FROM org_workspaces) \
                AND a.enabled \
                AND a.human \
                AND NOT EXISTS ( \
                    SELECT 1 \
                    FROM system_actors sa \
                    WHERE sa.workspace_id = a.workspace_id \
                      AND sa.actor_id = a.id \
                ))::bigint AS seats, \
             (SELECT count(*) \
              FROM contacts c \
              WHERE c.workspace_id IN (SELECT id FROM org_workspaces))::bigint AS contacts",
    )
    .bind(org)
    .fetch_one(conn)
    .await?;
    Ok(row)
}

fn resource_over_limit_json(used: i64, limit: i64) -> Value {
    let excess = (used - limit).max(0);
    json!({
        "used": used,
        "limit": limit,
        "exceeded": excess > 0,
        "excess": excess,
    })
}

fn over_limit_summary(usage: OrgUsageRow, plan: &str) -> Value {
    let (max_workspaces, max_seats, max_contacts) = crate::tenants::limits_for(plan);
    let ws_exceeded = usage.workspaces > max_workspaces;
    let seats_exceeded = usage.seats > max_seats;
    let contacts_exceeded = usage.contacts > max_contacts;
    json!({
        "any": ws_exceeded || seats_exceeded || contacts_exceeded,
        "workspaces": resource_over_limit_json(usage.workspaces, max_workspaces),
        "seats": resource_over_limit_json(usage.seats, max_seats),
        "contacts": resource_over_limit_json(usage.contacts, max_contacts),
    })
}

fn plan_fit_json(usage: OrgUsageRow, plan: BillingPlan) -> Value {
    let (max_workspaces, max_seats, max_contacts) = crate::tenants::limits_for(plan.as_str());
    let mut exceeded: Vec<&'static str> = Vec::new();
    if usage.workspaces > max_workspaces {
        exceeded.push("workspaces");
    }
    if usage.seats > max_seats {
        exceeded.push("seats");
    }
    if usage.contacts > max_contacts {
        exceeded.push("contacts");
    }
    json!({
        "limits": {
            "workspaces": max_workspaces,
            "seats": max_seats,
            "contacts": max_contacts,
        },
        "fits_current_usage": exceeded.is_empty(),
        "exceeded_resources": exceeded,
    })
}

async fn load_org_customer(
    conn: &mut PgConnection,
    org: Uuid,
) -> Result<Option<(String, StripeMode)>> {
    let row: Option<StripeCustomerRow> = sqlx::query_as(
        "SELECT stripe_customer_id, stripe_mode \
         FROM stripe_customers \
         WHERE organization_id = $1",
    )
    .bind(org)
    .fetch_optional(conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let mode = StripeMode::parse_db(&row.stripe_mode)
        .ok_or_else(|| anyhow!("Stored Stripe customer has an unsupported billing mode"))?;
    Ok(Some((row.stripe_customer_id, mode)))
}

async fn has_other_mode_records(
    conn: &mut PgConnection,
    org: Uuid,
    active_mode: StripeMode,
) -> Result<bool> {
    let mismatch: bool = sqlx::query_scalar(
        "SELECT \
            EXISTS( \
                SELECT 1 FROM stripe_customers \
                WHERE organization_id = $1 AND stripe_mode <> $2 \
            ) \
            OR EXISTS( \
                SELECT 1 FROM stripe_subscriptions \
                WHERE organization_id = $1 AND stripe_mode <> $2 \
            ) \
            OR EXISTS( \
                SELECT 1 FROM stripe_checkout_sessions \
                WHERE organization_id = $1 AND stripe_mode <> $2 \
            )",
    )
    .bind(org)
    .bind(active_mode.as_str())
    .fetch_one(conn)
    .await?;
    Ok(mismatch)
}

async fn manage_with_resolution(
    db: &PgPool,
    org: Uuid,
    email: &str,
    action: &str,
    input: &Value,
    resolution: &ConfigResolution,
) -> Result<Value> {
    match action {
        "billing_status" => handle_billing_status(db, org, email, resolution).await,
        "checkout" => handle_checkout(db, org, email, input, resolution).await,
        "portal" => handle_portal(db, org, email, resolution).await,
        _ => bail!("Unknown billing action"),
    }
}

async fn handle_billing_status(
    db: &PgPool,
    org: Uuid,
    email: &str,
    resolution: &ConfigResolution,
) -> Result<Value> {
    let mut conn = db.acquire().await?;
    let (org_row, _) = load_authorized_org(&mut conn, org, email).await?;
    let usage = load_org_usage(&mut conn, org).await?;
    let customer_row = load_org_customer(&mut conn, org).await?;

    let (active_cfg, config_state) = match resolution {
        ConfigResolution::Active(cfg) if cfg.manage_origin().is_some() => {
            (Some(cfg.as_ref()), "ready")
        }
        ConfigResolution::Active(_) => (None, ConfigIssue::MissingDomain.as_str()),
        ConfigResolution::Inactive(issue) => (None, issue.as_str()),
    };

    let mode = active_cfg.map_or("unconfigured", |cfg| cfg.mode.as_str());
    let live = active_cfg.is_some_and(|cfg| cfg.mode.is_live());
    let configured = active_cfg.is_some();

    let environment_mismatch = if let Some(cfg) = active_cfg {
        has_other_mode_records(&mut conn, org, cfg.mode).await?
    } else {
        false
    };

    let customer_mode = customer_row.as_ref().map(|(_, m)| *m);
    let has_customer = match active_cfg {
        Some(cfg) => customer_mode == Some(cfg.mode),
        None => customer_mode.is_some(),
    };

    let sub_query_mode = active_cfg.map(|cfg| cfg.mode).or(customer_mode);
    let subs: Vec<ProjectionSubRow> = if let Some(query_mode) = sub_query_mode {
        sqlx::query_as(
            "SELECT stripe_subscription_id, plan, status, cancel_at_period_end, \
                    current_period_end, stripe_created, last_event_created \
             FROM stripe_subscriptions \
             WHERE organization_id = $1 AND stripe_mode = $2",
        )
        .bind(org)
        .bind(query_mode.as_str())
        .fetch_all(&mut *conn)
        .await?
    } else {
        Vec::new()
    };

    let primary = select_primary_subscription(&subs);
    let display_sub = primary.or_else(|| {
        subs.iter()
            .filter(|s| s.status == "incomplete")
            .max_by(|a, b| {
                (
                    a.last_event_created,
                    a.stripe_created,
                    a.stripe_subscription_id.as_str(),
                )
                    .cmp(&(
                        b.last_event_created,
                        b.stripe_created,
                        b.stripe_subscription_id.as_str(),
                    ))
            })
    });
    let has_active_subscription = subs.iter().any(|s| !is_terminal_stripe_status(&s.status));
    let untracked_paid_plan = !has_active_subscription
        && matches!(org_row.plan.as_str(), "starter" | "agency")
        && org_row.status != "canceled";

    let checkout_blocked_reason: Option<&'static str> = if org_row.plan == "internal" {
        Some("internal_organization")
    } else if active_cfg.is_none() {
        Some("unconfigured")
    } else if environment_mismatch {
        Some("environment_mismatch")
    } else if has_active_subscription {
        Some("existing_subscription")
    } else if untracked_paid_plan {
        Some("untracked_paid_plan")
    } else {
        None
    };

    let can_checkout = checkout_blocked_reason.is_none();
    let portal_required = checkout_blocked_reason == Some("existing_subscription");
    let can_portal =
        active_cfg.is_some() && org_row.plan != "internal" && !environment_mismatch && has_customer;

    Ok(json!({
        "mode": mode,
        "live": live,
        "configured": configured,
        "config_state": config_state,
        "customer": has_customer,
        "customer_mode": customer_mode.map(StripeMode::as_str),
        "environment_mismatch": environment_mismatch,
        "plan": org_row.plan,
        "status": org_row.status,
        "trial_ends_at": org_row.trial_ends_at,
        "subscription_status": display_sub.map(|s| s.status.as_str()),
        "cancel_at_period_end": display_sub.is_some_and(|s| s.cancel_at_period_end),
        "current_period_end": display_sub.and_then(|s| s.current_period_end),
        "has_active_subscription": has_active_subscription,
        "can_checkout": can_checkout,
        "can_portal": can_portal,
        "portal_required": portal_required,
        "checkout_blocked_reason": checkout_blocked_reason,
        "over_limit": over_limit_summary(usage, &org_row.plan),
        "plans": {
            "starter": plan_fit_json(usage, BillingPlan::Starter),
            "agency": plan_fit_json(usage, BillingPlan::Agency),
        },
    }))
}

async fn handle_checkout(
    db: &PgPool,
    org: Uuid,
    email: &str,
    input: &Value,
    resolution: &ConfigResolution,
) -> Result<Value> {
    let mut tx = db.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::uuid::text, 31))")
        .bind(org)
        .execute(&mut *tx)
        .await?;

    let (org_row, effective_email) = load_authorized_org(&mut tx, org, email).await?;
    ensure!(
        org_row.plan != "internal",
        "Internal organizations cannot start Stripe checkout"
    );

    let plan = BillingPlan::parse_requested(input)?;
    let cfg = match resolution {
        ConfigResolution::Active(cfg) => cfg.as_ref(),
        ConfigResolution::Inactive(issue) => bail!("{}", issue.action_error()),
    };
    let origin = cfg
        .manage_origin()
        .ok_or_else(|| anyhow!("Stripe billing requires RAILWAY_PUBLIC_DOMAIN"))?;

    ensure!(
        !has_other_mode_records(&mut tx, org, cfg.mode).await?,
        "Organization has billing records from another Stripe mode and cannot mix environments"
    );

    let live_local_sub: Option<String> = sqlx::query_scalar(
        "SELECT stripe_subscription_id \
         FROM stripe_subscriptions \
         WHERE organization_id = $1 \
           AND stripe_mode = $2 \
           AND status NOT IN ('canceled', 'incomplete_expired') \
         LIMIT 1",
    )
    .bind(org)
    .bind(cfg.mode.as_str())
    .fetch_optional(&mut *tx)
    .await?;
    ensure!(
        live_local_sub.is_none(),
        "Organization already has a subscription; use the billing portal to manage plans"
    );
    ensure!(
        !matches!(org_row.plan.as_str(), "starter" | "agency") || org_row.status == "canceled",
        "Organization has an active paid plan not managed by this Stripe environment"
    );

    let usage = load_org_usage(&mut tx, org).await?;
    let org_email = effective_email.as_deref();
    let customer_id = ensure_stripe_customer(&mut tx, cfg, org, &org_row.name, org_email).await?;

    verify_no_remote_live_subscription(cfg, &customer_id).await?;

    let now = Utc::now();
    let open_sessions: Vec<OpenCheckoutRow> = sqlx::query_as(
        "SELECT stripe_session_id, plan, checkout_url, expires_at \
         FROM stripe_checkout_sessions \
         WHERE organization_id = $1 AND stripe_mode = $2 AND status = 'open' \
         ORDER BY created_at DESC",
    )
    .bind(org)
    .bind(cfg.mode.as_str())
    .fetch_all(&mut *tx)
    .await?;

    let reuse_cutoff = now + ChronoDuration::minutes(MIN_OPEN_CHECKOUT_TTL_MINS);
    for session in open_sessions {
        if session.expires_at <= reuse_cutoff {
            if session.expires_at > now {
                expire_remote_checkout_session(&mut tx, cfg, &session.stripe_session_id).await?;
            } else {
                mark_checkout_session_status(&mut tx, &session.stripe_session_id, "expired")
                    .await?;
            }
            continue;
        }
        if session.plan == plan.as_str() {
            tx.commit().await?;
            return Ok(json!({
                "url": session.checkout_url,
                "mode": cfg.mode.as_str(),
                "plan": plan.as_str(),
                "over_limit": over_limit_summary(usage, plan.as_str()),
            }));
        }
        expire_remote_checkout_session(&mut tx, cfg, &session.stripe_session_id).await?;
    }

    let org_id_str = org.to_string();
    let mode_str = cfg.mode.as_str();
    let price_id = cfg.price_for_plan(plan);
    let success_url = format!("{origin}/?billing=checkout_return");
    let cancel_url = format!("{origin}/?billing=checkout_cancel");
    let checkout_nonce = Uuid::new_v4().simple();
    let idem_key = match cfg.mode {
        StripeMode::Test => format!("comet-checkout-{org_id_str}-{checkout_nonce}"),
        StripeMode::Live => format!("comet-live-checkout-{org_id_str}-{checkout_nonce}"),
    };

    let pairs = [
        ("mode", "subscription"),
        ("customer", customer_id.as_str()),
        ("client_reference_id", org_id_str.as_str()),
        ("line_items[0][price]", price_id),
        ("line_items[0][quantity]", "1"),
        ("success_url", success_url.as_str()),
        ("cancel_url", cancel_url.as_str()),
        ("metadata[organization_id]", org_id_str.as_str()),
        ("metadata[comet_mode]", mode_str),
        ("subscription_data[metadata][organization_id]", &org_id_str),
        ("subscription_data[metadata][comet_mode]", mode_str),
    ];

    let reply = stripe_post_form(cfg, "/v1/checkout/sessions", &pairs, Some(&idem_key)).await?;
    ensure_stripe_success("checkout session creation", reply.status_code)?;
    require_expected_mode_object(cfg.mode, &reply.body)?;

    let session_id = reply
        .body
        .get("id")
        .and_then(Value::as_str)
        .and_then(|s| validate_checkout_session_id(cfg.mode, s))
        .ok_or_else(|| anyhow!("Stripe returned an invalid checkout session ID for this mode"))?;

    let raw_url = reply
        .body
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Stripe checkout response missing URL"))?;
    let checkout_url = validate_stripe_redirect_url(raw_url, "checkout.stripe.com")?;

    let expires_at = reply
        .body
        .get("expires_at")
        .and_then(Value::as_i64)
        .and_then(|ts| DateTime::from_timestamp(ts, 0))
        .unwrap_or_else(|| now + ChronoDuration::hours(24));

    sqlx::query(
        "INSERT INTO stripe_checkout_sessions( \
            stripe_session_id, organization_id, stripe_customer_id, plan, \
            stripe_price_id, checkout_url, status, expires_at, stripe_mode \
         ) \
         VALUES ($1, $2, $3, $4, $5, $6, 'open', $7, $8)",
    )
    .bind(session_id)
    .bind(org)
    .bind(&customer_id)
    .bind(plan.as_str())
    .bind(price_id)
    .bind(&checkout_url)
    .bind(expires_at)
    .bind(mode_str)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(json!({
        "url": checkout_url,
        "mode": mode_str,
        "plan": plan.as_str(),
        "over_limit": over_limit_summary(usage, plan.as_str()),
    }))
}

async fn ensure_stripe_customer(
    conn: &mut PgConnection,
    cfg: &StripeConfig,
    org: Uuid,
    org_name: &str,
    email: Option<&str>,
) -> Result<String> {
    if let Some((existing_id, existing_mode)) = load_org_customer(&mut *conn, org).await? {
        ensure!(
            existing_mode == cfg.mode,
            "Organization is bound to another Stripe mode and cannot mix environments"
        );
        return Ok(existing_id);
    }

    let org_id_str = org.to_string();
    let mode_str = cfg.mode.as_str();
    let mut pairs: Vec<(&str, &str)> = vec![
        ("metadata[organization_id]", org_id_str.as_str()),
        ("metadata[comet_mode]", mode_str),
    ];
    let trimmed_name = org_name.trim();
    if !trimmed_name.is_empty() {
        pairs.push(("name", trimmed_name));
    }
    if let Some(addr) = email {
        pairs.push(("email", addr));
    }
    let idem_key = match cfg.mode {
        StripeMode::Test => format!("comet-customer-{org_id_str}"),
        StripeMode::Live => format!("comet-live-customer-{org_id_str}"),
    };

    let reply = stripe_post_form(cfg, "/v1/customers", &pairs, Some(&idem_key)).await?;
    ensure_stripe_success("customer creation", reply.status_code)?;
    require_expected_mode_object(cfg.mode, &reply.body)?;

    let customer_id = reply
        .body
        .get("id")
        .and_then(Value::as_str)
        .and_then(|s| validate_stripe_id(s, "cus_", 5))
        .ok_or_else(|| anyhow!("Stripe returned an invalid customer ID"))?
        .to_owned();

    sqlx::query(
        "INSERT INTO stripe_customers(organization_id, stripe_customer_id, stripe_mode) \
         VALUES ($1, $2, $3) \
         ON CONFLICT (organization_id) DO NOTHING",
    )
    .bind(org)
    .bind(&customer_id)
    .bind(mode_str)
    .execute(&mut *conn)
    .await?;

    let (stored_id, stored_mode) = load_org_customer(&mut *conn, org)
        .await?
        .ok_or_else(|| anyhow!("Failed to load stored Stripe customer"))?;
    ensure!(
        stored_mode == cfg.mode,
        "Organization is bound to another Stripe mode and cannot mix environments"
    );
    Ok(stored_id)
}

async fn verify_no_remote_live_subscription(cfg: &StripeConfig, customer_id: &str) -> Result<()> {
    let mut starting_after: Option<String> = None;
    for _ in 0..MAX_REMOTE_SUB_PAGES {
        let query = {
            let mut ser = url::form_urlencoded::Serializer::new(String::new());
            ser.append_pair("customer", customer_id)
                .append_pair("status", "all")
                .append_pair("limit", "100");
            if let Some(ref cursor) = starting_after {
                ser.append_pair("starting_after", cursor);
            }
            ser.finish()
        };
        let reply = stripe_get(cfg, &format!("/v1/subscriptions?{query}")).await?;
        ensure_stripe_success("subscription verification", reply.status_code)?;

        let items = reply
            .body
            .get("data")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("Stripe subscription listing returned invalid data"))?;

        let mut last_id: Option<String> = None;
        for item in items {
            if item.get("livemode").and_then(Value::as_bool) != Some(cfg.mode.is_live()) {
                bail!("Refusing Stripe subscription data with mismatched billing mode");
            }
            let status = item
                .get("status")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("Stripe subscription missing status"))?;
            if !is_terminal_stripe_status(status) {
                bail!(
                    "Customer already has an active or pending Stripe subscription; \
                     use the billing portal to manage plans"
                );
            }
            if let Some(id) = item
                .get("id")
                .and_then(Value::as_str)
                .and_then(|s| validate_stripe_id(s, "sub_", 5))
            {
                last_id = Some(id.to_owned());
            }
        }

        let has_more = reply
            .body
            .get("has_more")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !has_more {
            return Ok(());
        }
        let next_cursor =
            last_id.ok_or_else(|| anyhow!("Stripe subscription pagination missing cursor"))?;
        if starting_after.as_deref() == Some(next_cursor.as_str()) {
            bail!("Stripe subscription pagination failed to advance");
        }
        starting_after = Some(next_cursor);
    }
    bail!("Customer has too many historical Stripe subscriptions to verify safely")
}

async fn expire_remote_checkout_session(
    conn: &mut PgConnection,
    cfg: &StripeConfig,
    session_id: &str,
) -> Result<()> {
    let path = format!("/v1/checkout/sessions/{session_id}/expire");
    let reply = stripe_post_form(cfg, &path, &[], None).await?;
    if (200..300).contains(&reply.status_code) {
        require_expected_mode_object(cfg.mode, &reply.body)?;
        mark_checkout_session_status(conn, session_id, "expired").await?;
        return Ok(());
    }

    // Check current remote session state to distinguish already-expired from completed sessions.
    let inspect = stripe_get(cfg, &format!("/v1/checkout/sessions/{session_id}")).await?;
    ensure_stripe_success("checkout session inspection", inspect.status_code)?;
    require_expected_mode_object(cfg.mode, &inspect.body)?;
    match inspect.body.get("status").and_then(Value::as_str) {
        Some("expired") => {
            mark_checkout_session_status(conn, session_id, "expired").await?;
            Ok(())
        }
        Some("complete") => {
            mark_checkout_session_status(conn, session_id, "complete").await?;
            bail!("A previous checkout session already completed; refresh billing status")
        }
        _ => bail!("Previous checkout session is still active and could not be expired"),
    }
}

async fn mark_checkout_session_status(
    conn: &mut PgConnection,
    session_id: &str,
    status: &str,
) -> Result<()> {
    sqlx::query(
        "UPDATE stripe_checkout_sessions \
         SET status = $2, updated_at = now() \
         WHERE stripe_session_id = $1",
    )
    .bind(session_id)
    .bind(status)
    .execute(conn)
    .await?;
    Ok(())
}

async fn handle_portal(
    db: &PgPool,
    org: Uuid,
    email: &str,
    resolution: &ConfigResolution,
) -> Result<Value> {
    let mut conn = db.acquire().await?;
    let (org_row, _) = load_authorized_org(&mut conn, org, email).await?;
    ensure!(
        org_row.plan != "internal",
        "Internal organizations do not use Stripe billing portal"
    );

    let cfg = match resolution {
        ConfigResolution::Active(cfg) => cfg.as_ref(),
        ConfigResolution::Inactive(issue) => bail!("{}", issue.action_error()),
    };
    let origin = cfg
        .manage_origin()
        .ok_or_else(|| anyhow!("Stripe billing requires RAILWAY_PUBLIC_DOMAIN"))?;

    let Some((customer_id, customer_mode)) = load_org_customer(&mut conn, org).await? else {
        bail!("No Stripe customer exists for this organization yet");
    };
    ensure!(
        customer_mode == cfg.mode && !has_other_mode_records(&mut conn, org, cfg.mode).await?,
        "Organization has billing records from another Stripe mode and cannot use this portal"
    );

    let return_url = format!("{origin}/?billing=portal_return");
    let pairs = [
        ("customer", customer_id.as_str()),
        ("return_url", return_url.as_str()),
    ];

    let reply = stripe_post_form(cfg, "/v1/billing_portal/sessions", &pairs, None).await?;
    ensure_stripe_success("billing portal session creation", reply.status_code)?;
    require_expected_mode_object(cfg.mode, &reply.body)?;

    let raw_url = reply
        .body
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Stripe billing portal response missing URL"))?;
    let portal_url = validate_stripe_redirect_url(raw_url, "billing.stripe.com")?;

    Ok(json!({
        "url": portal_url,
        "mode": cfg.mode.as_str(),
    }))
}

// ---------------------------------------------------------------------------
// Stripe webhook signature verification
// ---------------------------------------------------------------------------

fn single_header<'a>(
    headers: &'a HeaderMap,
    name: &str,
) -> std::result::Result<Option<&'a str>, ()> {
    let mut values = headers.get_all(name).iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(());
    }
    first.to_str().map(Some).map_err(|_| ())
}

fn constant_time_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= std::hint::black_box(a[i] ^ b[i]);
    }
    diff == 0
}

fn verify_stripe_signature(
    webhook_secret: &StripeWebhookSecret,
    headers: &HeaderMap,
    raw_body: &[u8],
    now: DateTime<Utc>,
) -> bool {
    let Ok(Some(sig_header)) = single_header(headers, STRIPE_SIGNATURE_HEADER) else {
        return false;
    };
    if sig_header.is_empty()
        || sig_header.len() > MAX_SIGNATURE_HEADER_BYTES
        || sig_header.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return false;
    }

    let mut timestamp_raw: Option<&str> = None;
    let mut v1_digests: Vec<[u8; 32]> = Vec::new();
    let mut item_count = 0usize;

    for part in sig_header.split(',') {
        item_count += 1;
        if item_count > MAX_SIGNATURE_ITEMS {
            return false;
        }
        let Some((key, value)) = part.trim().split_once('=') else {
            return false;
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "t" => {
                if timestamp_raw.is_some()
                    || value.is_empty()
                    || value.len() > 20
                    || !value.bytes().all(|b| b.is_ascii_digit())
                {
                    return false;
                }
                let Ok(ts) = value.parse::<i64>() else {
                    return false;
                };
                if ts <= 0 || now.timestamp().abs_diff(ts) > STRIPE_TIMESTAMP_TOLERANCE_SECS {
                    return false;
                }
                timestamp_raw = Some(value);
            }
            "v1" => {
                if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
                    continue;
                }
                if let Ok(decoded) = hex::decode(value)
                    && decoded.len() == 32
                {
                    let mut arr = [0u8; 32];
                    arr.copy_from_slice(&decoded);
                    v1_digests.push(arr);
                }
            }
            _ => {}
        }
    }

    let Some(ts_str) = timestamp_raw else {
        return false;
    };
    if v1_digests.is_empty() {
        return false;
    }

    let Ok(mut mac) = HmacSha256::new_from_slice(webhook_secret.as_bytes()) else {
        return false;
    };
    mac.update(ts_str.as_bytes());
    mac.update(b".");
    mac.update(raw_body);
    let expected: [u8; 32] = mac.finalize().into_bytes().into();

    let mut matched = false;
    for candidate in &v1_digests {
        if constant_time_eq_32(&expected, candidate) {
            matched = true;
        }
    }
    matched
}

// ---------------------------------------------------------------------------
// Webhook parsing & durable reconciliation state machine
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StripeSubStatus {
    Incomplete,
    IncompleteExpired,
    Trialing,
    Active,
    PastDue,
    Canceled,
    Unpaid,
    Paused,
}

impl StripeSubStatus {
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "incomplete" => Some(Self::Incomplete),
            "incomplete_expired" => Some(Self::IncompleteExpired),
            "trialing" => Some(Self::Trialing),
            "active" => Some(Self::Active),
            "past_due" => Some(Self::PastDue),
            "canceled" => Some(Self::Canceled),
            "unpaid" => Some(Self::Unpaid),
            "paused" => Some(Self::Paused),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Incomplete => "incomplete",
            Self::IncompleteExpired => "incomplete_expired",
            Self::Trialing => "trialing",
            Self::Active => "active",
            Self::PastDue => "past_due",
            Self::Canceled => "canceled",
            Self::Unpaid => "unpaid",
            Self::Paused => "paused",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WebhookOutcome {
    Applied,
    Duplicate,
    Stale,
    IgnoredInternal,
    IgnoredEvent,
    IgnoredUnmappedCustomer,
    IgnoredIncomplete,
    RejectedUntrustedPrice,
    RejectedCustomerMismatch,
    RejectedModeMismatch,
}

impl WebhookOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::Duplicate => "duplicate",
            Self::Stale => "stale",
            Self::IgnoredInternal => "ignored_internal",
            Self::IgnoredEvent => "ignored_event",
            Self::IgnoredUnmappedCustomer => "ignored_unmapped_customer",
            Self::IgnoredIncomplete => "ignored_incomplete",
            Self::RejectedUntrustedPrice => "rejected_untrusted_price",
            Self::RejectedCustomerMismatch => "rejected_customer_mismatch",
            Self::RejectedModeMismatch => "rejected_mode_mismatch",
        }
    }
}

struct ReconcileResult {
    organization_id: Option<Uuid>,
    stripe_customer_id: Option<String>,
    stripe_subscription_id: Option<String>,
    outcome: WebhookOutcome,
}

impl ReconcileResult {
    fn new(
        organization_id: Option<Uuid>,
        stripe_customer_id: Option<String>,
        stripe_subscription_id: Option<String>,
        outcome: WebhookOutcome,
    ) -> Self {
        Self {
            organization_id,
            stripe_customer_id,
            stripe_subscription_id,
            outcome,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MetadataOrg {
    Absent,
    Valid(Uuid),
    Invalid,
}

impl MetadataOrg {
    fn matches(self, org: Uuid) -> bool {
        match self {
            Self::Absent => true,
            Self::Valid(u) => u == org,
            Self::Invalid => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MetadataMode {
    Absent,
    Valid(StripeMode),
    Invalid,
}

impl MetadataMode {
    fn matches(self, expected: StripeMode) -> bool {
        match self {
            Self::Absent => true,
            Self::Valid(mode) => mode == expected,
            Self::Invalid => false,
        }
    }
}

#[derive(Debug)]
struct ParsedSubscriptionPayload {
    subscription_id: String,
    customer_id: String,
    status: StripeSubStatus,
    price_ids: Vec<String>,
    invalid_quantity: bool,
    cancel_at_period_end: bool,
    current_period_end: Option<DateTime<Utc>>,
    stripe_created: i64,
    metadata_org: MetadataOrg,
    metadata_mode: MetadataMode,
}

#[derive(Debug)]
struct ParsedCheckoutSessionPayload {
    session_id: String,
    customer_id: Option<String>,
    client_reference_org: MetadataOrg,
    metadata_org: MetadataOrg,
    metadata_mode: MetadataMode,
    completed: bool,
}

#[derive(Debug)]
struct ParsedInvoiceFailedPayload {
    customer_id: String,
    subscription_id: Option<String>,
    billing_reason: Option<String>,
}

#[derive(Debug)]
struct ParsedInvoicePaidPayload {
    customer_id: String,
    subscription_id: Option<String>,
    billing_reason: Option<String>,
    paid: Option<bool>,
    invoice_status: Option<String>,
}

#[derive(Debug)]
enum ParsedStripeEventKind {
    Subscription(ParsedSubscriptionPayload),
    CheckoutSession(ParsedCheckoutSessionPayload),
    InvoicePaymentFailed(ParsedInvoiceFailedPayload),
    InvoicePaid(ParsedInvoicePaidPayload),
    Other,
}

#[derive(Debug)]
struct ParsedStripeEvent {
    id: String,
    event_type: String,
    created: i64,
    payload_sha256: [u8; 32],
    kind: ParsedStripeEventKind,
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

fn extract_stripe_id(value: Option<&Value>, prefix: &str, min_len: usize) -> Option<String> {
    let v = value?;
    if let Some(s) = v.as_str() {
        return validate_stripe_id(s, prefix, min_len).map(str::to_owned);
    }
    if let Some(s) = v.get("id").and_then(Value::as_str) {
        return validate_stripe_id(s, prefix, min_len).map(str::to_owned);
    }
    None
}

fn extract_invoice_subscription_id(obj: &Value) -> Option<String> {
    let parent_sub = obj
        .get("parent")
        .and_then(|p| p.get("subscription_details"))
        .and_then(|s| s.get("subscription"));
    extract_stripe_id(obj.get("subscription"), "sub_", 5)
        .or_else(|| extract_stripe_id(parent_sub, "sub_", 5))
}

fn parse_metadata_org(obj: &Value) -> MetadataOrg {
    let Some(meta) = obj.get("metadata") else {
        return MetadataOrg::Absent;
    };
    let Some(val) = meta.get("organization_id") else {
        return MetadataOrg::Absent;
    };
    if val.is_null() {
        return MetadataOrg::Absent;
    }
    match val.as_str().and_then(|s| parse_exact_uuid(s.trim())) {
        Some(u) => MetadataOrg::Valid(u),
        None => MetadataOrg::Invalid,
    }
}

fn parse_metadata_mode(obj: &Value) -> MetadataMode {
    let Some(meta) = obj.get("metadata") else {
        return MetadataMode::Absent;
    };
    let Some(val) = meta.get("comet_mode") else {
        return MetadataMode::Absent;
    };
    if val.is_null() {
        return MetadataMode::Absent;
    }
    match val.as_str().and_then(|s| StripeMode::parse_db(s.trim())) {
        Some(mode) => MetadataMode::Valid(mode),
        None => MetadataMode::Invalid,
    }
}

fn parse_client_reference_org(obj: &Value) -> MetadataOrg {
    let Some(val) = obj.get("client_reference_id") else {
        return MetadataOrg::Absent;
    };
    if val.is_null() {
        return MetadataOrg::Absent;
    }
    match val.as_str().and_then(|s| parse_exact_uuid(s.trim())) {
        Some(u) => MetadataOrg::Valid(u),
        None => MetadataOrg::Invalid,
    }
}

fn parse_stripe_event(
    raw_body: &[u8],
    expected_mode: StripeMode,
) -> std::result::Result<ParsedStripeEvent, &'static str> {
    let root: Value = serde_json::from_slice(raw_body).map_err(|_| "Invalid JSON payload")?;
    if json_contains_nul(&root) || !root.is_object() {
        return Err("Invalid Stripe event envelope");
    }

    if root.get("livemode").and_then(Value::as_bool) != Some(expected_mode.is_live()) {
        return Err("Stripe event livemode does not match server billing mode");
    }

    let id = root
        .get("id")
        .and_then(Value::as_str)
        .and_then(|s| validate_stripe_id(s, "evt_", 5))
        .ok_or("Missing or invalid Stripe event ID")?
        .to_owned();

    let event_type = root
        .get("type")
        .and_then(Value::as_str)
        .filter(|s| (1..=128).contains(&s.len()) && is_printable_non_whitespace_ascii(s))
        .ok_or("Missing or invalid Stripe event type")?
        .to_owned();

    let created = root
        .get("created")
        .and_then(Value::as_i64)
        .filter(|&ts| ts > 0)
        .ok_or("Missing or invalid Stripe event timestamp")?;

    let obj = root
        .get("data")
        .and_then(|d| d.get("object"))
        .filter(|o| o.is_object())
        .ok_or("Missing Stripe event data object")?;

    if let Some(obj_livemode) = obj.get("livemode")
        && !obj_livemode.is_null()
        && obj_livemode.as_bool() != Some(expected_mode.is_live())
    {
        return Err("Stripe event object livemode does not match server billing mode");
    }

    let kind = match event_type.as_str() {
        "customer.subscription.created"
        | "customer.subscription.updated"
        | "customer.subscription.deleted"
        | "customer.subscription.paused"
        | "customer.subscription.resumed" => {
            let subscription_id = extract_stripe_id(obj.get("id"), "sub_", 5)
                .ok_or("Missing or invalid Stripe subscription ID")?;
            let customer_id = extract_stripe_id(obj.get("customer"), "cus_", 5)
                .ok_or("Missing or invalid Stripe customer ID")?;
            let status = if event_type == "customer.subscription.deleted" {
                match obj.get("status").and_then(Value::as_str) {
                    Some("incomplete_expired") => StripeSubStatus::IncompleteExpired,
                    None | Some("canceled") => StripeSubStatus::Canceled,
                    Some(other) => {
                        StripeSubStatus::parse(other)
                            .ok_or("Invalid Stripe subscription status")?;
                        StripeSubStatus::Canceled
                    }
                }
            } else if event_type == "customer.subscription.paused" {
                match obj.get("status").and_then(Value::as_str) {
                    None | Some("paused") => StripeSubStatus::Paused,
                    Some(other) => {
                        StripeSubStatus::parse(other).ok_or("Invalid Stripe subscription status")?
                    }
                }
            } else {
                let raw_status = obj
                    .get("status")
                    .and_then(Value::as_str)
                    .ok_or("Missing Stripe subscription status")?;
                StripeSubStatus::parse(raw_status).ok_or("Invalid Stripe subscription status")?
            };

            let mut price_ids = Vec::new();
            let mut invalid_quantity = false;
            let mut item_period_end: Option<i64> = None;
            if let Some(items) = obj
                .get("items")
                .and_then(|i| i.get("data"))
                .and_then(Value::as_array)
            {
                for item in items {
                    if item_period_end.is_none() {
                        item_period_end = item.get("current_period_end").and_then(Value::as_i64);
                    }
                    if let Some(qty_val) = item.get("quantity")
                        && !qty_val.is_null()
                        && qty_val.as_i64() != Some(1)
                    {
                        invalid_quantity = true;
                    }
                    let price_val = item
                        .get("price")
                        .and_then(|p| p.get("id"))
                        .or_else(|| item.get("plan").and_then(|p| p.get("id")));
                    let raw_price = price_val
                        .and_then(Value::as_str)
                        .ok_or("Subscription item missing price ID")?;
                    price_ids.push(raw_price.to_owned());
                }
            }

            let cancel_at_period_end = obj
                .get("cancel_at_period_end")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let current_period_end = obj
                .get("current_period_end")
                .and_then(Value::as_i64)
                .or(item_period_end)
                .and_then(|ts| DateTime::from_timestamp(ts, 0));
            let stripe_created = obj
                .get("created")
                .and_then(Value::as_i64)
                .filter(|&ts| ts >= 0)
                .unwrap_or(0);
            let metadata_org = parse_metadata_org(obj);
            let metadata_mode = parse_metadata_mode(obj);

            ParsedStripeEventKind::Subscription(ParsedSubscriptionPayload {
                subscription_id,
                customer_id,
                status,
                price_ids,
                invalid_quantity,
                cancel_at_period_end,
                current_period_end,
                stripe_created,
                metadata_org,
                metadata_mode,
            })
        }
        "checkout.session.completed"
        | "checkout.session.expired"
        | "checkout.session.async_payment_succeeded"
        | "checkout.session.async_payment_failed" => {
            let session_id = obj
                .get("id")
                .and_then(Value::as_str)
                .and_then(|s| validate_checkout_session_id(expected_mode, s))
                .ok_or("Missing or invalid Stripe checkout session ID for this mode")?
                .to_owned();
            let customer_id = extract_stripe_id(obj.get("customer"), "cus_", 5);
            ParsedStripeEventKind::CheckoutSession(ParsedCheckoutSessionPayload {
                session_id,
                customer_id,
                client_reference_org: parse_client_reference_org(obj),
                metadata_org: parse_metadata_org(obj),
                metadata_mode: parse_metadata_mode(obj),
                completed: matches!(
                    event_type.as_str(),
                    "checkout.session.completed" | "checkout.session.async_payment_succeeded"
                ),
            })
        }
        "invoice.payment_failed" | "invoice.payment_action_required" => {
            let customer_id = extract_stripe_id(obj.get("customer"), "cus_", 5)
                .ok_or("Missing or invalid Stripe invoice customer ID")?;
            let subscription_id = extract_invoice_subscription_id(obj);
            let billing_reason = obj
                .get("billing_reason")
                .and_then(Value::as_str)
                .map(str::to_owned);
            ParsedStripeEventKind::InvoicePaymentFailed(ParsedInvoiceFailedPayload {
                customer_id,
                subscription_id,
                billing_reason,
            })
        }
        "invoice.paid" | "invoice.payment_succeeded" => {
            let customer_id = extract_stripe_id(obj.get("customer"), "cus_", 5)
                .ok_or("Missing or invalid Stripe invoice customer ID")?;
            let subscription_id = extract_invoice_subscription_id(obj);
            let billing_reason = obj
                .get("billing_reason")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let paid = obj.get("paid").and_then(Value::as_bool);
            let invoice_status = obj.get("status").and_then(Value::as_str).map(str::to_owned);
            ParsedStripeEventKind::InvoicePaid(ParsedInvoicePaidPayload {
                customer_id,
                subscription_id,
                billing_reason,
                paid,
                invoice_status,
            })
        }
        _ => ParsedStripeEventKind::Other,
    };

    let payload_sha256: [u8; 32] = Sha256::digest(raw_body).into();
    Ok(ParsedStripeEvent {
        id,
        event_type,
        created,
        payload_sha256,
        kind,
    })
}

async fn stripe_webhook_handler(
    State(state): State<BillingWebhookState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let config = match state.config.load() {
        ConfigResolution::Active(cfg) => cfg,
        ConfigResolution::Inactive(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "Stripe billing webhook is disabled"})),
            )
                .into_response();
        }
    };
    if body.len() > MAX_WEBHOOK_BODY_BYTES {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({"error": "Payload too large"})),
        )
            .into_response();
    }

    let now = Utc::now();
    if !verify_stripe_signature(&config.webhook_secret, &headers, &body, now) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "Webhook signature verification failed"})),
        )
            .into_response();
    }

    let event = match parse_stripe_event(&body, config.mode) {
        Ok(ev) => ev,
        Err(msg) => {
            return (StatusCode::BAD_REQUEST, Json(json!({"error": msg}))).into_response();
        }
    };

    match reconcile_webhook_event(&state.db, &config, event).await {
        Ok(outcome) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "outcome": outcome.as_str(),
                "mode": config.mode.as_str(),
            })),
        )
            .into_response(),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "Temporary persistence error"})),
        )
            .into_response(),
    }
}

#[derive(sqlx::FromRow)]
struct WebhookSubRow {
    organization_id: Uuid,
    stripe_customer_id: String,
    stripe_mode: String,
    stripe_price_id: String,
    plan: String,
    status: String,
    last_event_created: i64,
    last_event_type: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CustomerLookup {
    Found(Uuid),
    Unmapped,
    ModeMismatch(Uuid),
}

#[derive(sqlx::FromRow)]
struct CustomerLookupRow {
    organization_id: Uuid,
    stripe_mode: String,
}

async fn reconcile_webhook_event(
    db: &PgPool,
    config: &StripeConfig,
    event: ParsedStripeEvent,
) -> Result<WebhookOutcome> {
    let mut tx = db.begin().await?;

    let claimed: Option<String> = sqlx::query_scalar(
        "INSERT INTO stripe_webhook_events( \
            stripe_event_id, stripe_mode, event_type, event_created, payload_sha256, outcome \
         ) \
         VALUES ($1, $2, $3, $4, $5, 'ignored_event') \
         ON CONFLICT (stripe_event_id) DO NOTHING \
         RETURNING stripe_event_id",
    )
    .bind(&event.id)
    .bind(config.mode.as_str())
    .bind(&event.event_type)
    .bind(event.created)
    .bind(event.payload_sha256.as_slice())
    .fetch_optional(&mut *tx)
    .await?;

    if claimed.is_none() {
        let existing_mode: Option<String> = sqlx::query_scalar(
            "SELECT stripe_mode FROM stripe_webhook_events WHERE stripe_event_id = $1",
        )
        .bind(&event.id)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        if existing_mode
            .as_deref()
            .is_some_and(|m| m != config.mode.as_str())
        {
            return Ok(WebhookOutcome::RejectedModeMismatch);
        }
        return Ok(WebhookOutcome::Duplicate);
    }

    let result = match &event.kind {
        ParsedStripeEventKind::Subscription(sub) => {
            reconcile_subscription_event(&mut tx, config, &event, sub).await?
        }
        ParsedStripeEventKind::CheckoutSession(session) => {
            reconcile_checkout_session_event(&mut tx, config, session).await?
        }
        ParsedStripeEventKind::InvoicePaymentFailed(inv) => {
            reconcile_invoice_failed_event(&mut tx, config, &event, inv).await?
        }
        ParsedStripeEventKind::InvoicePaid(inv) => {
            reconcile_invoice_paid_event(&mut tx, config, &event, inv).await?
        }
        ParsedStripeEventKind::Other => {
            ReconcileResult::new(None, None, None, WebhookOutcome::IgnoredEvent)
        }
    };

    sqlx::query(
        "UPDATE stripe_webhook_events \
         SET organization_id = $2, \
             stripe_customer_id = $3, \
             stripe_subscription_id = $4, \
             outcome = $5 \
         WHERE stripe_event_id = $1",
    )
    .bind(&event.id)
    .bind(result.organization_id)
    .bind(result.stripe_customer_id.as_deref())
    .bind(result.stripe_subscription_id.as_deref())
    .bind(result.outcome.as_str())
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(result.outcome)
}

async fn resolve_customer_org(
    conn: &mut PgConnection,
    customer_id: &str,
    expected_mode: StripeMode,
) -> Result<CustomerLookup> {
    let row: Option<CustomerLookupRow> = sqlx::query_as(
        "SELECT organization_id, stripe_mode \
         FROM stripe_customers \
         WHERE stripe_customer_id = $1",
    )
    .bind(customer_id)
    .fetch_optional(conn)
    .await?;
    Ok(match row {
        None => CustomerLookup::Unmapped,
        Some(r) if r.stripe_mode == expected_mode.as_str() => {
            CustomerLookup::Found(r.organization_id)
        }
        Some(r) => CustomerLookup::ModeMismatch(r.organization_id),
    })
}

async fn lock_org_plan(conn: &mut PgConnection, org_id: Uuid) -> Result<Option<String>> {
    let plan: Option<String> =
        sqlx::query_scalar("SELECT plan FROM organizations WHERE id = $1 FOR UPDATE")
            .bind(org_id)
            .fetch_optional(conn)
            .await?;
    Ok(plan)
}

fn resolve_trusted_price(
    config: &StripeConfig,
    price_ids: &[String],
    invalid_quantity: bool,
) -> Option<(String, BillingPlan)> {
    if invalid_quantity || price_ids.len() != 1 {
        return None;
    }
    let raw_price = &price_ids[0];
    let plan = config.plan_for_price(raw_price)?;
    Some((raw_price.clone(), plan))
}

fn is_terminal_stripe_status(status: &str) -> bool {
    matches!(status, "canceled" | "incomplete_expired")
}

fn is_stale_subscription_event(
    existing: &WebhookSubRow,
    event_type: &str,
    event_created: i64,
    new_status: StripeSubStatus,
) -> bool {
    if is_terminal_stripe_status(&existing.status) {
        return true;
    }
    if event_created < existing.last_event_created {
        return true;
    }
    if event_created == existing.last_event_created {
        if event_type == "customer.subscription.created"
            && existing.last_event_type != "customer.subscription.created"
        {
            return true;
        }
        if new_status == StripeSubStatus::Incomplete && existing.status != "incomplete" {
            return true;
        }
        if event_type == "customer.subscription.created"
            && new_status == StripeSubStatus::Trialing
            && existing.status == "active"
        {
            return true;
        }
    }
    false
}

async fn reconcile_subscription_event(
    conn: &mut PgConnection,
    config: &StripeConfig,
    event: &ParsedStripeEvent,
    sub: &ParsedSubscriptionPayload,
) -> Result<ReconcileResult> {
    let cust = Some(sub.customer_id.clone());
    let sub_id = Some(sub.subscription_id.clone());

    let org_id = match resolve_customer_org(&mut *conn, &sub.customer_id, config.mode).await? {
        CustomerLookup::Found(id) => id,
        CustomerLookup::Unmapped => {
            return Ok(ReconcileResult::new(
                None,
                cust,
                sub_id,
                WebhookOutcome::IgnoredUnmappedCustomer,
            ));
        }
        CustomerLookup::ModeMismatch(id) => {
            return Ok(ReconcileResult::new(
                Some(id),
                cust,
                sub_id,
                WebhookOutcome::RejectedModeMismatch,
            ));
        }
    };

    if !sub.metadata_mode.matches(config.mode) {
        return Ok(ReconcileResult::new(
            Some(org_id),
            cust,
            sub_id,
            WebhookOutcome::RejectedModeMismatch,
        ));
    }

    if !sub.metadata_org.matches(org_id) {
        return Ok(ReconcileResult::new(
            Some(org_id),
            cust,
            sub_id,
            WebhookOutcome::RejectedCustomerMismatch,
        ));
    }

    let Some(org_plan) = lock_org_plan(&mut *conn, org_id).await? else {
        return Ok(ReconcileResult::new(
            None,
            cust,
            sub_id,
            WebhookOutcome::IgnoredUnmappedCustomer,
        ));
    };
    if org_plan == "internal" {
        return Ok(ReconcileResult::new(
            Some(org_id),
            cust,
            sub_id,
            WebhookOutcome::IgnoredInternal,
        ));
    }

    if has_other_mode_records(&mut *conn, org_id, config.mode).await? {
        return Ok(ReconcileResult::new(
            Some(org_id),
            cust,
            sub_id,
            WebhookOutcome::RejectedModeMismatch,
        ));
    }

    let existing: Option<WebhookSubRow> = sqlx::query_as(
        "SELECT organization_id, stripe_customer_id, stripe_mode, stripe_price_id, plan, status, \
                last_event_created, last_event_type \
         FROM stripe_subscriptions \
         WHERE stripe_subscription_id = $1 \
         FOR UPDATE",
    )
    .bind(&sub.subscription_id)
    .fetch_optional(&mut *conn)
    .await?;

    if let Some(ref row) = existing {
        if row.stripe_mode != config.mode.as_str() {
            return Ok(ReconcileResult::new(
                Some(org_id),
                cust,
                sub_id,
                WebhookOutcome::RejectedModeMismatch,
            ));
        }
        if row.organization_id != org_id || row.stripe_customer_id != sub.customer_id {
            return Ok(ReconcileResult::new(
                Some(org_id),
                cust,
                sub_id,
                WebhookOutcome::RejectedCustomerMismatch,
            ));
        }
    }

    let (trusted_price_id, trusted_plan_str) = if let Some(ref row) = existing
        && !matches!(
            sub.status,
            StripeSubStatus::Active | StripeSubStatus::Trialing
        ) {
        // A retired price must never prevent revocation. Only an entitled
        // subscription with a currently trusted price can change the plan.
        (row.stripe_price_id.clone(), row.plan.clone())
    } else if let Some((price_id, plan)) =
        resolve_trusted_price(config, &sub.price_ids, sub.invalid_quantity)
    {
        (price_id, plan.as_str().to_owned())
    } else {
        return Ok(ReconcileResult::new(
            Some(org_id),
            cust,
            sub_id,
            WebhookOutcome::RejectedUntrustedPrice,
        ));
    };

    if let Some(ref row) = existing
        && is_stale_subscription_event(row, &event.event_type, event.created, sub.status)
    {
        return Ok(ReconcileResult::new(
            Some(org_id),
            cust,
            sub_id,
            WebhookOutcome::Stale,
        ));
    }

    sqlx::query(
        "INSERT INTO stripe_subscriptions( \
            stripe_subscription_id, organization_id, stripe_customer_id, \
            stripe_price_id, plan, status, cancel_at_period_end, \
            current_period_end, stripe_created, last_event_created, \
            last_event_type, last_event_id, stripe_mode, updated_at \
         ) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, now()) \
         ON CONFLICT (stripe_subscription_id) DO UPDATE SET \
            stripe_price_id = EXCLUDED.stripe_price_id, \
            plan = EXCLUDED.plan, \
            status = EXCLUDED.status, \
            cancel_at_period_end = EXCLUDED.cancel_at_period_end, \
            current_period_end = EXCLUDED.current_period_end, \
            stripe_created = GREATEST(stripe_subscriptions.stripe_created, EXCLUDED.stripe_created), \
            last_event_created = EXCLUDED.last_event_created, \
            last_event_type = EXCLUDED.last_event_type, \
            last_event_id = EXCLUDED.last_event_id, \
            updated_at = now()",
    )
    .bind(&sub.subscription_id)
    .bind(org_id)
    .bind(&sub.customer_id)
    .bind(&trusted_price_id)
    .bind(&trusted_plan_str)
    .bind(sub.status.as_str())
    .bind(sub.cancel_at_period_end)
    .bind(sub.current_period_end)
    .bind(sub.stripe_created)
    .bind(event.created)
    .bind(&event.event_type)
    .bind(&event.id)
    .bind(config.mode.as_str())
    .execute(&mut *conn)
    .await?;

    if matches!(
        sub.status,
        StripeSubStatus::Active | StripeSubStatus::Trialing
    ) {
        sqlx::query(
            "UPDATE stripe_checkout_sessions \
             SET status = 'complete', updated_at = now() \
             WHERE organization_id = $1 AND stripe_mode = $2 AND status = 'open'",
        )
        .bind(org_id)
        .bind(config.mode.as_str())
        .execute(&mut *conn)
        .await?;
    }

    recompute_organization_state(&mut *conn, org_id, config.mode).await?;

    let outcome = if matches!(
        sub.status,
        StripeSubStatus::Incomplete | StripeSubStatus::IncompleteExpired
    ) {
        WebhookOutcome::IgnoredIncomplete
    } else {
        WebhookOutcome::Applied
    };
    Ok(ReconcileResult::new(Some(org_id), cust, sub_id, outcome))
}

async fn reconcile_checkout_session_event(
    conn: &mut PgConnection,
    config: &StripeConfig,
    session: &ParsedCheckoutSessionPayload,
) -> Result<ReconcileResult> {
    let Some(ref customer_id) = session.customer_id else {
        return Ok(ReconcileResult::new(
            None,
            None,
            None,
            WebhookOutcome::IgnoredUnmappedCustomer,
        ));
    };
    let cust = Some(customer_id.clone());

    let org_id = match resolve_customer_org(&mut *conn, customer_id, config.mode).await? {
        CustomerLookup::Found(id) => id,
        CustomerLookup::Unmapped => {
            return Ok(ReconcileResult::new(
                None,
                cust,
                None,
                WebhookOutcome::IgnoredUnmappedCustomer,
            ));
        }
        CustomerLookup::ModeMismatch(id) => {
            return Ok(ReconcileResult::new(
                Some(id),
                cust,
                None,
                WebhookOutcome::RejectedModeMismatch,
            ));
        }
    };

    if !session.metadata_mode.matches(config.mode) {
        return Ok(ReconcileResult::new(
            Some(org_id),
            cust,
            None,
            WebhookOutcome::RejectedModeMismatch,
        ));
    }

    if !session.client_reference_org.matches(org_id) || !session.metadata_org.matches(org_id) {
        return Ok(ReconcileResult::new(
            Some(org_id),
            cust,
            None,
            WebhookOutcome::RejectedCustomerMismatch,
        ));
    }

    let Some(org_plan) = lock_org_plan(&mut *conn, org_id).await? else {
        return Ok(ReconcileResult::new(
            None,
            cust,
            None,
            WebhookOutcome::IgnoredUnmappedCustomer,
        ));
    };
    if org_plan == "internal" {
        return Ok(ReconcileResult::new(
            Some(org_id),
            cust,
            None,
            WebhookOutcome::IgnoredInternal,
        ));
    }

    if has_other_mode_records(&mut *conn, org_id, config.mode).await? {
        return Ok(ReconcileResult::new(
            Some(org_id),
            cust,
            None,
            WebhookOutcome::RejectedModeMismatch,
        ));
    }

    let next_status = if session.completed {
        "complete"
    } else {
        "expired"
    };
    let changed = sqlx::query(
        "UPDATE stripe_checkout_sessions \
         SET status = $5, updated_at = now() \
         WHERE stripe_session_id = $1 \
           AND organization_id = $2 \
           AND stripe_customer_id = $3 \
           AND stripe_mode = $4 \
           AND status = 'open'",
    )
    .bind(&session.session_id)
    .bind(org_id)
    .bind(customer_id)
    .bind(config.mode.as_str())
    .bind(next_status)
    .execute(&mut *conn)
    .await?
    .rows_affected();

    // Checkout session webhooks never grant paid access directly; verified subscription
    // lifecycle events with trusted Stripe price IDs control organization plan and status.
    let outcome = if changed > 0 {
        WebhookOutcome::Applied
    } else {
        WebhookOutcome::IgnoredEvent
    };
    Ok(ReconcileResult::new(Some(org_id), cust, None, outcome))
}

async fn reconcile_invoice_failed_event(
    conn: &mut PgConnection,
    config: &StripeConfig,
    event: &ParsedStripeEvent,
    inv: &ParsedInvoiceFailedPayload,
) -> Result<ReconcileResult> {
    let cust = Some(inv.customer_id.clone());
    let sub_id = inv.subscription_id.clone();

    if inv.billing_reason.as_deref() == Some("subscription_create") {
        return Ok(ReconcileResult::new(
            None,
            cust,
            sub_id,
            WebhookOutcome::IgnoredEvent,
        ));
    }
    let Some(ref subscription_id) = inv.subscription_id else {
        return Ok(ReconcileResult::new(
            None,
            cust,
            None,
            WebhookOutcome::IgnoredEvent,
        ));
    };

    let org_id = match resolve_customer_org(&mut *conn, &inv.customer_id, config.mode).await? {
        CustomerLookup::Found(id) => id,
        CustomerLookup::Unmapped => {
            return Ok(ReconcileResult::new(
                None,
                cust,
                sub_id,
                WebhookOutcome::IgnoredUnmappedCustomer,
            ));
        }
        CustomerLookup::ModeMismatch(id) => {
            return Ok(ReconcileResult::new(
                Some(id),
                cust,
                sub_id,
                WebhookOutcome::RejectedModeMismatch,
            ));
        }
    };

    let Some(org_plan) = lock_org_plan(&mut *conn, org_id).await? else {
        return Ok(ReconcileResult::new(
            None,
            cust,
            sub_id,
            WebhookOutcome::IgnoredUnmappedCustomer,
        ));
    };
    if org_plan == "internal" {
        return Ok(ReconcileResult::new(
            Some(org_id),
            cust,
            sub_id,
            WebhookOutcome::IgnoredInternal,
        ));
    }

    if has_other_mode_records(&mut *conn, org_id, config.mode).await? {
        return Ok(ReconcileResult::new(
            Some(org_id),
            cust,
            sub_id,
            WebhookOutcome::RejectedModeMismatch,
        ));
    }

    let existing: Option<WebhookSubRow> = sqlx::query_as(
        "SELECT organization_id, stripe_customer_id, stripe_mode, stripe_price_id, plan, status, \
                last_event_created, last_event_type \
         FROM stripe_subscriptions \
         WHERE stripe_subscription_id = $1 \
         FOR UPDATE",
    )
    .bind(subscription_id)
    .fetch_optional(&mut *conn)
    .await?;

    let Some(row) = existing else {
        return Ok(ReconcileResult::new(
            Some(org_id),
            cust,
            sub_id,
            WebhookOutcome::IgnoredEvent,
        ));
    };

    if row.stripe_mode != config.mode.as_str() {
        return Ok(ReconcileResult::new(
            Some(org_id),
            cust,
            sub_id,
            WebhookOutcome::RejectedModeMismatch,
        ));
    }

    if row.organization_id != org_id || row.stripe_customer_id != inv.customer_id {
        return Ok(ReconcileResult::new(
            Some(org_id),
            cust,
            sub_id,
            WebhookOutcome::RejectedCustomerMismatch,
        ));
    }

    if event.created <= row.last_event_created
        || !matches!(row.status.as_str(), "active" | "trialing")
    {
        return Ok(ReconcileResult::new(
            Some(org_id),
            cust,
            sub_id,
            WebhookOutcome::Stale,
        ));
    }

    sqlx::query(
        "UPDATE stripe_subscriptions \
         SET status = 'past_due', \
             last_event_created = $2, \
             last_event_type = $3, \
             last_event_id = $4, \
             updated_at = now() \
         WHERE stripe_subscription_id = $1 AND stripe_mode = $5",
    )
    .bind(subscription_id)
    .bind(event.created)
    .bind(&event.event_type)
    .bind(&event.id)
    .bind(config.mode.as_str())
    .execute(&mut *conn)
    .await?;

    recompute_organization_state(&mut *conn, org_id, config.mode).await?;
    Ok(ReconcileResult::new(
        Some(org_id),
        cust,
        sub_id,
        WebhookOutcome::Applied,
    ))
}

async fn reconcile_invoice_paid_event(
    conn: &mut PgConnection,
    config: &StripeConfig,
    event: &ParsedStripeEvent,
    inv: &ParsedInvoicePaidPayload,
) -> Result<ReconcileResult> {
    let cust = Some(inv.customer_id.clone());
    let sub_id = inv.subscription_id.clone();

    if inv.billing_reason.as_deref() == Some("subscription_create")
        || inv.paid == Some(false)
        || inv.invoice_status.as_deref().is_some_and(|s| s != "paid")
    {
        return Ok(ReconcileResult::new(
            None,
            cust,
            sub_id,
            WebhookOutcome::IgnoredEvent,
        ));
    }
    let Some(ref subscription_id) = inv.subscription_id else {
        return Ok(ReconcileResult::new(
            None,
            cust,
            None,
            WebhookOutcome::IgnoredEvent,
        ));
    };

    let org_id = match resolve_customer_org(&mut *conn, &inv.customer_id, config.mode).await? {
        CustomerLookup::Found(id) => id,
        CustomerLookup::Unmapped => {
            return Ok(ReconcileResult::new(
                None,
                cust,
                sub_id,
                WebhookOutcome::IgnoredUnmappedCustomer,
            ));
        }
        CustomerLookup::ModeMismatch(id) => {
            return Ok(ReconcileResult::new(
                Some(id),
                cust,
                sub_id,
                WebhookOutcome::RejectedModeMismatch,
            ));
        }
    };

    let Some(org_plan) = lock_org_plan(&mut *conn, org_id).await? else {
        return Ok(ReconcileResult::new(
            None,
            cust,
            sub_id,
            WebhookOutcome::IgnoredUnmappedCustomer,
        ));
    };
    if org_plan == "internal" {
        return Ok(ReconcileResult::new(
            Some(org_id),
            cust,
            sub_id,
            WebhookOutcome::IgnoredInternal,
        ));
    }

    if has_other_mode_records(&mut *conn, org_id, config.mode).await? {
        return Ok(ReconcileResult::new(
            Some(org_id),
            cust,
            sub_id,
            WebhookOutcome::RejectedModeMismatch,
        ));
    }

    let existing: Option<WebhookSubRow> = sqlx::query_as(
        "SELECT organization_id, stripe_customer_id, stripe_mode, stripe_price_id, plan, status, \
                last_event_created, last_event_type \
         FROM stripe_subscriptions \
         WHERE stripe_subscription_id = $1 \
         FOR UPDATE",
    )
    .bind(subscription_id)
    .fetch_optional(&mut *conn)
    .await?;

    let Some(row) = existing else {
        return Ok(ReconcileResult::new(
            Some(org_id),
            cust,
            sub_id,
            WebhookOutcome::IgnoredEvent,
        ));
    };

    if row.stripe_mode != config.mode.as_str() {
        return Ok(ReconcileResult::new(
            Some(org_id),
            cust,
            sub_id,
            WebhookOutcome::RejectedModeMismatch,
        ));
    }

    if row.organization_id != org_id || row.stripe_customer_id != inv.customer_id {
        return Ok(ReconcileResult::new(
            Some(org_id),
            cust,
            sub_id,
            WebhookOutcome::RejectedCustomerMismatch,
        ));
    }

    if is_terminal_stripe_status(&row.status) || event.created <= row.last_event_created {
        return Ok(ReconcileResult::new(
            Some(org_id),
            cust,
            sub_id,
            WebhookOutcome::Stale,
        ));
    }

    if matches!(row.status.as_str(), "active" | "trialing") {
        return Ok(ReconcileResult::new(
            Some(org_id),
            cust,
            sub_id,
            WebhookOutcome::IgnoredEvent,
        ));
    }

    if !matches!(row.status.as_str(), "past_due" | "unpaid") {
        return Ok(ReconcileResult::new(
            Some(org_id),
            cust,
            sub_id,
            WebhookOutcome::Stale,
        ));
    }

    if config.plan_for_price(&row.stripe_price_id).is_none() {
        return Ok(ReconcileResult::new(
            Some(org_id),
            cust,
            sub_id,
            WebhookOutcome::RejectedUntrustedPrice,
        ));
    }

    sqlx::query(
        "UPDATE stripe_subscriptions \
         SET status = 'active', \
             last_event_created = $2, \
             last_event_type = $3, \
             last_event_id = $4, \
             updated_at = now() \
         WHERE stripe_subscription_id = $1 AND stripe_mode = $5",
    )
    .bind(subscription_id)
    .bind(event.created)
    .bind(&event.event_type)
    .bind(&event.id)
    .bind(config.mode.as_str())
    .execute(&mut *conn)
    .await?;

    recompute_organization_state(&mut *conn, org_id, config.mode).await?;
    Ok(ReconcileResult::new(
        Some(org_id),
        cust,
        sub_id,
        WebhookOutcome::Applied,
    ))
}

fn subscription_status_priority(status: &str) -> Option<u8> {
    match status {
        "active" => Some(4),
        "trialing" => Some(3),
        "past_due" => Some(2),
        "unpaid" | "paused" => Some(1),
        "canceled" => Some(0),
        _ => None,
    }
}

fn plan_priority(plan: &str) -> u8 {
    match plan {
        "agency" => 2,
        "starter" => 1,
        _ => 0,
    }
}

fn select_primary_subscription(subs: &[ProjectionSubRow]) -> Option<&ProjectionSubRow> {
    subs.iter()
        .filter_map(|sub| {
            let status_rank = subscription_status_priority(&sub.status)?;
            let plan_rank = if status_rank > 0 {
                plan_priority(&sub.plan)
            } else {
                0
            };
            Some((
                (
                    status_rank,
                    plan_rank,
                    sub.last_event_created,
                    sub.stripe_created,
                    sub.stripe_subscription_id.as_str(),
                ),
                sub,
            ))
        })
        .max_by(|(a, _), (b, _)| a.cmp(b))
        .map(|(_, sub)| sub)
}

fn map_org_status(stripe_status: &str) -> Option<&'static str> {
    match stripe_status {
        "active" => Some("active"),
        "trialing" => Some("trialing"),
        "past_due" | "unpaid" | "paused" => Some("past_due"),
        "canceled" => Some("canceled"),
        _ => None,
    }
}

async fn recompute_organization_state(
    conn: &mut PgConnection,
    org_id: Uuid,
    mode: StripeMode,
) -> Result<()> {
    let subs: Vec<ProjectionSubRow> = sqlx::query_as(
        "SELECT stripe_subscription_id, plan, status, cancel_at_period_end, \
                current_period_end, stripe_created, last_event_created \
         FROM stripe_subscriptions \
         WHERE organization_id = $1 AND stripe_mode = $2",
    )
    .bind(org_id)
    .bind(mode.as_str())
    .fetch_all(&mut *conn)
    .await?;

    let Some(primary) = select_primary_subscription(&subs) else {
        return Ok(());
    };
    let Some(org_status) = map_org_status(&primary.status) else {
        return Ok(());
    };

    sqlx::query(
        "UPDATE organizations \
         SET plan = $2, status = $3, kind = CASE WHEN $2='agency' AND $3 IN ('active','trialing') THEN 'agency' ELSE kind END \
         WHERE id = $1 AND plan <> 'internal'",
    )
    .bind(org_id)
    .bind(&primary.plan)
    .bind(org_status)
    .execute(conn)
    .await?;
    Ok(())
}
