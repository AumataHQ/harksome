//! Authenticated Unipile account-status webhooks and Hosted Auth completion callbacks.
//!
//! Security boundaries:
//! - Both routes stay disabled and fail closed (`503 Service Unavailable`) until explicitly
//!   enabled and configured by the server owner.
//! - Account status (`POST /webhooks/unipile/account-status`) is separately authenticated using
//!   `unipile-signature` (HMAC-SHA256 with replay window) and/or custom `Unipile-Auth` header.
//!   When both are configured, both MUST validate (no downgrade).
//! - Hosted Auth completion (`POST /webhooks/unipile/hosted-auth`) is isolated on its own route
//!   and fails closed unless explicitly enabled with:
//!   1. A strictly validated server-configured `COMET_UNIPILE_HOSTED_AUTH_NOTIFY_URL`.
//!   2. A valid fail-closed per-workspace credential allowlist (`COMET_UNIPILE_WORKSPACE_ALLOWLIST`
//!      via `unipile::WorkspaceCredentialAllowlist`) binding exact workspace UUIDs to dedicated
//!      `env:UNIPILE_<ALIAS>` server aliases.
//!   3. Explicit webhook authentication: route-level `COMET_UNIPILE_HOSTED_AUTH_SECRET`
//!      (`unipile-signature`) and/or `COMET_UNIPILE_HOSTED_AUTH_AUTH` (`Unipile-Auth`), and/or
//!      per-workspace-alias signing (`COMET_UNIPILE_HOSTED_AUTH_ALIAS_SIGNATURE=1` verified against
//!      `<ALIAS>_WEBHOOK_SECRET` via `UnipileAccountService::handle_signed_hosted_auth_notify`).
//!      When multiple auth controls are configured, every configured control MUST validate.
//!   4. A high-entropy single-use `state_token` bound to `unipile_connect_sessions.state_hash`.
//!   5. Authoritative binding via `UnipileAccountService::handle_signed_hosted_auth_notify` /
//!      `UnipileAccountService::handle_hosted_auth_notify`, enforcing `GET /api/v1/accounts/{id}`,
//!      channel compatibility, and verified mailbox/LinkedIn identity match against
//!      `sender_accounts.address`.
//! - Payload-supplied tenant fields (`workspace_id`, `workspace`, `tenant_id`, `sender_id`) are
//!   never trusted.
//! - Stale or out-of-order notifications can never re-enable an explicitly disconnected account.
//! - Raw callback bodies, secrets, and Hosted Auth state tokens are never persisted in PostgreSQL
//!   or returned in HTTP responses or logs.

use crate::unipile::{
    self, AccountStatus, DsnPolicy, HostedAuthNotifyPayload, ProviderCallError,
    SelfServiceUnipileConfig, UnipileAccountRecord, UnipileAccountService, UnipileClient,
    WORKSPACE_ALLOWLIST_ENV, WorkspaceCredentialAllowlist, account_type_matches_channel,
    emit_event, invalidate_sender_plans, is_self_service_credential_ref,
    resolve_sender_client_with_lookup, validate_hosted_notify_url, verify_custom_auth_header,
    verify_unipile_signature, workspace_lock,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, RawQuery, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::post,
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::env;
use std::fmt;
use std::sync::Arc;
use uuid::Uuid;

pub const ACCOUNT_STATUS_PATH: &str = "/webhooks/unipile/account-status";
pub const HOSTED_AUTH_PATH: &str = "/webhooks/unipile/hosted-auth";

const MAX_BODY_BYTES: usize = 262_144;
const MAX_QUERY_BYTES: usize = 4_096;
const DEFAULT_MAX_SKEW_SECS: i64 = 300;
const MAX_ALLOWED_SKEW_SECS: i64 = 86_400;
const MIN_SECRET_LEN: usize = 16;
const MIN_STATE_TOKEN_LEN: usize = 32;
const MAX_STATE_TOKEN_LEN: usize = 200;

/// Configuration for the separately authenticated account-status webhook route.
#[derive(Clone, Default)]
pub struct AccountStatusConfig {
    pub enabled: bool,
    pub webhook_secret: Option<String>,
    pub auth_token: Option<String>,
    pub max_skew_secs: i64,
}

impl fmt::Debug for AccountStatusConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccountStatusConfig")
            .field("enabled", &self.enabled)
            .field(
                "webhook_secret",
                &self.webhook_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "auth_token",
                &self.auth_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("max_skew_secs", &self.max_skew_secs)
            .finish()
    }
}

impl AccountStatusConfig {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            webhook_secret: None,
            auth_token: None,
            max_skew_secs: DEFAULT_MAX_SKEW_SECS,
        }
    }

    pub fn is_active(&self) -> bool {
        self.enabled && (self.webhook_secret.is_some() || self.auth_token.is_some())
    }

    #[cfg(test)]
    pub(crate) fn parse(
        enabled_raw: Option<&str>,
        max_skew_raw: Option<&str>,
        webhook_secret_raw: Option<&str>,
        auth_token_raw: Option<&str>,
    ) -> Result<Self> {
        Self::parse_for_v2(
            enabled_raw,
            max_skew_raw,
            webhook_secret_raw,
            auth_token_raw,
            false,
        )
    }

    pub(crate) fn parse_for_v2(
        enabled_raw: Option<&str>,
        max_skew_raw: Option<&str>,
        webhook_secret_raw: Option<&str>,
        auth_token_raw: Option<&str>,
        v2_enabled: bool,
    ) -> Result<Self> {
        let enabled = parse_bool_env("COMET_UNIPILE_ACCOUNT_STATUS_ENABLED", enabled_raw)?;
        let max_skew_secs =
            parse_max_skew_env("COMET_UNIPILE_ACCOUNT_STATUS_MAX_SKEW_SECS", max_skew_raw)?;

        if !enabled {
            return Ok(Self {
                max_skew_secs,
                ..Self::disabled()
            });
        }

        let webhook_secret =
            validate_secret("COMET_UNIPILE_ACCOUNT_STATUS_SECRET", webhook_secret_raw)?;
        let auth_token = validate_secret("COMET_UNIPILE_ACCOUNT_STATUS_AUTH", auth_token_raw)?;
        if v2_enabled {
            ensure!(
                webhook_secret.is_some(),
                "COMET_UNIPILE_V2=1 with COMET_UNIPILE_ACCOUNT_STATUS_ENABLED=1 requires COMET_UNIPILE_ACCOUNT_STATUS_SECRET for unipile-signature HMAC verification"
            );
        } else {
            ensure!(
                webhook_secret.is_some() || auth_token.is_some(),
                "COMET_UNIPILE_ACCOUNT_STATUS_ENABLED=1 requires COMET_UNIPILE_ACCOUNT_STATUS_SECRET and/or COMET_UNIPILE_ACCOUNT_STATUS_AUTH"
            );
        }

        Ok(Self {
            enabled: true,
            webhook_secret,
            auth_token,
            max_skew_secs,
        })
    }
}

/// Configuration for the isolated, auth-verified Hosted Auth completion callback route.
#[derive(Clone, Default)]
pub struct HostedAuthConfig {
    pub enabled: bool,
    pub notify_url: Option<String>,
    pub webhook_secret: Option<String>,
    pub auth_token: Option<String>,
    pub verify_alias_signature: bool,
    pub allowlist: Option<WorkspaceCredentialAllowlist>,
    pub self_service: Option<SelfServiceUnipileConfig>,
    pub max_skew_secs: i64,
    pub v2_enabled: bool,
}

impl fmt::Debug for HostedAuthConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostedAuthConfig")
            .field("enabled", &self.enabled)
            .field("notify_url", &self.notify_url)
            .field(
                "webhook_secret",
                &self.webhook_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "auth_token",
                &self.auth_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("verify_alias_signature", &self.verify_alias_signature)
            .field("allowlist_configured", &self.allowlist.is_some())
            .field("self_service_configured", &self.self_service.is_some())
            .field("max_skew_secs", &self.max_skew_secs)
            .field("v2_enabled", &self.v2_enabled)
            .finish()
    }
}

impl HostedAuthConfig {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            notify_url: None,
            webhook_secret: None,
            auth_token: None,
            verify_alias_signature: false,
            allowlist: None,
            self_service: None,
            max_skew_secs: DEFAULT_MAX_SKEW_SECS,
            v2_enabled: false,
        }
    }

    pub fn is_post_active(&self) -> bool {
        let has_backend = self.allowlist.is_some() || self.self_service.is_some();
        self.enabled
            && self.notify_url.is_some()
            && has_backend
            && if self.v2_enabled {
                self.webhook_secret.is_some() || self.verify_alias_signature
            } else {
                self.webhook_secret.is_some()
                    || self.auth_token.is_some()
                    || self.verify_alias_signature
            }
    }

    pub fn is_redirect_active(&self) -> bool {
        self.enabled
            && self.v2_enabled
            && self.notify_url.is_some()
            && (self.allowlist.is_some() || self.self_service.is_some())
    }

    pub fn is_active(&self) -> bool {
        self.is_post_active() || self.is_redirect_active()
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn parse(
        enabled_raw: Option<&str>,
        notify_url_raw: Option<&str>,
        allowlist_raw: Option<&str>,
        max_skew_raw: Option<&str>,
        webhook_secret_raw: Option<&str>,
        auth_token_raw: Option<&str>,
        alias_sig_raw: Option<&str>,
        policy: DsnPolicy,
    ) -> Result<Self> {
        Self::parse_for_v2(
            enabled_raw,
            notify_url_raw,
            allowlist_raw,
            max_skew_raw,
            webhook_secret_raw,
            auth_token_raw,
            alias_sig_raw,
            policy,
            false,
        )
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn parse_for_v2(
        enabled_raw: Option<&str>,
        notify_url_raw: Option<&str>,
        allowlist_raw: Option<&str>,
        max_skew_raw: Option<&str>,
        webhook_secret_raw: Option<&str>,
        auth_token_raw: Option<&str>,
        alias_sig_raw: Option<&str>,
        policy: DsnPolicy,
        v2_enabled: bool,
    ) -> Result<Self> {
        Self::parse_for_v2_with_self_service(
            enabled_raw,
            notify_url_raw,
            allowlist_raw,
            max_skew_raw,
            webhook_secret_raw,
            auth_token_raw,
            alias_sig_raw,
            policy,
            v2_enabled,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn parse_for_v2_with_self_service(
        enabled_raw: Option<&str>,
        notify_url_raw: Option<&str>,
        allowlist_raw: Option<&str>,
        max_skew_raw: Option<&str>,
        webhook_secret_raw: Option<&str>,
        auth_token_raw: Option<&str>,
        alias_sig_raw: Option<&str>,
        policy: DsnPolicy,
        v2_enabled: bool,
        self_service: Option<SelfServiceUnipileConfig>,
    ) -> Result<Self> {
        let enabled = parse_bool_env("COMET_UNIPILE_HOSTED_AUTH_ENABLED", enabled_raw)?;
        let max_skew_secs =
            parse_max_skew_env("COMET_UNIPILE_HOSTED_AUTH_MAX_SKEW_SECS", max_skew_raw)?;

        if !enabled {
            return Ok(Self {
                max_skew_secs,
                v2_enabled,
                ..Self::disabled()
            });
        }

        let notify_raw = notify_url_raw
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                anyhow!(
                    "COMET_UNIPILE_HOSTED_AUTH_ENABLED=1 requires COMET_UNIPILE_HOSTED_AUTH_NOTIFY_URL"
                )
            })?;
        let validated_notify = validate_hosted_notify_url(notify_raw, policy)
            .context("Invalid COMET_UNIPILE_HOSTED_AUTH_NOTIFY_URL")?
            .to_string();

        let allowlist = match allowlist_raw.map(str::trim).filter(|s| !s.is_empty()) {
            Some(allowlist_str) => Some(WorkspaceCredentialAllowlist::from_json(allowlist_str)?),
            None => None,
        };
        ensure!(
            allowlist.is_some() || self_service.is_some(),
            "COMET_UNIPILE_HOSTED_AUTH_ENABLED=1 requires {WORKSPACE_ALLOWLIST_ENV} mapping workspace UUIDs to env:UNIPILE_<ALIAS> aliases (or enabled self-service mailbox setup)"
        );

        let webhook_secret =
            validate_secret("COMET_UNIPILE_HOSTED_AUTH_SECRET", webhook_secret_raw)?;
        let auth_token = validate_secret("COMET_UNIPILE_HOSTED_AUTH_AUTH", auth_token_raw)?;
        let verify_alias_signature =
            parse_bool_env("COMET_UNIPILE_HOSTED_AUTH_ALIAS_SIGNATURE", alias_sig_raw)?;

        ensure!(
            !(webhook_secret.is_some() && verify_alias_signature),
            "COMET_UNIPILE_HOSTED_AUTH_SECRET and COMET_UNIPILE_HOSTED_AUTH_ALIAS_SIGNATURE=1 cannot both verify unipile-signature; choose one signature mode (optionally combined with COMET_UNIPILE_HOSTED_AUTH_AUTH)"
        );
        if self_service.is_some() {
            ensure!(
                v2_enabled,
                "Self-service Unipile hosted auth callbacks require COMET_UNIPILE_V2=1"
            );
            ensure!(
                webhook_secret.is_some(),
                "Self-service Unipile hosted auth callbacks require COMET_UNIPILE_HOSTED_AUTH_SECRET for unipile-signature HMAC verification"
            );
        }
        if v2_enabled {
            ensure!(
                auth_token.is_none() || webhook_secret.is_some() || verify_alias_signature,
                "COMET_UNIPILE_V2=1 cannot use COMET_UNIPILE_HOSTED_AUTH_AUTH without COMET_UNIPILE_HOSTED_AUTH_SECRET or COMET_UNIPILE_HOSTED_AUTH_ALIAS_SIGNATURE=1"
            );
        } else {
            ensure!(
                webhook_secret.is_some() || auth_token.is_some() || verify_alias_signature,
                "COMET_UNIPILE_HOSTED_AUTH_ENABLED=1 requires COMET_UNIPILE_HOSTED_AUTH_SECRET, COMET_UNIPILE_HOSTED_AUTH_AUTH, and/or COMET_UNIPILE_HOSTED_AUTH_ALIAS_SIGNATURE=1"
            );
        }

        Ok(Self {
            enabled: true,
            notify_url: Some(validated_notify),
            webhook_secret,
            auth_token,
            verify_alias_signature,
            allowlist,
            self_service,
            max_skew_secs,
            v2_enabled,
        })
    }
}

/// Opt-in flag equivalent to `crate::live::v2()` (`COMET_UNIPILE_V2=1`).
fn unipile_v2_enabled() -> bool {
    env::var("COMET_UNIPILE_V2").ok().as_deref().map(str::trim) == Some("1")
}

/// Combined server configuration for Unipile account lifecycle callbacks.
#[derive(Clone, Debug)]
pub struct AccountCallbacksConfig {
    pub account_status: AccountStatusConfig,
    pub hosted_auth: HostedAuthConfig,
    pub dsn_policy: DsnPolicy,
}

impl AccountCallbacksConfig {
    #[allow(dead_code)]
    pub fn disabled(dsn_policy: DsnPolicy) -> Self {
        Self {
            account_status: AccountStatusConfig::disabled(),
            hosted_auth: HostedAuthConfig::disabled(),
            dsn_policy,
        }
    }

    pub fn from_env() -> Result<Self> {
        let dsn_policy = unipile::dsn_policy_from_env();
        let v2_enabled = unipile_v2_enabled();
        let shared_skew = env_opt("COMET_UNIPILE_WEBHOOK_MAX_SKEW_SECS")?;

        let status_enabled = env_opt("COMET_UNIPILE_ACCOUNT_STATUS_ENABLED")?;
        let status_skew =
            env_opt("COMET_UNIPILE_ACCOUNT_STATUS_MAX_SKEW_SECS")?.or_else(|| shared_skew.clone());
        let status_secret = env_opt("COMET_UNIPILE_ACCOUNT_STATUS_SECRET")?;
        let status_auth = env_opt("COMET_UNIPILE_ACCOUNT_STATUS_AUTH")?;

        let hosted_enabled = env_opt("COMET_UNIPILE_HOSTED_AUTH_ENABLED")?;
        let hosted_notify_url = env_opt("COMET_UNIPILE_HOSTED_AUTH_NOTIFY_URL")?;
        let allowlist_raw = env_opt(WORKSPACE_ALLOWLIST_ENV)?;
        let hosted_skew = env_opt("COMET_UNIPILE_HOSTED_AUTH_MAX_SKEW_SECS")?.or(shared_skew);
        let hosted_secret = env_opt("COMET_UNIPILE_HOSTED_AUTH_SECRET")?;
        let hosted_auth = env_opt("COMET_UNIPILE_HOSTED_AUTH_AUTH")?;
        let hosted_alias_sig = env_opt("COMET_UNIPILE_HOSTED_AUTH_ALIAS_SIGNATURE")?;
        let self_service =
            SelfServiceUnipileConfig::parse_with_v2(v2_enabled, dsn_policy, |k| env::var(k).ok())?;

        Ok(Self {
            account_status: AccountStatusConfig::parse_for_v2(
                status_enabled.as_deref(),
                status_skew.as_deref(),
                status_secret.as_deref(),
                status_auth.as_deref(),
                v2_enabled,
            )?,
            hosted_auth: HostedAuthConfig::parse_for_v2_with_self_service(
                hosted_enabled.as_deref(),
                hosted_notify_url.as_deref(),
                allowlist_raw.as_deref(),
                hosted_skew.as_deref(),
                hosted_secret.as_deref(),
                hosted_auth.as_deref(),
                hosted_alias_sig.as_deref(),
                dsn_policy,
                v2_enabled,
                self_service,
            )?,
            dsn_policy,
        })
    }
}

/// Verify whether server-side signed Hosted Auth callbacks are ready for self-service V2
/// onboarding (`COMET_UNIPILE_HOSTED_AUTH_ENABLED=1`, valid `COMET_UNIPILE_HOSTED_AUTH_NOTIFY_URL`,
/// valid `COMET_UNIPILE_HOSTED_AUTH_SECRET`, and route-level HMAC mode without alias-signature mode).
pub(crate) fn self_service_hosted_auth_ready_from_env(policy: DsnPolicy) -> Result<bool> {
    let enabled = parse_bool_env(
        "COMET_UNIPILE_HOSTED_AUTH_ENABLED",
        env_opt("COMET_UNIPILE_HOSTED_AUTH_ENABLED")?.as_deref(),
    )?;
    if !enabled {
        return Ok(false);
    }
    let notify_url = env_opt("COMET_UNIPILE_HOSTED_AUTH_NOTIFY_URL")?;
    let Some(raw_notify) = notify_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(false);
    };
    if validate_hosted_notify_url(raw_notify, policy).is_err() {
        return Ok(false);
    }
    let alias_sig = parse_bool_env(
        "COMET_UNIPILE_HOSTED_AUTH_ALIAS_SIGNATURE",
        env_opt("COMET_UNIPILE_HOSTED_AUTH_ALIAS_SIGNATURE")?.as_deref(),
    )?;
    if alias_sig {
        return Ok(false);
    }
    let secret = validate_secret(
        "COMET_UNIPILE_HOSTED_AUTH_SECRET",
        env_opt("COMET_UNIPILE_HOSTED_AUTH_SECRET")?.as_deref(),
    )?;
    Ok(secret.is_some())
}

/// Resolve the validated server-configured Hosted Auth `notify_url` when callbacks are enabled.
pub(crate) fn configured_hosted_auth_notify_url_from_env(
    policy: DsnPolicy,
) -> Result<Option<String>> {
    let enabled = parse_bool_env(
        "COMET_UNIPILE_HOSTED_AUTH_ENABLED",
        env_opt("COMET_UNIPILE_HOSTED_AUTH_ENABLED")?.as_deref(),
    )?;
    if !enabled {
        return Ok(None);
    }
    let notify_url = env_opt("COMET_UNIPILE_HOSTED_AUTH_NOTIFY_URL")?;
    let raw = notify_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            anyhow!(
                "COMET_UNIPILE_HOSTED_AUTH_ENABLED=1 requires COMET_UNIPILE_HOSTED_AUTH_NOTIFY_URL"
            )
        })?;
    Ok(Some(validate_hosted_notify_url(raw, policy)?.to_string()))
}

fn env_opt(name: &str) -> Result<Option<String>> {
    match env::var(name) {
        Ok(v) => Ok(Some(v)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(e) => Err(e).with_context(|| format!("Invalid {name}")),
    }
}

fn parse_bool_env(name: &str, raw: Option<&str>) -> Result<bool> {
    match raw {
        Some(v) => match v.trim().to_ascii_lowercase().as_str() {
            "" | "0" | "false" => Ok(false),
            "1" | "true" => Ok(true),
            _ => bail!("{name} must be 0, 1, true or false"),
        },
        None => Ok(false),
    }
}

fn parse_max_skew_env(name: &str, raw: Option<&str>) -> Result<i64> {
    match raw {
        Some(v) if !v.trim().is_empty() => {
            let parsed: i64 = v
                .trim()
                .parse()
                .with_context(|| format!("{name} must be an integer"))?;
            ensure!(
                (1..=MAX_ALLOWED_SKEW_SECS).contains(&parsed),
                "{name} must be between 1 and {MAX_ALLOWED_SKEW_SECS}"
            );
            Ok(parsed)
        }
        _ => Ok(DEFAULT_MAX_SKEW_SECS),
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

type EnvLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

#[derive(Clone)]
struct CallbackState {
    db: PgPool,
    config: AccountCallbacksConfig,
    env_lookup: EnvLookup,
}

pub fn router(db: PgPool, config: AccountCallbacksConfig) -> Router {
    router_with_env_lookup(db, config, Arc::new(|k| env::var(k).ok()))
}

fn router_with_env_lookup(
    db: PgPool,
    config: AccountCallbacksConfig,
    env_lookup: EnvLookup,
) -> Router {
    Router::new()
        .route(ACCOUNT_STATUS_PATH, post(account_status_handler))
        .route(
            HOSTED_AUTH_PATH,
            post(hosted_auth_handler).get(hosted_auth_redirect_handler),
        )
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(CallbackState {
            db,
            config,
            env_lookup,
        })
}

async fn account_status_handler(
    State(state): State<CallbackState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_account_status(
        &state.db,
        &state.config.account_status,
        &headers,
        &body,
        Utc::now(),
    )
    .await
    .into_response()
}

async fn hosted_auth_handler(
    State(state): State<CallbackState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_hosted_auth(
        &state.db,
        &state.config.hosted_auth,
        state.config.dsn_policy,
        &*state.env_lookup,
        &headers,
        &body,
        Utc::now(),
    )
    .await
    .into_response()
}

async fn hosted_auth_redirect_handler(
    State(state): State<CallbackState>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let resp = handle_hosted_auth_redirect(
        &state.db,
        &state.config.hosted_auth,
        state.config.dsn_policy,
        &*state.env_lookup,
        raw_query.as_deref(),
        Utc::now(),
    )
    .await;
    into_redirect_response(resp, prefers_html(&headers))
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CallbackResponse {
    pub status: StatusCode,
    pub body: Value,
}

impl IntoResponse for CallbackResponse {
    fn into_response(self) -> Response {
        (self.status, Json(self.body)).into_response()
    }
}

// ---------------------------------------------------------------------------
// Header authentication (matching src/inbound.rs conventions; no downgrade)
// ---------------------------------------------------------------------------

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

fn prevalidate_signature_syntax(
    header_value: &str,
    now: DateTime<Utc>,
    max_skew_secs: i64,
) -> std::result::Result<i64, &'static str> {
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
    if t_str.is_empty() || t_str.len() > 19 || !t_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err("non-numeric timestamp");
    }
    if v0_hex.len() != 64 || !v0_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalid signature hex");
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
    Ok(ts)
}

/// Strictly pre-validate `unipile-signature: t=<unix_sec>,v0=<hex>` before delegating
/// constant-time HMAC verification to `unipile::verify_unipile_signature`.
fn verify_signature_header(
    secret: &str,
    header_value: &str,
    raw_body: &[u8],
    now: DateTime<Utc>,
    max_skew_secs: i64,
) -> std::result::Result<i64, &'static str> {
    prevalidate_signature_syntax(header_value, now, max_skew_secs)?;
    verify_unipile_signature(secret, header_value, raw_body, now, max_skew_secs)
        .map_err(|_| "signature mismatch")
}

/// Authenticate every configured header mechanism so enabling both HMAC and custom auth never downgrades.
fn authenticate_headers(
    webhook_secret: Option<&str>,
    auth_token: Option<&str>,
    max_skew_secs: i64,
    headers: &HeaderMap,
    raw_body: &[u8],
    now: DateTime<Utc>,
) -> std::result::Result<Option<i64>, &'static str> {
    let mut verified_ts = None;
    if let Some(secret) = webhook_secret {
        let sig = single_header(headers, "unipile-signature")?.ok_or("missing signature")?;
        let ts = verify_signature_header(secret, sig, raw_body, now, max_skew_secs)?;
        verified_ts = Some(ts);
    }
    if let Some(expected_token) = auth_token {
        let supplied = single_header(headers, "unipile-auth")?.ok_or("missing auth header")?;
        verify_custom_auth_header(expected_token, supplied).map_err(|_| "invalid auth header")?;
    }
    Ok(verified_ts)
}

// ---------------------------------------------------------------------------
// Account Status Webhook (`POST /webhooks/unipile/account-status`)
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum ParsedAccountStatus {
    Status {
        provider_event_id: Option<String>,
        provider_account_id: String,
        account_scope_id: Option<String>,
        account_type: Option<String>,
        raw_status: String,
        occurred_at: Option<DateTime<Utc>>,
        product: Option<String>,
        error_reason: Option<String>,
        is_lock_event: bool,
        is_unlock_event: bool,
    },
    Ignored {
        provider_event_id: Option<String>,
        provider_account_id: Option<String>,
        event_label: String,
    },
}

pub(crate) async fn handle_account_status(
    db: &PgPool,
    config: &AccountStatusConfig,
    headers: &HeaderMap,
    raw_body: &[u8],
    now: DateTime<Utc>,
) -> CallbackResponse {
    if !config.is_active() {
        return CallbackResponse {
            status: StatusCode::SERVICE_UNAVAILABLE,
            body: json!({"error": "Unipile account status callbacks are disabled"}),
        };
    }
    if raw_body.len() > MAX_BODY_BYTES {
        return CallbackResponse {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            body: json!({"error": "Payload too large"}),
        };
    }
    let sig_ts = match authenticate_headers(
        config.webhook_secret.as_deref(),
        config.auth_token.as_deref(),
        config.max_skew_secs,
        headers,
        raw_body,
        now,
    ) {
        Ok(ts) => ts,
        Err(_) => {
            return CallbackResponse {
                status: StatusCode::UNAUTHORIZED,
                body: json!({"error": "Account status webhook authentication failed"}),
            };
        }
    };

    let parsed = match parse_account_status_payload(raw_body, headers) {
        Ok(ev) => ev,
        Err(msg) => {
            return CallbackResponse {
                status: StatusCode::BAD_REQUEST,
                body: json!({"error": msg}),
            };
        }
    };

    match process_account_status(db, parsed, raw_body, sig_ts).await {
        Ok(outcome) => CallbackResponse {
            status: StatusCode::OK,
            body: json!({"ok": true, "outcome": outcome}),
        },
        Err(_) => {
            eprintln!("unipile account status callback persistence failed (details withheld)");
            CallbackResponse {
                status: StatusCode::SERVICE_UNAVAILABLE,
                body: json!({"error": "Temporary persistence error"}),
            }
        }
    }
}

fn parse_account_status_payload(
    raw_body: &[u8],
    headers: &HeaderMap,
) -> std::result::Result<ParsedAccountStatus, &'static str> {
    if raw_body.contains(&0) {
        return Err("Invalid NUL byte in payload");
    }
    let raw: Value = serde_json::from_slice(raw_body).map_err(|_| "Malformed JSON payload")?;
    if json_contains_nul(&raw) {
        return Err("Invalid NUL character in payload");
    }
    let Some(root) = raw.as_object() else {
        return Err("Payload must be a JSON object");
    };

    let header_event_id = extract_header_event_id(headers);

    // Shape 1: Official Unipile v1 nested `AccountStatus` envelope.
    // {"AccountStatus": {"account_id": "...", "account_type": "LINKEDIN", "message": "CREDENTIALS"}}
    if let Some(inner) = root
        .get("AccountStatus")
        .or_else(|| root.get("account_status"))
        .and_then(Value::as_object)
    {
        let account_id = non_empty_id(inner.get("account_id"))
            .or_else(|| non_empty_id(root.get("account_id")))
            .ok_or("Missing account_id")?
            .to_owned();
        let raw_status = non_empty_str(inner.get("message"), 64)
            .or_else(|| non_empty_str(inner.get("status"), 64))
            .ok_or("Missing AccountStatus message or status")?
            .to_ascii_uppercase();
        let account_type = non_empty_str(inner.get("account_type"), 64)
            .or_else(|| non_empty_str(inner.get("account_provider"), 64))
            .or_else(|| non_empty_str(inner.get("provider"), 64))
            .or_else(|| non_empty_str(root.get("account_type"), 64))
            .or_else(|| non_empty_str(root.get("account_provider"), 64))
            .map(str::to_owned);
        let event_id = non_empty_str(root.get("id"), 200)
            .or_else(|| non_empty_str(root.get("event_id"), 200))
            .or_else(|| non_empty_str(inner.get("id"), 200))
            .or_else(|| non_empty_str(inner.get("event_id"), 200))
            .map(str::to_owned)
            .or(header_event_id);
        let occurred_at = parse_optional_timestamp(inner.get("timestamp"))?
            .or(parse_optional_timestamp(inner.get("created_at"))?)
            .or(parse_optional_timestamp(root.get("created_at"))?)
            .or(parse_optional_timestamp(root.get("timestamp"))?)
            .or(parse_optional_timestamp(root.get("date"))?);
        let account_scope_id = reconcile_consistent_scopes(&[
            non_empty_id(root.get("account_scope_id")),
            non_empty_id(inner.get("account_scope_id")),
        ])?;

        return Ok(ParsedAccountStatus::Status {
            provider_event_id: event_id,
            provider_account_id: account_id,
            account_scope_id,
            account_type,
            raw_status,
            occurred_at,
            product: None,
            error_reason: None,
            is_lock_event: false,
            is_unlock_event: false,
        });
    }

    // Shape 2: Official Unipile v2 Event Object envelope (`type` + `payload` object).
    if let (Some(event_type), Some(payload)) = (
        non_empty_str(root.get("type"), 100),
        root.get("payload").and_then(Value::as_object),
    ) {
        let event_id = non_empty_str(root.get("id"), 200)
            .or_else(|| non_empty_str(root.get("event_id"), 200))
            .map(str::to_owned)
            .or(header_event_id);
        let root_account_id = non_empty_id(root.get("account_id"));
        let payload_account_id = non_empty_id(payload.get("account_id"));
        let nested_account_id = payload
            .get("account")
            .and_then(|a| non_empty_id(a.get("id")));
        let account_id_opt =
            reconcile_consistent_ids(&[root_account_id, payload_account_id, nested_account_id])?;
        let account_scope_id = reconcile_consistent_scopes(&[
            non_empty_id(root.get("account_scope_id")),
            non_empty_id(payload.get("account_scope_id")),
            payload
                .get("account")
                .and_then(|a| non_empty_id(a.get("account_scope_id"))),
        ])?;

        let root_provider = non_empty_str(root.get("account_provider"), 64)
            .or_else(|| non_empty_str(root.get("account_type"), 64));
        let payload_provider = non_empty_str(payload.get("account_provider"), 64)
            .or_else(|| non_empty_str(payload.get("account_type"), 64));
        let nested_provider = payload.get("account").and_then(|a| {
            non_empty_str(a.get("provider"), 64).or_else(|| non_empty_str(a.get("type"), 64))
        });
        let account_type =
            reconcile_consistent_providers(&[root_provider, payload_provider, nested_provider])?;

        let product = non_empty_str(payload.get("product"), 64).map(|p| p.to_ascii_lowercase());
        let error_reason = non_empty_str(payload.get("reason"), 64).and_then(sanitize_reason_token);
        let account_is_locked = payload
            .get("account")
            .and_then(|a| a.get("is_locked"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let lower_type = event_type.to_ascii_lowercase();
        let mut is_lock_event = false;
        let mut is_unlock_event = false;
        let mapped_status = match lower_type.as_str() {
            "account.status.running" | "account.status.ok" => Some("OK".to_owned()),
            "account.status.reconnected" | "account.reconnect" => {
                if account_is_locked {
                    is_lock_event = true;
                    Some("LOCKED".to_owned())
                } else {
                    let st = payload
                        .get("account")
                        .and_then(|a| non_empty_str(a.get("status"), 64))
                        .map(|s| s.to_ascii_uppercase());
                    match st.as_deref() {
                        Some("DISCONNECTED" | "PARTIAL") => Some("CREDENTIALS".to_owned()),
                        Some("ERRORED" | "DEGRADED") => Some("STOPPED".to_owned()),
                        Some("DELETED") => Some("DELETED".to_owned()),
                        _ => Some("RECONNECTED".to_owned()),
                    }
                }
            }
            "account.status.connecting" => Some("CONNECTING".to_owned()),
            "account.status.disconnected" | "account.status.credentials" => {
                let reason = non_empty_str(payload.get("status"), 64)
                    .or_else(|| non_empty_str(payload.get("reason"), 64))
                    .map(|s| s.to_ascii_uppercase());
                if matches!(
                    reason.as_deref(),
                    Some("RESTRICTED" | "LOCKED" | "SUSPENDED")
                ) {
                    reason
                } else {
                    Some("CREDENTIALS".to_owned())
                }
            }
            // Per V2 status-lifecycle docs, `partial` means at least one product requires
            // authentication and the user should reconnect the account.
            "account.status.partial" => Some("CREDENTIALS".to_owned()),
            "account.locked" => {
                is_lock_event = true;
                Some("LOCKED".to_owned())
            }
            "account.unlocked" => {
                is_unlock_event = true;
                Some("UNLOCKED".to_owned())
            }
            "account.status.restricted" | "account.status.locked" | "account.status.suspended" => {
                Some("RESTRICTED".to_owned())
            }
            "account.status.errored" | "account.status.stopped" | "account.status.degraded" => {
                Some("STOPPED".to_owned())
            }
            "account.remove" | "account.deleted" | "account.status.deleted" => {
                Some("DELETED".to_owned())
            }
            "account.add" => {
                if account_is_locked {
                    is_lock_event = true;
                    Some("LOCKED".to_owned())
                } else {
                    let st = payload
                        .get("account")
                        .and_then(|a| non_empty_str(a.get("status"), 64))
                        .or_else(|| non_empty_str(payload.get("status"), 64))
                        .map(|s| s.to_ascii_uppercase());
                    match st.as_deref() {
                        // Official v2 `account.add` accounts are immediately operational.
                        Some("RUNNING" | "OK") | None => Some("OK".to_owned()),
                        Some("CONNECTING") => Some("CONNECTING".to_owned()),
                        Some("DISCONNECTED" | "PARTIAL") => Some("CREDENTIALS".to_owned()),
                        Some("ERRORED" | "DEGRADED") => Some("STOPPED".to_owned()),
                        Some(other) => Some(other.to_owned()),
                    }
                }
            }
            "account.status" | "account_status" | "accountstatus" => {
                let st = non_empty_str(payload.get("message"), 64)
                    .or_else(|| non_empty_str(payload.get("status"), 64))
                    .ok_or("Missing status in account.status payload")?;
                Some(st.to_ascii_uppercase())
            }
            _ => None,
        };

        let Some(raw_status) = mapped_status else {
            return Ok(ParsedAccountStatus::Ignored {
                provider_event_id: event_id,
                provider_account_id: account_id_opt,
                event_label: lower_type,
            });
        };

        let account_id = account_id_opt.ok_or("Missing account_id")?;
        let occurred_at = parse_optional_timestamp(payload.get("timestamp"))?
            .or(parse_optional_timestamp(root.get("created_at"))?)
            .or(parse_optional_timestamp(root.get("timestamp"))?);

        return Ok(ParsedAccountStatus::Status {
            provider_event_id: event_id,
            provider_account_id: account_id,
            account_scope_id,
            account_type,
            raw_status,
            occurred_at,
            product,
            error_reason,
            is_lock_event,
            is_unlock_event,
        });
    }

    // Shape 3: Flat v1 payload. Non-account events (`message_received`, `mail_received`, etc.)
    // are safely ignored rather than mistaking message text in `"message"` for account status.
    if let Some(ev) = non_empty_str(root.get("event"), 100) {
        let lower_ev = ev.to_ascii_lowercase();
        let event_id = non_empty_str(root.get("event_id"), 200)
            .or_else(|| non_empty_str(root.get("id"), 200))
            .map(str::to_owned)
            .or(header_event_id);
        let account_id_opt = non_empty_id(root.get("account_id")).map(str::to_owned);
        if !matches!(
            lower_ev.as_str(),
            "account_status" | "accountstatus" | "account.status"
        ) {
            return Ok(ParsedAccountStatus::Ignored {
                provider_event_id: event_id,
                provider_account_id: account_id_opt,
                event_label: lower_ev,
            });
        }
        let account_id = account_id_opt.ok_or("Missing account_id")?;
        let raw_status = non_empty_str(root.get("status"), 64)
            .or_else(|| non_empty_str(root.get("message"), 64))
            .ok_or("Missing status")?
            .to_ascii_uppercase();
        let account_type = non_empty_str(root.get("account_type"), 64)
            .or_else(|| non_empty_str(root.get("account_provider"), 64))
            .map(str::to_owned);
        let occurred_at = parse_optional_timestamp(root.get("timestamp"))?
            .or(parse_optional_timestamp(root.get("created_at"))?)
            .or(parse_optional_timestamp(root.get("date"))?);
        return Ok(ParsedAccountStatus::Status {
            provider_event_id: event_id,
            provider_account_id: account_id,
            account_scope_id: non_empty_id(root.get("account_scope_id")).map(str::to_owned),
            account_type,
            raw_status,
            occurred_at,
            product: None,
            error_reason: None,
            is_lock_event: false,
            is_unlock_event: false,
        });
    }

    // Shape 4: Flat `AccountStatusWebhook` struct ({account_id, status, account_type?}).
    let account_id = non_empty_id(root.get("account_id"))
        .ok_or("Missing account_id")?
        .to_owned();
    let raw_status = non_empty_str(root.get("status"), 64)
        .ok_or("Missing status")?
        .to_ascii_uppercase();
    let account_type = non_empty_str(root.get("account_type"), 64)
        .or_else(|| non_empty_str(root.get("account_provider"), 64))
        .map(str::to_owned);
    let event_id = non_empty_str(root.get("id"), 200)
        .or_else(|| non_empty_str(root.get("event_id"), 200))
        .map(str::to_owned)
        .or(header_event_id);
    let occurred_at = parse_optional_timestamp(root.get("timestamp"))?
        .or(parse_optional_timestamp(root.get("created_at"))?)
        .or(parse_optional_timestamp(root.get("date"))?);

    Ok(ParsedAccountStatus::Status {
        provider_event_id: event_id,
        provider_account_id: account_id,
        account_scope_id: non_empty_id(root.get("account_scope_id")).map(str::to_owned),
        account_type,
        raw_status,
        occurred_at,
        product: None,
        error_reason: None,
        is_lock_event: false,
        is_unlock_event: false,
    })
}

async fn process_account_status(
    db: &PgPool,
    parsed: ParsedAccountStatus,
    raw_body: &[u8],
    sig_ts: Option<i64>,
) -> Result<&'static str> {
    let body_hash = hex::encode(Sha256::digest(raw_body));
    let body_hash16 = &body_hash[..16];

    match parsed {
        ParsedAccountStatus::Ignored {
            provider_event_id,
            provider_account_id,
            event_label,
        } => {
            let dedup_key = if let Some(eid) = provider_event_id.as_deref() {
                bounded_dedup_key("event", eid)
            } else if let Some(ts) = sig_ts {
                format!("ignored:sig:{ts}:{body_hash16}")
            } else {
                format!("ignored:hash:{body_hash}")
            };
            let inserted = sqlx::query(
                r#"INSERT INTO unipile_account_callbacks(
                    callback_kind, dedup_key, provider_event_id, provider_account_id,
                    provider_status, outcome
                ) VALUES('account_status', $1, $2, $3, $4, 'ignored')
                ON CONFLICT (callback_kind, dedup_key) DO NOTHING"#,
            )
            .bind(&dedup_key)
            .bind(&provider_event_id)
            .bind(&provider_account_id)
            .bind(&event_label)
            .execute(db)
            .await?
            .rows_affected();
            Ok(if inserted == 0 {
                "duplicate"
            } else {
                "ignored"
            })
        }
        ParsedAccountStatus::Status {
            provider_event_id,
            provider_account_id,
            account_scope_id,
            account_type,
            raw_status,
            occurred_at,
            product,
            error_reason,
            is_lock_event,
            is_unlock_event,
        } => {
            let incoming = if is_unlock_event {
                AccountStatus::Ok
            } else {
                AccountStatus::from_unipile_status(&raw_status)
            };
            let persisted_raw_status = if is_unlock_event {
                "OK"
            } else {
                raw_status.as_str()
            };
            let explicit_dedup_key = if let Some(eid) = provider_event_id.as_deref() {
                Some(bounded_dedup_key("event", eid))
            } else if let Some(ts) = occurred_at {
                Some(bounded_dedup_key(
                    "ts",
                    &format!(
                        "{provider_account_id}:{raw_status}:{}:{body_hash16}",
                        ts.timestamp_millis()
                    ),
                ))
            } else {
                sig_ts.map(|t| {
                    bounded_dedup_key(
                        "sig",
                        &format!("{t}:{provider_account_id}:{raw_status}:{body_hash16}"),
                    )
                })
            };

            let target: Option<(Uuid, Uuid)> = sqlx::query_as(
                "SELECT workspace_id, id FROM unipile_accounts WHERE provider_account_id=$1",
            )
            .bind(&provider_account_id)
            .fetch_optional(db)
            .await?;

            // Unmatched account_id: touch zero workspaces, never auto-bind an account.
            let Some((workspace_id, unipile_account_id)) = target else {
                let dedup_key = explicit_dedup_key.unwrap_or_else(|| {
                    bounded_dedup_key(
                        "unmatched",
                        &format!("{provider_account_id}:{raw_status}:{body_hash16}"),
                    )
                });
                let inserted = sqlx::query(
                    r#"INSERT INTO unipile_account_callbacks(
                        callback_kind, dedup_key, provider_event_id, provider_account_id,
                        provider_status, normalized_status, outcome, occurred_at
                    ) VALUES('account_status', $1, $2, $3, $4, $5, 'unmatched', $6)
                    ON CONFLICT (callback_kind, dedup_key) DO NOTHING"#,
                )
                .bind(&dedup_key)
                .bind(&provider_event_id)
                .bind(&provider_account_id)
                .bind(&raw_status)
                .bind(incoming.as_str())
                .bind(occurred_at)
                .execute(db)
                .await?
                .rows_affected();
                return Ok(if inserted == 0 {
                    "duplicate"
                } else {
                    "unmatched"
                });
            };

            let mut tx = db.begin().await?;
            let tx_res: Result<&'static str> = async {
                workspace_lock(&mut tx, workspace_id).await?;

                // Atomic duplicate check for explicit event IDs / timestamped / signed deliveries.
                if let Some(ref key) = explicit_dedup_key {
                    let seen: bool = sqlx::query_scalar(
                        "SELECT EXISTS(SELECT 1 FROM unipile_account_callbacks WHERE callback_kind='account_status' AND dedup_key=$1)",
                    )
                    .bind(key)
                    .fetch_one(&mut *tx)
                    .await?;
                    if seen {
                        return Ok("duplicate");
                    }
                }

                // Re-read inside the workspace lock to prevent TOCTOU races against disconnect/reconnect.
                let Some(current) = sqlx::query_as::<_, UnipileAccountRecord>(
                    "SELECT * FROM unipile_accounts WHERE workspace_id=$1 AND id=$2",
                )
                .bind(workspace_id)
                .bind(unipile_account_id)
                .fetch_optional(&mut *tx)
                .await?
                else {
                    return Ok("unmatched");
                };

                let sender_channel: String = sqlx::query_scalar(
                    "SELECT channel FROM sender_accounts WHERE workspace_id=$1 AND id=$2",
                )
                .bind(workspace_id)
                .bind(current.sender_id)
                .fetch_one(&mut *tx)
                .await?;

                // Reject V2 scope mismatch so cross-scope notifications cannot mutate a bound account.
                let expected_scope = current
                    .capabilities
                    .get("account_scope_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let (Some(expected), Some(reported)) =
                    (expected_scope, account_scope_id.as_deref())
                    && expected != reported
                {
                    let dedup_key = explicit_dedup_key.unwrap_or_else(|| {
                        bounded_dedup_key(
                            "scope_mismatch",
                            &format!(
                                "{provider_account_id}:{}:{raw_status}:{body_hash16}",
                                current.updated_at.timestamp_micros()
                            ),
                        )
                    });
                    let inserted = sqlx::query(
                        r#"INSERT INTO unipile_account_callbacks(
                            callback_kind, dedup_key, provider_event_id, provider_account_id,
                            workspace_id, sender_id, unipile_account_id,
                            provider_status, normalized_status, outcome, occurred_at
                        ) VALUES('account_status', $1, $2, $3, $4, $5, $6, $7, $8, 'ignored', $9)
                        ON CONFLICT (callback_kind, dedup_key) DO NOTHING"#,
                    )
                    .bind(&dedup_key)
                    .bind(&provider_event_id)
                    .bind(&provider_account_id)
                    .bind(workspace_id)
                    .bind(current.sender_id)
                    .bind(current.id)
                    .bind(&raw_status)
                    .bind(incoming.as_str())
                    .bind(occurred_at)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
                    if inserted > 0
                        && let Some(actor_id) = workspace_owner_id(&mut tx, workspace_id).await?
                    {
                        emit_event(
                            &mut tx,
                            workspace_id,
                            actor_id,
                            "unipile.account_status_mismatch",
                            None,
                            json!({
                                "id": current.id,
                                "sender_id": current.sender_id,
                                "provider_account_id": current.provider_account_id,
                                "reason": "account_scope_mismatch",
                                "expected_account_scope_id": expected,
                                "reported_account_scope_id": reported,
                                "provider_status": raw_status,
                            }),
                        )
                        .await?;
                    }
                    return Ok(if inserted == 0 {
                        "duplicate"
                    } else {
                        "ignored"
                    });
                }

                // Reject channel mismatch to prevent cross-channel account corruption.
                if let Some(ref reported_type) = account_type
                    && !account_type_matches_channel(&sender_channel, reported_type)
                {
                    let dedup_key = explicit_dedup_key.unwrap_or_else(|| {
                        bounded_dedup_key(
                            "mismatch",
                            &format!(
                                "{provider_account_id}:{}:{raw_status}:{body_hash16}",
                                current.updated_at.timestamp_micros()
                            ),
                        )
                    });
                    let inserted = sqlx::query(
                        r#"INSERT INTO unipile_account_callbacks(
                            callback_kind, dedup_key, provider_event_id, provider_account_id,
                            workspace_id, sender_id, unipile_account_id,
                            provider_status, normalized_status, outcome, occurred_at
                        ) VALUES('account_status', $1, $2, $3, $4, $5, $6, $7, $8, 'mismatched_channel', $9)
                        ON CONFLICT (callback_kind, dedup_key) DO NOTHING"#,
                    )
                    .bind(&dedup_key)
                    .bind(&provider_event_id)
                    .bind(&provider_account_id)
                    .bind(workspace_id)
                    .bind(current.sender_id)
                    .bind(current.id)
                    .bind(&raw_status)
                    .bind(incoming.as_str())
                    .bind(occurred_at)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
                    if inserted > 0
                        && let Some(actor_id) = workspace_owner_id(&mut tx, workspace_id).await?
                    {
                        emit_event(
                            &mut tx,
                            workspace_id,
                            actor_id,
                            "unipile.account_status_mismatch",
                            None,
                            json!({
                                "id": current.id,
                                "sender_id": current.sender_id,
                                "provider_account_id": current.provider_account_id,
                                "expected_channel": sender_channel,
                                "reported_account_type": reported_type,
                                "provider_status": raw_status,
                            }),
                        )
                        .await?;
                    }
                    return Ok(if inserted == 0 {
                        "duplicate"
                    } else {
                        "ignored"
                    });
                }

                // Multi-product v2 safety: an unrelated product (e.g. `calendar` on an `email`
                // sender) returning to `running` must never promote the sender's channel to `ok`.
                if let Some(ref prod) = product
                    && incoming == AccountStatus::Ok
                    && !is_unlock_event
                    && !product_matches_channel(&sender_channel, prod)
                {
                    let dedup_key = explicit_dedup_key.unwrap_or_else(|| {
                        bounded_dedup_key(
                            "product_ignored",
                            &format!(
                                "{provider_account_id}:{}:{prod}:{raw_status}:{body_hash16}",
                                current.updated_at.timestamp_micros()
                            ),
                        )
                    });
                    let inserted = sqlx::query(
                        r#"INSERT INTO unipile_account_callbacks(
                            callback_kind, dedup_key, provider_event_id, provider_account_id,
                            workspace_id, sender_id, unipile_account_id,
                            provider_status, normalized_status, outcome, occurred_at
                        ) VALUES('account_status', $1, $2, $3, $4, $5, $6, $7, $8, 'ignored', $9)
                        ON CONFLICT (callback_kind, dedup_key) DO NOTHING"#,
                    )
                    .bind(&dedup_key)
                    .bind(&provider_event_id)
                    .bind(&provider_account_id)
                    .bind(workspace_id)
                    .bind(current.sender_id)
                    .bind(current.id)
                    .bind(&raw_status)
                    .bind(incoming.as_str())
                    .bind(occurred_at)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
                    return Ok(if inserted == 0 {
                        "duplicate"
                    } else {
                        "ignored"
                    });
                }

                // Guard against stale or out-of-order notifications and explicit owner disconnects.
                let mut is_stale = false;
                if (current.disconnected_at.is_some() && incoming != AccountStatus::Deleted) || current.blocks_identity_promotion(incoming) {
                    // Explicitly disconnected account can never be re-enabled by an account-status webhook.
                    is_stale = true;
                } else if current.status == "ok" && raw_status == "CREATION_SUCCESS" {
                    // Delayed initial creation event must not regress a healthy account to connecting.
                    is_stale = true;
                } else if let Some(ev_ts) = occurred_at {
                    let latest_applied: Option<DateTime<Utc>> = sqlx::query_scalar(
                        r#"SELECT MAX(occurred_at)
                        FROM unipile_account_callbacks
                        WHERE callback_kind='account_status'
                          AND provider_account_id=$1
                          AND outcome='processed'
                          AND occurred_at IS NOT NULL"#,
                    )
                    .bind(&provider_account_id)
                    .fetch_one(&mut *tx)
                    .await?;
                    if latest_applied.is_some_and(|latest| ev_ts < latest)
                        || (incoming != AccountStatus::Deleted
                            && current.reconnected_at.is_some_and(|reconn| ev_ts < reconn))
                    {
                        is_stale = true;
                    }
                }

                if is_stale {
                    let dedup_key = explicit_dedup_key.unwrap_or_else(|| {
                        bounded_dedup_key(
                            "stale",
                            &format!(
                                "{provider_account_id}:{}:{raw_status}:{body_hash16}",
                                current.updated_at.timestamp_micros()
                            ),
                        )
                    });
                    let inserted = sqlx::query(
                        r#"INSERT INTO unipile_account_callbacks(
                            callback_kind, dedup_key, provider_event_id, provider_account_id,
                            workspace_id, sender_id, unipile_account_id,
                            provider_status, normalized_status, outcome, occurred_at
                        ) VALUES('account_status', $1, $2, $3, $4, $5, $6, $7, $8, 'stale', $9)
                        ON CONFLICT (callback_kind, dedup_key) DO NOTHING"#,
                    )
                    .bind(&dedup_key)
                    .bind(&provider_event_id)
                    .bind(&provider_account_id)
                    .bind(workspace_id)
                    .bind(current.sender_id)
                    .bind(current.id)
                    .bind(&raw_status)
                    .bind(incoming.as_str())
                    .bind(occurred_at)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
                    return Ok(if inserted == 0 {
                        "duplicate"
                    } else {
                        "ignored"
                    });
                }

                // Per Unipile v2 status-lifecycle docs, `account.unlocked` restores API access
                // independently of connection health. Only clear a prior `LOCKED` restriction;
                // never promote a `credentials_required`/`stopped`/`disconnected`/`deleted` account.
                if is_unlock_event
                    && !(current.status == "restricted" && current.provider_status == "LOCKED")
                {
                    let dedup_key = explicit_dedup_key.unwrap_or_else(|| {
                        bounded_dedup_key(
                            "unlock_ignored",
                            &format!(
                                "{provider_account_id}:{}:{raw_status}:{body_hash16}",
                                current.updated_at.timestamp_micros()
                            ),
                        )
                    });
                    let inserted = sqlx::query(
                        r#"INSERT INTO unipile_account_callbacks(
                            callback_kind, dedup_key, provider_event_id, provider_account_id,
                            workspace_id, sender_id, unipile_account_id,
                            provider_status, normalized_status, outcome, occurred_at
                        ) VALUES('account_status', $1, $2, $3, $4, $5, $6, $7, $8, 'ignored', $9)
                        ON CONFLICT (callback_kind, dedup_key) DO NOTHING"#,
                    )
                    .bind(&dedup_key)
                    .bind(&provider_event_id)
                    .bind(&provider_account_id)
                    .bind(workspace_id)
                    .bind(current.sender_id)
                    .bind(current.id)
                    .bind(&raw_status)
                    .bind(incoming.as_str())
                    .bind(occurred_at)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
                    return Ok(if inserted == 0 {
                        "duplicate"
                    } else {
                        "ignored"
                    });
                }

                // Already in the exact same state: deduplicate retries without emitting duplicate events.
                let state_unchanged = current.status == incoming.as_str()
                    && (current.provider_status == persisted_raw_status
                        || incoming == AccountStatus::Deleted);
                if state_unchanged {
                    if let Some(ref key) = explicit_dedup_key {
                        let outcome = if provider_event_id.is_some() && occurred_at.is_some() {
                            "processed"
                        } else {
                            "ignored"
                        };
                        let inserted = sqlx::query(
                            r#"INSERT INTO unipile_account_callbacks(
                                callback_kind, dedup_key, provider_event_id, provider_account_id,
                                workspace_id, sender_id, unipile_account_id,
                                provider_status, normalized_status, outcome, occurred_at
                            ) VALUES('account_status', $1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
                            ON CONFLICT (callback_kind, dedup_key) DO NOTHING"#,
                        )
                        .bind(key)
                        .bind(&provider_event_id)
                        .bind(&provider_account_id)
                        .bind(workspace_id)
                        .bind(current.sender_id)
                        .bind(current.id)
                        .bind(&raw_status)
                        .bind(incoming.as_str())
                        .bind(outcome)
                        .bind(occurred_at)
                        .execute(&mut *tx)
                        .await?
                        .rows_affected();
                        return Ok(if inserted == 0 || outcome == "ignored" {
                            "duplicate"
                        } else {
                            "processed"
                        });
                    }
                    return Ok("duplicate");
                }

                let dedup_key = explicit_dedup_key.unwrap_or_else(|| {
                    bounded_dedup_key(
                        "state",
                        &format!(
                            "{provider_account_id}:{}:{raw_status}:{body_hash16}",
                            current.updated_at.timestamp_micros()
                        ),
                    )
                });
                let inserted = sqlx::query(
                    r#"INSERT INTO unipile_account_callbacks(
                        callback_kind, dedup_key, provider_event_id, provider_account_id,
                        workspace_id, sender_id, unipile_account_id,
                        provider_status, normalized_status, outcome, occurred_at
                    ) VALUES('account_status', $1, $2, $3, $4, $5, $6, $7, $8, 'processed', $9)
                    ON CONFLICT (callback_kind, dedup_key) DO NOTHING"#,
                )
                .bind(&dedup_key)
                .bind(&provider_event_id)
                .bind(&provider_account_id)
                .bind(workspace_id)
                .bind(current.sender_id)
                .bind(current.id)
                .bind(&raw_status)
                .bind(incoming.as_str())
                .bind(occurred_at)
                .execute(&mut *tx)
                .await?
                .rows_affected();
                if inserted == 0 {
                    return Ok("duplicate");
                }

                let mark_deleted = incoming == AccountStatus::Deleted;
                let is_reconnect = persisted_raw_status == "RECONNECTED";
                let (next_error_code, next_error_detail) = if is_lock_event {
                    (
                        Some("account_locked".to_owned()),
                        Some("Unipile API access locked".to_owned()),
                    )
                } else if incoming == AccountStatus::Stopped
                    && let Some(ref reason) = error_reason
                {
                    (
                        Some(format!("provider_error:{reason}")),
                        Some(format!("Unipile service interruption ({reason})")),
                    )
                } else {
                    (None, None)
                };
                let updated = sqlx::query_as::<_, UnipileAccountRecord>(
                    r#"UPDATE unipile_accounts
                    SET status=$3, provider_status=$4,
                        disconnected_at=CASE WHEN $5 THEN coalesce(disconnected_at, now()) ELSE disconnected_at END,
                        reconnected_at=CASE WHEN $6 THEN now() ELSE reconnected_at END,
                        last_synced_at=now(),
                        last_error_code=CASE WHEN $3='ok' THEN NULL ELSE coalesce($7, last_error_code) END,
                        last_error_detail=CASE WHEN $3='ok' THEN NULL ELSE coalesce($8, last_error_detail) END,
                        updated_at=now()
                    WHERE workspace_id=$1 AND id=$2 AND ($5 OR disconnected_at IS NULL)
                    RETURNING *"#,
                )
                .bind(workspace_id)
                .bind(current.id)
                .bind(incoming.as_str())
                .bind(persisted_raw_status)
                .bind(mark_deleted)
                .bind(is_reconnect)
                .bind(&next_error_code)
                .bind(&next_error_detail)
                .fetch_one(&mut *tx)
                .await?;

                if mark_deleted {
                    sqlx::query(
                        "UPDATE unipile_connect_sessions SET cancelled_at=now() WHERE workspace_id=$1 AND sender_id=$2 AND flow_type='reconnect' AND target_provider_account_id=$3 AND completed_at IS NULL AND cancelled_at IS NULL",
                    )
                    .bind(workspace_id)
                    .bind(current.sender_id)
                    .bind(&current.provider_account_id)
                    .execute(&mut *tx)
                    .await?;
                }

                if let Some(actor_id) = workspace_owner_id(&mut tx, workspace_id).await? {
                    if mark_deleted {
                        invalidate_sender_plans(
                            &mut tx,
                            workspace_id,
                            actor_id,
                            current.sender_id,
                            "sender account deleted at Unipile",
                        )
                        .await?;
                    }
                    let mut detail = json!({
                        "id": updated.id,
                        "sender_id": updated.sender_id,
                        "provider_account_id": updated.provider_account_id,
                        "status": updated.status,
                        "provider_status": updated.provider_status,
                    });
                    if let Some(obj) = detail.as_object_mut() {
                        if let Some(ref p) = product {
                            obj.insert("product".into(), json!(p));
                        }
                        if let Some(ref r) = error_reason {
                            obj.insert("reason".into(), json!(r));
                        }
                        if is_unlock_event {
                            obj.insert("unlocked".into(), json!(true));
                        }
                    }
                    emit_event(
                        &mut tx,
                        workspace_id,
                        actor_id,
                        "unipile.account_status_changed",
                        None,
                        detail,
                    )
                    .await?;
                }

                Ok("processed")
            }
            .await;

            match tx_res {
                Ok(outcome) => {
                    tx.commit().await?;
                    Ok(outcome)
                }
                Err(err) => {
                    let _ = tx.rollback().await;
                    Err(err)
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Hosted Auth Notify Callback (`POST /webhooks/unipile/hosted-auth`)
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum ParsedHostedAuth {
    Success {
        raw_status: String,
        provider_account_id: String,
        account_scope_id: Option<String>,
        state_token: String,
        provider_event_id: Option<String>,
        is_v1_flat: bool,
        expected_flow_type: Option<&'static str>,
        reported_provider: Option<String>,
        account_blocked: bool,
    },
    Failure {
        raw_status: String,
        provider_account_id: Option<String>,
        state_token: String,
        provider_event_id: Option<String>,
    },
}

#[derive(sqlx::FromRow)]
struct ConnectSessionRow {
    workspace_id: Uuid,
    id: Uuid,
    sender_id: Uuid,
    actor_id: Uuid,
    flow_type: String,
    target_provider_account_id: Option<String>,
    expires_at: DateTime<Utc>,
    completed_at: Option<DateTime<Utc>>,
    cancelled_at: Option<DateTime<Utc>>,
    provider_account_id: Option<String>,
}

enum ClientResolution {
    Ready {
        client: Box<UnipileClient>,
        self_service: bool,
    },
    NotAuthorized,
    NotConfigured,
}

async fn resolve_session_client<F>(
    db: &PgPool,
    workspace_id: Uuid,
    sender_id: Uuid,
    allowlist: Option<&WorkspaceCredentialAllowlist>,
    self_service: Option<&SelfServiceUnipileConfig>,
    dsn_policy: DsnPolicy,
    env_lookup: &F,
) -> Result<ClientResolution, sqlx::Error>
where
    F: Fn(&str) -> Option<String>,
{
    let sender: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT channel, credential_ref FROM sender_accounts WHERE workspace_id=$1 AND id=$2 AND provider='unipile'",
    )
    .bind(workspace_id)
    .bind(sender_id)
    .fetch_optional(db)
    .await?;

    let Some((channel, Some(ref raw_ref))) = sender else {
        return Ok(ClientResolution::NotAuthorized);
    };
    if is_self_service_credential_ref(Some(raw_ref)) {
        if channel != "email" {
            return Ok(ClientResolution::NotAuthorized);
        }
        let Some(ss_cfg) = self_service else {
            return Ok(ClientResolution::NotAuthorized);
        };
        if ss_cfg.unipile_config().policy() != dsn_policy {
            return Ok(ClientResolution::NotConfigured);
        }
        return match UnipileClient::new(ss_cfg.unipile_config().clone()) {
            Ok(client) => Ok(ClientResolution::Ready {
                client: Box::new(client),
                self_service: true,
            }),
            Err(_) => Ok(ClientResolution::NotConfigured),
        };
    }
    let Some(allowlist) = allowlist else {
        return Ok(ClientResolution::NotAuthorized);
    };
    if allowlist.authorize(workspace_id, raw_ref).is_err() {
        return Ok(ClientResolution::NotAuthorized);
    }
    match resolve_sender_client_with_lookup(
        db,
        workspace_id,
        sender_id,
        allowlist,
        dsn_policy,
        env_lookup,
    )
    .await
    {
        Ok(client) => Ok(ClientResolution::Ready {
            client: Box::new(client),
            self_service: false,
        }),
        Err(_) => Ok(ClientResolution::NotConfigured),
    }
}

pub(crate) async fn handle_hosted_auth<F>(
    db: &PgPool,
    config: &HostedAuthConfig,
    dsn_policy: DsnPolicy,
    env_lookup: F,
    headers: &HeaderMap,
    raw_body: &[u8],
    now: DateTime<Utc>,
) -> CallbackResponse
where
    F: Fn(&str) -> Option<String>,
{
    if !config.is_post_active() {
        return CallbackResponse {
            status: StatusCode::SERVICE_UNAVAILABLE,
            body: json!({"error": "Unipile hosted auth callbacks are disabled"}),
        };
    }
    if raw_body.len() > MAX_BODY_BYTES {
        return CallbackResponse {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            body: json!({"error": "Payload too large"}),
        };
    }

    // 1. Enforce route-level webhook auth before touching JSON or PostgreSQL.
    if authenticate_headers(
        config.webhook_secret.as_deref(),
        config.auth_token.as_deref(),
        config.max_skew_secs,
        headers,
        raw_body,
        now,
    )
    .is_err()
    {
        return CallbackResponse {
            status: StatusCode::UNAUTHORIZED,
            body: json!({"error": "Hosted auth callback authentication failed"}),
        };
    }

    // When per-alias HMAC signature mode is active, fail closed on missing/malformed
    // `unipile-signature` before parsing JSON or querying PostgreSQL.
    let alias_sig_header = if config.verify_alias_signature {
        let Ok(Some(sig)) = single_header(headers, "unipile-signature") else {
            return CallbackResponse {
                status: StatusCode::UNAUTHORIZED,
                body: json!({"error": "Hosted auth callback authentication failed"}),
            };
        };
        if prevalidate_signature_syntax(sig, now, config.max_skew_secs).is_err() {
            return CallbackResponse {
                status: StatusCode::UNAUTHORIZED,
                body: json!({"error": "Hosted auth callback authentication failed"}),
            };
        }
        Some(sig)
    } else {
        None
    };

    let parsed = match parse_hosted_auth_payload(raw_body, headers) {
        Ok(p) => p,
        Err(msg) => {
            return CallbackResponse {
                status: StatusCode::BAD_REQUEST,
                body: json!({"error": msg}),
            };
        }
    };

    let state_token = match &parsed {
        ParsedHostedAuth::Success { state_token, .. }
        | ParsedHostedAuth::Failure { state_token, .. } => state_token.as_str(),
    };
    if state_token.len() < MIN_STATE_TOKEN_LEN
        || state_token.len() > MAX_STATE_TOKEN_LEN
        || state_token.bytes().any(|b| b <= 0x20 || b == 0x7f)
    {
        return CallbackResponse {
            status: StatusCode::UNAUTHORIZED,
            body: json!({"error": "Hosted auth callback authentication failed"}),
        };
    }

    let state_hash = Sha256::digest(state_token.as_bytes()).to_vec();
    let session = match sqlx::query_as::<_, ConnectSessionRow>(
        r#"SELECT workspace_id, id, sender_id, actor_id, flow_type,
                  target_provider_account_id, expires_at, completed_at,
                  cancelled_at, provider_account_id
           FROM unipile_connect_sessions
           WHERE state_hash=$1"#,
    )
    .bind(&state_hash)
    .fetch_optional(db)
    .await
    {
        Ok(Some(s)) => s,
        Ok(None) => {
            return CallbackResponse {
                status: StatusCode::UNAUTHORIZED,
                body: json!({"error": "Hosted auth callback authentication failed"}),
            };
        }
        Err(_) => {
            eprintln!("unipile hosted auth session lookup failed (details withheld)");
            return CallbackResponse {
                status: StatusCode::SERVICE_UNAVAILABLE,
                body: json!({"error": "Temporary callback processing error"}),
            };
        }
    };

    // Resolve either the dedicated self-service V2 client or the workspace-allowlisted client.
    let client_resolution = match resolve_session_client(
        db,
        session.workspace_id,
        session.sender_id,
        config.allowlist.as_ref(),
        config.self_service.as_ref(),
        dsn_policy,
        &env_lookup,
    )
    .await
    {
        Ok(res) => res,
        Err(_) => {
            return CallbackResponse {
                status: StatusCode::SERVICE_UNAVAILABLE,
                body: json!({"error": "Temporary callback processing error"}),
            };
        }
    };

    // When per-alias signature mode is enabled, verify `<ALIAS>_WEBHOOK_SECRET` BEFORE revealing
    // duplicate/conflict state or making any provider API call (zero state-token oracle leakage).
    // Self-service senders never accept per-alias signature mode.
    if let Some(sig_hdr) = alias_sig_header {
        let ClientResolution::Ready {
            ref client,
            self_service: false,
        } = client_resolution
        else {
            return CallbackResponse {
                status: StatusCode::UNAUTHORIZED,
                body: json!({"error": "Hosted auth callback authentication failed"}),
            };
        };
        let Some(alias_secret) = client.config().webhook_secret() else {
            return CallbackResponse {
                status: StatusCode::UNAUTHORIZED,
                body: json!({"error": "Hosted auth callback authentication failed"}),
            };
        };
        if alias_secret.len() < MIN_SECRET_LEN
            || verify_signature_header(alias_secret, sig_hdr, raw_body, now, config.max_skew_secs)
                .is_err()
        {
            return CallbackResponse {
                status: StatusCode::UNAUTHORIZED,
                body: json!({"error": "Hosted auth callback authentication failed"}),
            };
        }
    }

    match parsed {
        ParsedHostedAuth::Failure {
            raw_status,
            provider_account_id,
            provider_event_id,
            ..
        } => {
            process_hosted_auth_failure(
                db,
                session,
                &raw_status,
                provider_account_id.as_deref(),
                provider_event_id.as_deref(),
                now,
            )
            .await
        }
        ParsedHostedAuth::Success {
            raw_status,
            provider_account_id,
            account_scope_id,
            state_token,
            provider_event_id,
            is_v1_flat,
            expected_flow_type,
            reported_provider,
            account_blocked,
        } => {
            process_hosted_auth_success(
                db,
                session,
                client_resolution,
                &raw_status,
                &provider_account_id,
                account_scope_id.as_deref(),
                &state_token,
                provider_event_id.as_deref(),
                is_v1_flat,
                expected_flow_type,
                reported_provider.as_deref(),
                account_blocked,
                alias_sig_header,
                raw_body,
                now,
                config.max_skew_secs,
            )
            .await
        }
    }
}

fn parse_hosted_auth_payload(
    raw_body: &[u8],
    headers: &HeaderMap,
) -> std::result::Result<ParsedHostedAuth, &'static str> {
    if raw_body.contains(&0) {
        return Err("Invalid NUL byte in payload");
    }
    let raw: Value = serde_json::from_slice(raw_body).map_err(|_| "Malformed JSON payload")?;
    if json_contains_nul(&raw) {
        return Err("Invalid NUL character in payload");
    }
    let Some(root) = raw.as_object() else {
        return Err("Payload must be a JSON object");
    };

    let header_event_id = extract_header_event_id(headers);

    // Support Unipile v2 event envelope (`account.add` / `account.reconnect`) when carrying
    // the high-entropy single-use state token, alongside official v1 Hosted Auth `notify_url`
    // payloads (`{"status": "CREATION_SUCCESS"|"RECONNECTED"|"CREATION_FAIL", "account_id", "name"}`).
    let (
        raw_status,
        account_id,
        account_scope_id,
        state_token,
        event_id,
        is_v1_flat,
        expected_flow_type,
        reported_provider,
        account_blocked,
    ) = if let (Some(ev_type), Some(payload)) = (
        non_empty_str(root.get("type"), 100),
        root.get("payload").and_then(Value::as_object),
    ) {
        let lower_type = ev_type.to_ascii_lowercase();
        let (status, flow_constraint) = match lower_type.as_str() {
            "account.add" => ("CREATION_SUCCESS".to_owned(), Some("create")),
            "account.reconnect" => ("RECONNECTED".to_owned(), Some("reconnect")),
            "account.add.failed" | "account.reconnect.failed" => ("CREATION_FAIL".to_owned(), None),
            _ => return Err("Unsupported hosted auth event type"),
        };
        let payload_state = non_empty_str(payload.get("state"), MAX_STATE_TOKEN_LEN);
        let root_state = non_empty_str(root.get("state"), MAX_STATE_TOKEN_LEN);
        if let (Some(ps), Some(rs)) = (payload_state, root_state)
            && ps != rs
        {
            return Err("Conflicting hosted auth state tokens");
        }
        let state = payload_state
            .or(root_state)
            .or_else(|| non_empty_str(payload.get("name"), MAX_STATE_TOKEN_LEN))
            .or_else(|| non_empty_str(root.get("name"), MAX_STATE_TOKEN_LEN))
            .ok_or("Missing hosted auth state token")?
            .to_owned();
        let acct = reconcile_consistent_ids(&[
            non_empty_id(root.get("account_id")),
            non_empty_id(payload.get("account_id")),
            payload
                .get("account")
                .and_then(|a| non_empty_id(a.get("id"))),
        ])?;
        let scope_id = reconcile_consistent_scopes(&[
            non_empty_id(root.get("account_scope_id")),
            non_empty_id(payload.get("account_scope_id")),
            payload
                .get("account")
                .and_then(|a| non_empty_id(a.get("account_scope_id"))),
        ])?;
        let provider = reconcile_consistent_providers(&[
            non_empty_str(root.get("account_provider"), 64)
                .or_else(|| non_empty_str(root.get("account_type"), 64)),
            non_empty_str(payload.get("account_provider"), 64)
                .or_else(|| non_empty_str(payload.get("account_type"), 64)),
            payload.get("account").and_then(|a| {
                non_empty_str(a.get("provider"), 64).or_else(|| non_empty_str(a.get("type"), 64))
            }),
        ])?;
        let nested_locked = payload
            .get("account")
            .and_then(|a| a.get("is_locked"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let nested_deleted = payload
            .get("account")
            .and_then(|a| non_empty_str(a.get("status"), 64))
            .is_some_and(|s| s.eq_ignore_ascii_case("deleted"));
        let eid = non_empty_str(root.get("id"), 200)
            .or_else(|| non_empty_str(root.get("event_id"), 200))
            .map(str::to_owned)
            .or(header_event_id);
        (
            status,
            acct,
            scope_id,
            state,
            eid,
            false,
            flow_constraint,
            provider,
            nested_locked || nested_deleted,
        )
    } else {
        let status = non_empty_str(root.get("status"), 64)
            .ok_or("Missing status")?
            .to_ascii_uppercase();
        let has_name = non_empty_str(root.get("name"), MAX_STATE_TOKEN_LEN).is_some();
        let state = non_empty_str(root.get("name"), MAX_STATE_TOKEN_LEN)
            .or_else(|| non_empty_str(root.get("state"), MAX_STATE_TOKEN_LEN))
            .ok_or("Missing name")?
            .to_owned();
        let acct = non_empty_id(root.get("account_id")).map(str::to_owned);
        let scope_id = non_empty_id(root.get("account_scope_id")).map(str::to_owned);
        let eid = non_empty_str(root.get("id"), 200)
            .or_else(|| non_empty_str(root.get("event_id"), 200))
            .map(str::to_owned)
            .or(header_event_id);
        (
            status, acct, scope_id, state, eid, has_name, None, None, false,
        )
    };

    match raw_status.as_str() {
        "CREATION_SUCCESS" | "RECONNECTED" | "OK" => {
            let provider_account_id = account_id.ok_or("Missing account_id")?;
            Ok(ParsedHostedAuth::Success {
                raw_status,
                provider_account_id,
                account_scope_id,
                state_token,
                provider_event_id: event_id,
                is_v1_flat,
                expected_flow_type,
                reported_provider,
                account_blocked,
            })
        }
        "CREATION_FAIL" | "RECONNECT_FAIL" | "FAILED" | "ERROR" | "CANCELLED" => {
            Ok(ParsedHostedAuth::Failure {
                raw_status,
                provider_account_id: account_id,
                state_token,
                provider_event_id: event_id,
            })
        }
        _ => Err("Unsupported hosted auth status"),
    }
}

// ---------------------------------------------------------------------------
// Hosted Auth v2 Browser Redirect Callback (`GET /webhooks/unipile/hosted-auth`)
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum ParsedHostedAuthRedirect {
    Success {
        provider_account_id: String,
        provider: Option<String>,
        state_token: String,
    },
    Error {
        error_code: String,
        state_token: Option<String>,
    },
}

fn parse_hosted_auth_redirect_query(
    raw_query: Option<&str>,
) -> std::result::Result<ParsedHostedAuthRedirect, (StatusCode, &'static str)> {
    let query = raw_query.unwrap_or("");
    if query.len() > MAX_QUERY_BYTES {
        return Err((StatusCode::BAD_REQUEST, "Query string too large"));
    }
    if query.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err((StatusCode::BAD_REQUEST, "Invalid characters in query"));
    }

    let mut account_id: Option<String> = None;
    let mut provider: Option<String> = None;
    let mut state: Option<String> = None;
    let mut error_type: Option<String> = None;
    let mut error_title: Option<String> = None;
    let mut error_detail_seen = false;

    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        if key.bytes().any(|b| b < 0x20 || b == 0x7f)
            || value.bytes().any(|b| b < 0x20 || b == 0x7f)
        {
            return Err((StatusCode::BAD_REQUEST, "Invalid characters in query"));
        }
        match key.as_ref() {
            "account_id" => {
                if account_id.is_some() {
                    return Err((StatusCode::BAD_REQUEST, "Duplicate account_id parameter"));
                }
                account_id = Some(value.into_owned());
            }
            "provider" => {
                if provider.is_some() {
                    return Err((StatusCode::BAD_REQUEST, "Duplicate provider parameter"));
                }
                provider = Some(value.into_owned());
            }
            "state" => {
                if state.is_some() {
                    return Err((StatusCode::BAD_REQUEST, "Duplicate state parameter"));
                }
                state = Some(value.into_owned());
            }
            "error_type" => {
                if error_type.is_some() {
                    return Err((StatusCode::BAD_REQUEST, "Duplicate error_type parameter"));
                }
                error_type = Some(value.into_owned());
            }
            "error_title" => {
                if error_title.is_some() {
                    return Err((StatusCode::BAD_REQUEST, "Duplicate error_title parameter"));
                }
                error_title = Some(value.into_owned());
            }
            "error_detail" => {
                if error_detail_seen {
                    return Err((StatusCode::BAD_REQUEST, "Duplicate error_detail parameter"));
                }
                error_detail_seen = true;
            }
            // Ignore unrecognized parameters; never read workspace_id / tenant_id / sender_id.
            _ => {}
        }
    }

    let has_error = error_type.as_deref().is_some_and(|s| !s.trim().is_empty())
        || error_title.as_deref().is_some_and(|s| !s.trim().is_empty());
    if has_error {
        let error_code = error_type
            .as_deref()
            .and_then(sanitize_error_code)
            .unwrap_or_else(|| "HOSTED_AUTH_ERROR".to_owned());
        let clean_state = state.and_then(|s| {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        });
        return Ok(ParsedHostedAuthRedirect::Error {
            error_code,
            state_token: clean_state,
        });
    }

    let state_token = state
        .as_deref()
        .map(str::trim)
        .filter(|s| {
            s.len() >= MIN_STATE_TOKEN_LEN
                && s.len() <= MAX_STATE_TOKEN_LEN
                && !s.bytes().any(|b| b <= 0x20 || b == 0x7f)
        })
        .ok_or((
            StatusCode::UNAUTHORIZED,
            "Hosted auth callback authentication failed",
        ))?
        .to_owned();

    let provider_account_id = account_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 200 && !s.bytes().any(|b| b <= 0x20 || b == 0x7f))
        .ok_or((StatusCode::BAD_REQUEST, "Missing or invalid account_id"))?
        .to_owned();

    let normalized_provider = match provider {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || trimmed.len() > 64
                || trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f)
            {
                return Err((StatusCode::BAD_REQUEST, "Invalid provider parameter"));
            }
            Some(trimmed.to_owned())
        }
    };

    Ok(ParsedHostedAuthRedirect::Success {
        provider_account_id,
        provider: normalized_provider,
        state_token,
    })
}

/// Official Unipile v2 Hosted Auth `redirect_uri` handler (`GET /webhooks/unipile/hosted-auth`).
///
/// Active only when `COMET_UNIPILE_V2=1` (`config.v2_enabled`) and Hosted Auth callbacks are
/// explicitly enabled. Treats query parameters purely as an untrusted pointer: verifies the
/// high-entropy single-use `state` hash, workspace credential allowlist, anti-crossover checks,
/// provider channel compatibility, and authoritative `GET /v2/accounts/{account_id}` identity
/// proof before assigning any sender.
pub(crate) async fn handle_hosted_auth_redirect<F>(
    db: &PgPool,
    config: &HostedAuthConfig,
    dsn_policy: DsnPolicy,
    env_lookup: F,
    raw_query: Option<&str>,
    now: DateTime<Utc>,
) -> CallbackResponse
where
    F: Fn(&str) -> Option<String>,
{
    if !config.v2_enabled {
        return CallbackResponse {
            status: StatusCode::METHOD_NOT_ALLOWED,
            body: json!({"error": "Method not allowed"}),
        };
    }
    if !config.is_redirect_active() {
        return CallbackResponse {
            status: StatusCode::SERVICE_UNAVAILABLE,
            body: json!({"error": "Unipile hosted auth callbacks are disabled"}),
        };
    }

    let parsed = match parse_hosted_auth_redirect_query(raw_query) {
        Ok(p) => p,
        Err((status, msg)) => {
            return CallbackResponse {
                status,
                body: json!({"error": msg}),
            };
        }
    };

    match parsed {
        ParsedHostedAuthRedirect::Error {
            error_code,
            state_token,
        } => {
            let Some(token) = state_token else {
                return CallbackResponse {
                    status: StatusCode::BAD_REQUEST,
                    body: json!({"error": "Hosted auth failed"}),
                };
            };
            if token.len() < MIN_STATE_TOKEN_LEN
                || token.len() > MAX_STATE_TOKEN_LEN
                || token.bytes().any(|b| b <= 0x20 || b == 0x7f)
            {
                return CallbackResponse {
                    status: StatusCode::UNAUTHORIZED,
                    body: json!({"error": "Hosted auth callback authentication failed"}),
                };
            }
            let state_hash = Sha256::digest(token.as_bytes()).to_vec();
            let session = match sqlx::query_as::<_, ConnectSessionRow>(
                r#"SELECT workspace_id, id, sender_id, actor_id, flow_type,
                          target_provider_account_id, expires_at, completed_at,
                          cancelled_at, provider_account_id
                   FROM unipile_connect_sessions
                   WHERE state_hash=$1"#,
            )
            .bind(&state_hash)
            .fetch_optional(db)
            .await
            {
                Ok(Some(s)) => s,
                Ok(None) => {
                    return CallbackResponse {
                        status: StatusCode::UNAUTHORIZED,
                        body: json!({"error": "Hosted auth callback authentication failed"}),
                    };
                }
                Err(_) => {
                    eprintln!(
                        "unipile hosted auth redirect session lookup failed (details withheld)"
                    );
                    return CallbackResponse {
                        status: StatusCode::SERVICE_UNAVAILABLE,
                        body: json!({"error": "Temporary callback processing error"}),
                    };
                }
            };
            process_hosted_auth_failure(db, session, &error_code, None, None, now).await
        }
        ParsedHostedAuthRedirect::Success {
            provider_account_id,
            provider,
            state_token,
        } => {
            let state_hash = Sha256::digest(state_token.as_bytes()).to_vec();
            let session = match sqlx::query_as::<_, ConnectSessionRow>(
                r#"SELECT workspace_id, id, sender_id, actor_id, flow_type,
                          target_provider_account_id, expires_at, completed_at,
                          cancelled_at, provider_account_id
                   FROM unipile_connect_sessions
                   WHERE state_hash=$1"#,
            )
            .bind(&state_hash)
            .fetch_optional(db)
            .await
            {
                Ok(Some(s)) => s,
                Ok(None) => {
                    return CallbackResponse {
                        status: StatusCode::UNAUTHORIZED,
                        body: json!({"error": "Hosted auth callback authentication failed"}),
                    };
                }
                Err(_) => {
                    eprintln!(
                        "unipile hosted auth redirect session lookup failed (details withheld)"
                    );
                    return CallbackResponse {
                        status: StatusCode::SERVICE_UNAVAILABLE,
                        body: json!({"error": "Temporary callback processing error"}),
                    };
                }
            };

            let client_resolution = match resolve_session_client(
                db,
                session.workspace_id,
                session.sender_id,
                config.allowlist.as_ref(),
                config.self_service.as_ref(),
                dsn_policy,
                &env_lookup,
            )
            .await
            {
                Ok(res) => res,
                Err(_) => {
                    return CallbackResponse {
                        status: StatusCode::SERVICE_UNAVAILABLE,
                        body: json!({"error": "Temporary callback processing error"}),
                    };
                }
            };

            // Self-service tenants share a dedicated Unipile scope, so an unsigned browser
            // GET redirect carries no cryptographic binding between `account_id` and `state`.
            // Never call Unipile or bind on GET for self-service sessions: wait for the signed
            // POST `/webhooks/unipile/hosted-auth` (`account.add` / `account.reconnect`) event.
            if matches!(
                client_resolution,
                ClientResolution::Ready {
                    self_service: true,
                    ..
                }
            ) {
                if session.completed_at.is_some() {
                    return if session.provider_account_id.as_deref() == Some(&provider_account_id) {
                        CallbackResponse {
                            status: StatusCode::OK,
                            body: json!({"ok": true, "outcome": "duplicate"}),
                        }
                    } else {
                        CallbackResponse {
                            status: StatusCode::UNAUTHORIZED,
                            body: json!({"error": "Hosted auth callback authentication failed"}),
                        }
                    };
                }
                if session.cancelled_at.is_some() || session.expires_at <= now {
                    return CallbackResponse {
                        status: StatusCode::UNAUTHORIZED,
                        body: json!({"error": "Hosted auth callback authentication failed"}),
                    };
                }
                if session.flow_type == "reconnect"
                    && session.target_provider_account_id.as_deref() != Some(&provider_account_id)
                {
                    return CallbackResponse {
                        status: StatusCode::CONFLICT,
                        body: json!({"error": "Hosted auth account binding rejected"}),
                    };
                }
                return CallbackResponse {
                    status: StatusCode::ACCEPTED,
                    body: json!({"ok": true, "outcome": "pending_callback"}),
                };
            }

            let raw_status = if session.flow_type == "reconnect" {
                "RECONNECTED"
            } else {
                "CREATION_SUCCESS"
            };
            process_hosted_auth_success(
                db,
                session,
                client_resolution,
                raw_status,
                &provider_account_id,
                None,
                &state_token,
                None,
                false,
                None,
                provider.as_deref(),
                false,
                None,
                &[],
                now,
                config.max_skew_secs,
            )
            .await
        }
    }
}

fn prefers_html(headers: &HeaderMap) -> bool {
    let Some(accept) = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let lower = accept.to_ascii_lowercase();
    let html_pos = lower.find("text/html");
    let json_pos = lower.find("application/json");
    match (html_pos, json_pos) {
        (Some(h), Some(j)) => h < j,
        (Some(_), None) => true,
        _ => false,
    }
}

fn into_redirect_response(cb: CallbackResponse, want_html: bool) -> Response {
    let mut response = if want_html {
        let (heading, message) = match (cb.status, cb.body.get("outcome").and_then(Value::as_str)) {
            (StatusCode::ACCEPTED, Some("pending_callback")) => (
                "Finishing Connection",
                "Harksome received your return from authentication and is waiting for the signed provider callback to verify your mailbox. You may close this window and return to Harksome.",
            ),
            (StatusCode::OK, Some("processed")) => (
                "Account Connected",
                "Your account connection has been verified. You may close this window and return to Harksome.",
            ),
            (StatusCode::OK, Some("duplicate")) => (
                "Already Connected",
                "This account connection was already completed. You may close this window and return to Harksome.",
            ),
            (StatusCode::OK, Some("failed")) => (
                "Connection Not Completed",
                "Account authentication did not complete. Start a new connection link from Harksome to try again.",
            ),
            (StatusCode::OK, _) => (
                "Connection Updated",
                "This authentication callback has already been handled. You may close this window and return to Harksome.",
            ),
            (StatusCode::UNAUTHORIZED, _) => (
                "Verification Failed",
                "This connection link is invalid, expired, or already used. Start a new connection link from Harksome.",
            ),
            (StatusCode::CONFLICT, _) => (
                "Account Binding Rejected",
                "The connected provider account could not be matched to this sender. Verify the account and try again in Harksome.",
            ),
            (StatusCode::SERVICE_UNAVAILABLE, _) => (
                "Temporarily Unavailable",
                "Harksome could not verify the account connection right now. Please try again shortly.",
            ),
            _ => (
                "Connection Error",
                "The authentication callback could not be processed. Return to Harksome and start a new connection link.",
            ),
        };
        let html = format!(
            concat!(
                r#"<!doctype html><html lang="en"><head><meta charset="utf-8">"#,
                r#"<meta name="viewport" content="width=device-width,initial-scale=1">"#,
                r#"<meta name="referrer" content="no-referrer">"#,
                r#"<title>{heading} · Harksome</title>"#,
                r#"<link rel="icon" href="/brand/favicon.svg" type="image/svg+xml">"#,
                r#"<link rel="icon" href="/favicon.ico" sizes="16x16 32x32 48x48">"#,
                r#"<link rel="apple-touch-icon" href="/brand/apple-touch-icon.png">"#,
                r#"<style>"#,
                r#"@font-face{{font-family:'Public Sans';font-style:normal;font-weight:100 900;font-display:swap;src:url('/brand/public-sans.woff2') format('woff2')}}"#,
                r#"*,*::before,*::after{{box-sizing:border-box}}"#,
                r#"body{{margin:0;min-height:100vh;padding:2rem 1rem;background:#F6F5F2;color:#171719;font-family:'Public Sans','Helvetica Neue',Arial,sans-serif;font-weight:430;font-size:.96875rem;line-height:1.55;-webkit-font-smoothing:antialiased}}"#,
                r#".card{{max-width:34rem;margin:0 auto;background:#FFFFFF;border:1px solid #E6E2DC;border-top:4px solid #FF542B;border-radius:16px;padding:1.75rem;box-shadow:0 1px 3px rgba(23,23,25,.05)}}"#,
                r#".brand{{margin:0 0 1.5rem;padding-bottom:1.125rem;border-bottom:1px solid #E6E2DC}}"#,
                r#".brand img{{display:block;width:156px;height:41px;max-width:100%}}"#,
                r#"h1{{margin:0 0 .75rem;font-size:1.5rem;line-height:1.2;font-weight:680;letter-spacing:-.035em;color:#171719}}"#,
                r#"p{{margin:0;color:#5E5C59}}"#,
                r#"@media(max-width:480px){{body{{padding:1rem .75rem}}.card{{padding:1.25rem}}}}"#,
                r#"</style></head><body><main class="card"><div class="brand"><img src="/brand/lockup.svg" width="156" height="41" alt="Harksome"></div><h1>{heading}</h1><p>{message}</p></main></body></html>"#
            ),
            heading = heading,
            message = message,
        );
        let mut resp = (cb.status, Html(html)).into_response();
        resp.headers_mut().insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(
                "default-src 'none'; style-src 'unsafe-inline'; img-src 'self'; font-src 'self'; frame-ancestors 'none'; object-src 'none'; base-uri 'none'; form-action 'none'",
            ),
        );
        resp
    } else {
        cb.into_response()
    };
    let h = response.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

async fn process_hosted_auth_failure(
    db: &PgPool,
    session: ConnectSessionRow,
    raw_status: &str,
    provider_account_id: Option<&str>,
    provider_event_id: Option<&str>,
    now: DateTime<Utc>,
) -> CallbackResponse {
    // A stale failure callback must never affect an already-completed session or bound account.
    if session.completed_at.is_some() {
        return CallbackResponse {
            status: StatusCode::OK,
            body: json!({"ok": true, "outcome": "ignored"}),
        };
    }

    let dedup_key = format!("session:{}:fail", session.id);
    if session.cancelled_at.is_some() {
        let already_recorded: Result<bool, _> = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM unipile_account_callbacks WHERE callback_kind='hosted_auth' AND dedup_key=$1)",
        )
        .bind(&dedup_key)
        .fetch_one(db)
        .await;
        return match already_recorded {
            Ok(true) => CallbackResponse {
                status: StatusCode::OK,
                body: json!({"ok": true, "outcome": "duplicate"}),
            },
            Ok(false) => CallbackResponse {
                status: StatusCode::UNAUTHORIZED,
                body: json!({"error": "Hosted auth callback authentication failed"}),
            },
            Err(_) => CallbackResponse {
                status: StatusCode::SERVICE_UNAVAILABLE,
                body: json!({"error": "Temporary callback processing error"}),
            },
        };
    }

    if session.expires_at <= now {
        return CallbackResponse {
            status: StatusCode::UNAUTHORIZED,
            body: json!({"error": "Hosted auth callback authentication failed"}),
        };
    }

    let result: Result<&'static str> = async {
        let mut tx = db.begin().await?;
        let tx_res: Result<&'static str> = async {
            workspace_lock(&mut tx, session.workspace_id).await?;
            let cancelled = sqlx::query(
                "UPDATE unipile_connect_sessions SET cancelled_at=now() WHERE workspace_id=$1 AND id=$2 AND completed_at IS NULL AND cancelled_at IS NULL AND expires_at>now()",
            )
            .bind(session.workspace_id)
            .bind(session.id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if cancelled == 0 {
                let recorded: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM unipile_account_callbacks WHERE callback_kind='hosted_auth' AND dedup_key=$1)",
                )
                .bind(&dedup_key)
                .fetch_one(&mut *tx)
                .await?;
                return Ok(if recorded { "duplicate" } else { "ignored" });
            }

            sqlx::query(
                r#"INSERT INTO unipile_account_callbacks(
                    callback_kind, dedup_key, provider_event_id, provider_account_id,
                    workspace_id, sender_id, session_id, provider_status, outcome
                ) VALUES('hosted_auth', $1, $2, $3, $4, $5, $6, $7, 'failed')
                ON CONFLICT (callback_kind, dedup_key) DO NOTHING"#,
            )
            .bind(&dedup_key)
            .bind(provider_event_id)
            .bind(provider_account_id)
            .bind(session.workspace_id)
            .bind(session.sender_id)
            .bind(session.id)
            .bind(raw_status)
            .execute(&mut *tx)
            .await?;

            emit_event(
                &mut tx,
                session.workspace_id,
                session.actor_id,
                "unipile.connect_failed",
                None,
                json!({
                    "session_id": session.id,
                    "sender_id": session.sender_id,
                    "flow_type": session.flow_type,
                    "provider_status": raw_status,
                }),
            )
            .await?;
            Ok("failed")
        }
        .await;
        match tx_res {
            Ok(outcome) => {
                tx.commit().await?;
                Ok(outcome)
            }
            Err(err) => {
                let _ = tx.rollback().await;
                Err(err)
            }
        }
    }
    .await;

    match result {
        Ok(outcome) => CallbackResponse {
            status: StatusCode::OK,
            body: json!({"ok": true, "outcome": outcome}),
        },
        Err(_) => {
            eprintln!("unipile hosted auth failure persistence failed (details withheld)");
            CallbackResponse {
                status: StatusCode::SERVICE_UNAVAILABLE,
                body: json!({"error": "Temporary callback processing error"}),
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn process_hosted_auth_success(
    db: &PgPool,
    session: ConnectSessionRow,
    client_resolution: ClientResolution,
    raw_status: &str,
    provider_account_id: &str,
    reported_scope_id: Option<&str>,
    state_token: &str,
    provider_event_id: Option<&str>,
    is_v1_flat: bool,
    expected_flow_type: Option<&'static str>,
    reported_provider: Option<&str>,
    account_blocked: bool,
    alias_sig_header: Option<&str>,
    raw_body: &[u8],
    now: DateTime<Utc>,
    max_skew_secs: i64,
) -> CallbackResponse {
    // Idempotent duplicate check BEFORE any remote lookup or DB write.
    // Even if the owner later disconnected the account, a retried completion callback for the
    // same consumed session and account_id returns duplicate without touching unipile_accounts.
    if session.completed_at.is_some() {
        return if session.provider_account_id.as_deref() == Some(provider_account_id) {
            CallbackResponse {
                status: StatusCode::OK,
                body: json!({"ok": true, "outcome": "duplicate"}),
            }
        } else {
            CallbackResponse {
                status: StatusCode::UNAUTHORIZED,
                body: json!({"error": "Hosted auth callback authentication failed"}),
            }
        };
    }

    // Cancelled (including by owner disconnect) or expired sessions fail closed immediately.
    if session.cancelled_at.is_some() || session.expires_at <= now {
        return CallbackResponse {
            status: StatusCode::UNAUTHORIZED,
            body: json!({"error": "Hosted auth callback authentication failed"}),
        };
    }

    // Fail closed if a v2 `account.add` / `account.reconnect` flow disagrees with the session,
    // or if the callback itself already reports a locked/deleted account.
    if account_blocked || expected_flow_type.is_some_and(|expected| session.flow_type != expected) {
        return CallbackResponse {
            status: StatusCode::CONFLICT,
            body: json!({"error": "Hosted auth account binding rejected"}),
        };
    }

    // Fail closed if the sender's credential alias is not explicitly authorized for this workspace.
    let client = match client_resolution {
        ClientResolution::Ready { client: c, .. } => c,
        ClientResolution::NotAuthorized => {
            return CallbackResponse {
                status: StatusCode::CONFLICT,
                body: json!({"error": "Hosted auth account binding rejected"}),
            };
        }
        ClientResolution::NotConfigured => {
            eprintln!("unipile hosted auth sender client resolution failed (details withheld)");
            return CallbackResponse {
                status: StatusCode::SERVICE_UNAVAILABLE,
                body: json!({"error": "Temporary callback processing error"}),
            };
        }
    };

    // Fail closed before any remote lookup if a reported V2 scope disagrees with the client scope.
    if let (Some(expected_scope), Some(reported_scope)) =
        (client.config().account_scope_id(), reported_scope_id)
        && expected_scope != reported_scope
    {
        return CallbackResponse {
            status: StatusCode::CONFLICT,
            body: json!({"error": "Hosted auth account binding rejected"}),
        };
    }

    // Fail fast if a callback-declared provider is incompatible with the sender's channel.
    if let Some(prov) = reported_provider {
        let sender_channel: Result<Option<String>, _> = sqlx::query_scalar(
            "SELECT channel FROM sender_accounts WHERE workspace_id=$1 AND id=$2 AND provider='unipile'",
        )
        .bind(session.workspace_id)
        .bind(session.sender_id)
        .fetch_optional(db)
        .await;
        match sender_channel {
            Ok(Some(ch)) if account_type_matches_channel(&ch, prov) => {}
            Ok(_) => {
                return CallbackResponse {
                    status: StatusCode::CONFLICT,
                    body: json!({"error": "Hosted auth account binding rejected"}),
                };
            }
            Err(_) => {
                return CallbackResponse {
                    status: StatusCode::SERVICE_UNAVAILABLE,
                    body: json!({"error": "Temporary callback processing error"}),
                };
            }
        }
    }

    // Anti-crossover pre-checks before making any outbound provider HTTP call.
    if session.flow_type == "reconnect" {
        if session.target_provider_account_id.as_deref() != Some(provider_account_id) {
            return CallbackResponse {
                status: StatusCode::CONFLICT,
                body: json!({"error": "Hosted auth account binding rejected"}),
            };
        }
    } else {
        let already_bound: Result<(bool, bool), _> = sqlx::query_as(
            r#"SELECT
                EXISTS(SELECT 1 FROM unipile_accounts WHERE provider_account_id=$1),
                EXISTS(SELECT 1 FROM unipile_accounts WHERE workspace_id=$2 AND sender_id=$3 AND disconnected_at IS NULL)"#,
        )
        .bind(provider_account_id)
        .bind(session.workspace_id)
        .bind(session.sender_id)
        .fetch_one(db)
        .await;
        match already_bound {
            Ok((false, false)) => {}
            Ok(_) => {
                return CallbackResponse {
                    status: StatusCode::CONFLICT,
                    body: json!({"error": "Hosted auth account binding rejected"}),
                };
            }
            Err(_) => {
                return CallbackResponse {
                    status: StatusCode::SERVICE_UNAVAILABLE,
                    body: json!({"error": "Temporary callback processing error"}),
                };
            }
        }
    }

    // Delegate authoritative lookup (`GET /api/v1/accounts/{id}`), channel match, verified
    // mailbox/LinkedIn identity match (`verify_remote_account_identity`), single-use session
    // claim, plan invalidation, and account binding directly to `UnipileAccountService`.
    let bind_result = if let (Some(sig_hdr), true) = (alias_sig_header, is_v1_flat) {
        UnipileAccountService::handle_signed_hosted_auth_notify(
            db,
            &client,
            Some(session.workspace_id),
            Some(session.sender_id),
            None,
            Some(provider_account_id),
            sig_hdr,
            raw_body,
            now,
            max_skew_secs,
        )
        .await
    } else {
        let payload = HostedAuthNotifyPayload {
            status: raw_status.to_owned(),
            account_id: provider_account_id.to_owned(),
            name: state_token.to_owned(),
        };
        UnipileAccountService::handle_hosted_auth_notify(db, &client, &payload).await
    };

    match bind_result {
        Ok(record) => {
            let dedup_key = format!("session:{}:complete", session.id);
            let _ = sqlx::query(
                r#"INSERT INTO unipile_account_callbacks(
                    callback_kind, dedup_key, provider_event_id, provider_account_id,
                    workspace_id, sender_id, unipile_account_id, session_id,
                    provider_status, normalized_status, outcome
                ) VALUES('hosted_auth', $1, $2, $3, $4, $5, $6, $7, $8, $9, 'processed')
                ON CONFLICT (callback_kind, dedup_key) DO NOTHING"#,
            )
            .bind(&dedup_key)
            .bind(provider_event_id)
            .bind(provider_account_id)
            .bind(session.workspace_id)
            .bind(session.sender_id)
            .bind(record.id)
            .bind(session.id)
            .bind(raw_status)
            .bind(record.status.as_str())
            .execute(db)
            .await;

            // Opportunistically reconcile any pending unmatched inbound replies/opt-outs that
            // arrived while this account was connecting.
            let _ = crate::inbound::reconcile_pending_account(
                db,
                session.workspace_id,
                provider_account_id,
            )
            .await;

            CallbackResponse {
                status: StatusCode::OK,
                body: json!({"ok": true, "outcome": "processed"}),
            }
        }
        Err(err) => {
            if let Some(ProviderCallError::Transient { .. } | ProviderCallError::Throttled { .. }) =
                err.downcast_ref::<ProviderCallError>()
            {
                return CallbackResponse {
                    status: StatusCode::SERVICE_UNAVAILABLE,
                    body: json!({"error": "Temporary callback processing error"}),
                };
            }

            // Re-check session state to handle concurrent retry or concurrent disconnect cleanly.
            if let Ok(Some((completed_at, cancelled_at, expires_at, bound_id))) = sqlx::query_as::<
                _,
                (
                    Option<DateTime<Utc>>,
                    Option<DateTime<Utc>>,
                    DateTime<Utc>,
                    Option<String>,
                ),
            >(
                "SELECT completed_at, cancelled_at, expires_at, provider_account_id FROM unipile_connect_sessions WHERE workspace_id=$1 AND id=$2",
            )
            .bind(session.workspace_id)
            .bind(session.id)
            .fetch_optional(db)
            .await
            {
                if completed_at.is_some() {
                    return if bound_id.as_deref() == Some(provider_account_id) {
                        CallbackResponse {
                            status: StatusCode::OK,
                            body: json!({"ok": true, "outcome": "duplicate"}),
                        }
                    } else {
                        CallbackResponse {
                            status: StatusCode::UNAUTHORIZED,
                            body: json!({"error": "Hosted auth callback authentication failed"}),
                        }
                    };
                }
                if cancelled_at.is_some() || expires_at <= Utc::now() {
                    return CallbackResponse {
                        status: StatusCode::UNAUTHORIZED,
                        body: json!({"error": "Hosted auth callback authentication failed"}),
                    };
                }
            }

            if let Some(sql_err) = err.downcast_ref::<sqlx::Error>() {
                let is_conflict = matches!(sql_err, sqlx::Error::RowNotFound)
                    || matches!(
                        sql_err,
                        sqlx::Error::Database(db_err) if db_err.is_unique_violation()
                    );
                if !is_conflict {
                    eprintln!(
                        "unipile hosted auth completion persistence failed (details withheld)"
                    );
                    return CallbackResponse {
                        status: StatusCode::SERVICE_UNAVAILABLE,
                        body: json!({"error": "Temporary callback processing error"}),
                    };
                }
            }

            CallbackResponse {
                status: StatusCode::CONFLICT,
                body: json!({"error": "Hosted auth account binding rejected"}),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

async fn workspace_owner_id(
    t: &mut sqlx::PgConnection,
    workspace_id: Uuid,
) -> Result<Option<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM actors WHERE workspace_id=$1 AND human ORDER BY id LIMIT 1",
    )
    .bind(workspace_id)
    .fetch_optional(t)
    .await?)
}

fn reconcile_consistent_ids(
    candidates: &[Option<&str>],
) -> std::result::Result<Option<String>, &'static str> {
    let mut resolved: Option<&str> = None;
    for candidate in candidates.iter().flatten() {
        if let Some(prev) = resolved {
            if prev != *candidate {
                return Err("Conflicting account_id values in payload");
            }
        } else {
            resolved = Some(*candidate);
        }
    }
    Ok(resolved.map(str::to_owned))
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

fn reconcile_consistent_providers(
    candidates: &[Option<&str>],
) -> std::result::Result<Option<String>, &'static str> {
    let mut resolved: Option<&str> = None;
    for candidate in candidates.iter().flatten() {
        if let Some(prev) = resolved {
            if !prev.eq_ignore_ascii_case(candidate) {
                return Err("Conflicting account provider values in payload");
            }
        } else {
            resolved = Some(*candidate);
        }
    }
    Ok(resolved.map(str::to_owned))
}

fn product_matches_channel(channel: &str, product: &str) -> bool {
    let lower = product.trim().to_ascii_lowercase();
    match channel {
        "email" => matches!(
            lower.as_str(),
            "gmail" | "mail" | "email" | "outlook" | "imap" | "google"
        ),
        "linkedin" => matches!(
            lower.as_str(),
            "classic" | "sales_navigator" | "recruiter" | "linkedin"
        ),
        "whatsapp" => lower == "whatsapp",
        "sms" => matches!(lower.as_str(), "sms" | "google_messages"),
        _ => false,
    }
}

fn sanitize_reason_token(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return None;
    }
    let clean: String = trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '/' | '.') {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    if clean.is_empty() { None } else { Some(clean) }
}

fn sanitize_error_code(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let clean: String = trimmed
        .chars()
        .take(64)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '/') {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    let trimmed_clean = clean.trim_matches('_');
    if trimmed_clean.is_empty() {
        None
    } else {
        Some(trimmed_clean.to_owned())
    }
}

fn bounded_dedup_key(prefix: &str, value: &str) -> String {
    let candidate = format!("{prefix}:{value}");
    if candidate.len() <= 256 {
        candidate
    } else {
        let digest = hex::encode(Sha256::digest(candidate.as_bytes()));
        format!("{prefix}:sha256:{digest}")
    }
}

fn extract_header_event_id(headers: &HeaderMap) -> Option<String> {
    for name in [
        "unipile-event-id",
        "x-unipile-event-id",
        "x-unipile-delivery-id",
        "x-webhook-id",
    ] {
        if let Ok(Some(val)) = single_header(headers, name) {
            let trimmed = val.trim();
            if !trimmed.is_empty()
                && trimmed.len() <= 200
                && !trimmed.bytes().any(|b| b < 0x20 || b == 0x7f)
            {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn non_empty_str(val: Option<&Value>, max_len: usize) -> Option<&str> {
    let s = val?.as_str()?.trim();
    if s.is_empty() || s.len() > max_len || s.bytes().any(|b| b < 0x20 || b == 0x7f) {
        None
    } else {
        Some(s)
    }
}

fn non_empty_id(val: Option<&Value>) -> Option<&str> {
    let s = non_empty_str(val, 200)?;
    if s.bytes().any(|b| b <= 0x20) {
        None
    } else {
        Some(s)
    }
}

fn json_contains_nul(v: &Value) -> bool {
    match v {
        Value::String(s) => s.contains('\0'),
        Value::Array(arr) => arr.iter().any(json_contains_nul),
        Value::Object(map) => map
            .iter()
            .any(|(k, val)| k.contains('\0') || json_contains_nul(val)),
        _ => false,
    }
}

fn parse_optional_timestamp(
    val: Option<&Value>,
) -> std::result::Result<Option<DateTime<Utc>>, &'static str> {
    let Some(v) = val else {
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
        if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
            return Ok(Some(dt.with_timezone(&Utc)));
        }
        if let Ok(num) = trimmed.parse::<i64>() {
            return epoch_to_utc(num).map(Some);
        }
        return Err("Invalid timestamp");
    }
    if let Some(num) = v.as_i64() {
        return epoch_to_utc(num).map(Some);
    }
    Err("Invalid timestamp")
}

fn epoch_to_utc(raw: i64) -> std::result::Result<DateTime<Utc>, &'static str> {
    if raw >= 1_000_000_000_000 {
        DateTime::from_timestamp_millis(raw).ok_or("Invalid timestamp")
    } else if raw > 0 {
        DateTime::from_timestamp(raw, 0).ok_or("Invalid timestamp")
    } else {
        Err("Invalid timestamp")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Actor;
    use crate::unipile::{
        ConnectStartOptions, HostedAuthNotifyPayload, ReconnectStartOptions, UnipileAccountService,
        UnipileConfig,
    };
    use axum::{
        extract::{Path, State},
        routing::get,
    };
    use chrono::Duration as ChronoDuration;
    use hmac::{Hmac, Mac};
    use std::collections::HashMap;
    use std::sync::Mutex;

    const TEST_API_KEY: &str = "fictional-unipile-callback-key";
    const TEST_STATUS_SECRET: &str = "fictional-account-status-secret-01";
    const TEST_STATUS_AUTH: &str = "fictional-account-status-auth-01";
    const TEST_HOSTED_SECRET: &str = "fictional-hosted-auth-secret-0001";
    const TEST_HOSTED_AUTH: &str = "fictional-hosted-auth-token-00001";
    const TEST_ALIAS_W1_SECRET: &str = "fictional-ws1-alias-webhook-sec-01";
    const TEST_ALIAS_W2_SECRET: &str = "fictional-ws2-alias-webhook-sec-02";
    const OTHER_INBOUND_SECRET: &str = "fictional-inbound-webhook-secret-9";

    #[derive(Default)]
    struct FakeProviderState {
        accounts: HashMap<String, Value>,
        get_account_calls: usize,
        hosted_link_requests: Vec<Value>,
        fail_get_once_503: bool,
        override_returned_id: Option<String>,
        next_id: u64,
    }

    struct FakeProvider {
        base_url: String,
        state: Arc<Mutex<FakeProviderState>>,
        handle: tokio::task::JoinHandle<()>,
    }

    impl Drop for FakeProvider {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    impl FakeProvider {
        async fn start() -> Self {
            let state = Arc::new(Mutex::new(FakeProviderState::default()));
            let app = Router::new()
                .route("/api/v1/hosted/accounts/link", post(fake_hosted_link))
                .route("/api/v1/accounts/{id}", get(fake_get_account))
                .route(
                    "/api/v1/accounts/{id}",
                    axum::routing::delete(fake_delete_account),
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

        fn env_lookup_for_aliases(&self, aliases: &[(&str, Option<&str>)]) -> EnvLookup {
            let mut map = HashMap::new();
            for &(alias, webhook_secret) in aliases {
                map.insert(format!("{alias}_API_KEY"), TEST_API_KEY.to_owned());
                map.insert(format!("{alias}_DSN"), self.base_url.clone());
                if let Some(sec) = webhook_secret {
                    map.insert(format!("{alias}_WEBHOOK_SECRET"), sec.to_owned());
                }
            }
            Arc::new(move |k| map.get(k).cloned())
        }

        fn client(&self) -> UnipileClient {
            let cfg =
                UnipileConfig::loopback_for_testing(&self.base_url, TEST_API_KEY, None).unwrap();
            UnipileClient::new(cfg).unwrap()
        }

        fn last_hosted_state_token(&self) -> String {
            let s = self.state.lock().unwrap();
            s.hosted_link_requests.last().unwrap()["name"]
                .as_str()
                .unwrap()
                .to_owned()
        }

        fn add_email_account(&self, id: &str, status: &str, mailbox: Option<&str>) {
            let mut s = self.state.lock().unwrap();
            let conn_params = match mailbox {
                Some(addr) => json!({"mail": {"username": addr}}),
                None => json!({"mail": {}}),
            };
            s.accounts.insert(
                id.to_owned(),
                json!({
                    "object": "Account",
                    "id": id,
                    "type": "GOOGLE_OAUTH",
                    "name": "Unverified Display Name",
                    "sources": [{"id": format!("{id}_src"), "status": status}],
                    "connection_params": conn_params
                }),
            );
        }

        fn add_linkedin_account(
            &self,
            id: &str,
            status: &str,
            public_identifier: Option<&str>,
            provider_user_id: Option<&str>,
        ) {
            let mut s = self.state.lock().unwrap();
            let mut im = serde_json::Map::new();
            im.insert("premiumFeatures".into(), json!(["sales_navigator"]));
            if let Some(slug) = public_identifier {
                im.insert("publicIdentifier".into(), json!(slug));
            }
            if let Some(pid) = provider_user_id {
                im.insert("id".into(), json!(pid));
            }
            s.accounts.insert(
                id.to_owned(),
                json!({
                    "object": "Account",
                    "id": id,
                    "type": "LINKEDIN",
                    "name": "Fictional Display Name",
                    "sources": [{"id": format!("{id}_src"), "status": status}],
                    "connection_params": {"im": Value::Object(im)}
                }),
            );
        }
    }

    fn fake_check_api_key(headers: &HeaderMap) -> Option<Response> {
        let ok = headers
            .get("x-api-key")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|k| k == TEST_API_KEY);
        if ok {
            None
        } else {
            Some(
                (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({"type": "errors/invalid_api_key"})),
                )
                    .into_response(),
            )
        }
    }

    async fn fake_hosted_link(
        State(state): State<Arc<Mutex<FakeProviderState>>>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> Response {
        if let Some(r) = fake_check_api_key(&headers) {
            return r;
        }
        let mut s = state.lock().unwrap();
        s.hosted_link_requests.push(body);
        s.next_id += 1;
        let tok = s.next_id;
        (
            StatusCode::CREATED,
            Json(json!({
                "object": "HostedAuthURL",
                "url": format!("http://127.0.0.1/wizard/{tok}")
            })),
        )
            .into_response()
    }

    async fn fake_get_account(
        State(state): State<Arc<Mutex<FakeProviderState>>>,
        headers: HeaderMap,
        Path(id): Path<String>,
    ) -> Response {
        if let Some(r) = fake_check_api_key(&headers) {
            return r;
        }
        let mut s = state.lock().unwrap();
        s.get_account_calls += 1;
        if s.fail_get_once_503 {
            s.fail_get_once_503 = false;
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"type": "api/service_unavailable", "detail": "Temporary outage"})),
            )
                .into_response();
        }
        let Some(mut acc) = s.accounts.get(&id).cloned() else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"type": "errors/not_found", "detail": "Account not found"})),
            )
                .into_response();
        };
        if let Some(fake_id) = s.override_returned_id.take() {
            acc["id"] = json!(fake_id);
        }
        (StatusCode::OK, Json(acc)).into_response()
    }

    async fn fake_delete_account(
        State(state): State<Arc<Mutex<FakeProviderState>>>,
        headers: HeaderMap,
        Path(id): Path<String>,
    ) -> Response {
        if let Some(r) = fake_check_api_key(&headers) {
            return r;
        }
        let mut s = state.lock().unwrap();
        if s.accounts.remove(&id).is_some() {
            (StatusCode::OK, Json(json!({"object": "AccountDeleted"}))).into_response()
        } else {
            (
                StatusCode::NOT_FOUND,
                Json(json!({"type": "errors/not_found"})),
            )
                .into_response()
        }
    }

    struct CallbackServer {
        base_url: String,
        handle: tokio::task::JoinHandle<()>,
    }

    impl Drop for CallbackServer {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    impl CallbackServer {
        async fn start(db: PgPool, config: AccountCallbacksConfig, env_lookup: EnvLookup) -> Self {
            let app = router_with_env_lookup(db, config, env_lookup);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let handle = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            Self {
                base_url: format!("http://{addr}"),
                handle,
            }
        }

        fn url(&self, path: &str) -> String {
            format!("{}{}", self.base_url, path)
        }
    }

    fn loopback_http_client() -> reqwest::Client {
        reqwest::Client::builder().no_proxy().build().unwrap()
    }

    fn sign(secret: &str, ts: i64, raw_body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(ts.to_string().as_bytes());
        mac.update(b".");
        mac.update(raw_body);
        format!("t={ts},v0={}", hex::encode(mac.finalize().into_bytes()))
    }

    fn allowlist_json(entries: &[(Uuid, &[&str])]) -> String {
        let mut map = serde_json::Map::new();
        for &(ws, aliases) in entries {
            map.insert(ws.to_string(), json!(aliases));
        }
        Value::Object(map).to_string()
    }

    struct TestWs {
        db: PgPool,
        workspace_id: Uuid,
        owner: Actor,
        agent: Actor,
    }

    impl TestWs {
        async fn new(db: &PgPool, name: &str) -> Self {
            let workspace_id: Uuid =
                sqlx::query_scalar("INSERT INTO workspaces(name) VALUES($1) RETURNING id")
                    .bind(name)
                    .fetch_one(db)
                    .await
                    .unwrap();
            let owner = make_actor(db, workspace_id, "Owner", true).await;
            let agent = make_actor(db, workspace_id, "Agent", false).await;
            Self {
                db: db.clone(),
                workspace_id,
                owner,
                agent,
            }
        }

        async fn create_sender(&self, channel: &str, address: &str, cred_ref: &str) -> Uuid {
            let key = Uuid::new_v4().to_string();
            let out = crate::crm::run(
                &self.db,
                &self.owner,
                "sender_save",
                json!({
                    "name": format!("Unipile {channel}"),
                    "channel": channel,
                    "address": address,
                    "provider": "unipile",
                    "credential_ref": cred_ref,
                    "enabled": false
                }),
                Some(&key),
            )
            .await
            .unwrap();
            out["id"].as_str().unwrap().parse().unwrap()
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

    #[test]
    fn config_fails_closed_enforces_allowlist_and_auth_and_redacts_secrets() {
        let ws1 = Uuid::new_v4();
        let ws2 = Uuid::new_v4();
        let valid_allowlist = allowlist_json(&[(ws1, &["env:UNIPILE_WS1_MAIL"])]);

        // Default disabled even when secrets, allowlist, or notify_url are present.
        let st_off = AccountStatusConfig::parse(
            Some("0"),
            None,
            Some(TEST_STATUS_SECRET),
            Some(TEST_STATUS_AUTH),
        )
        .unwrap();
        assert!(!st_off.is_active());
        let ha_off = HostedAuthConfig::parse(
            Some("false"),
            Some("https://comet.example.com/webhooks/unipile/hosted-auth"),
            Some(&valid_allowlist),
            None,
            Some(TEST_HOSTED_SECRET),
            Some(TEST_HOSTED_AUTH),
            None,
            DsnPolicy::ProductionHttpsOnly,
        )
        .unwrap();
        assert!(!ha_off.is_active());

        // Account status fails closed on startup without a valid >=16 byte secret.
        assert!(AccountStatusConfig::parse(Some("1"), None, None, None).is_err());
        assert!(AccountStatusConfig::parse(Some("1"), None, Some("too-short"), None).is_err());
        assert!(
            AccountStatusConfig::parse(Some("1"), None, Some("valid-len-with-\nnewline"), None)
                .is_err()
        );
        assert!(
            AccountStatusConfig::parse(Some("maybe"), None, Some(TEST_STATUS_SECRET), None)
                .is_err()
        );
        assert!(
            AccountStatusConfig::parse(Some("1"), Some("0"), Some(TEST_STATUS_SECRET), None)
                .is_err()
        );
        assert!(
            AccountStatusConfig::parse(Some("1"), Some("86401"), Some(TEST_STATUS_SECRET), None)
                .is_err()
        );

        // Hosted auth fails closed without notify_url, allowlist, OR explicit auth mechanism.
        assert!(
            HostedAuthConfig::parse(
                Some("1"),
                None,
                Some(&valid_allowlist),
                None,
                Some(TEST_HOSTED_SECRET),
                None,
                None,
                DsnPolicy::ProductionHttpsOnly,
            )
            .is_err()
        );
        assert!(
            HostedAuthConfig::parse(
                Some("1"),
                Some("https://comet.example.com/webhooks/unipile/hosted-auth"),
                None,
                None,
                Some(TEST_HOSTED_SECRET),
                None,
                None,
                DsnPolicy::ProductionHttpsOnly,
            )
            .is_err()
        );
        assert!(
            HostedAuthConfig::parse(
                Some("1"),
                Some("https://comet.example.com/webhooks/unipile/hosted-auth"),
                Some(&valid_allowlist),
                None,
                None,
                None,
                None,
                DsnPolicy::ProductionHttpsOnly,
            )
            .is_err()
        );
        // Conflicting route secret + alias signature mode is rejected.
        assert!(
            HostedAuthConfig::parse(
                Some("1"),
                Some("https://comet.example.com/webhooks/unipile/hosted-auth"),
                Some(&valid_allowlist),
                None,
                Some(TEST_HOSTED_SECRET),
                None,
                Some("1"),
                DsnPolicy::ProductionHttpsOnly,
            )
            .is_err()
        );

        // Allowlist rejects wildcards, non-UUID keys, non-UNIPILE aliases, suffix aliases, and shared aliases.
        for bad_allowlist in [
            r#"{"*":["env:UNIPILE_A"]}"#,
            &format!(r#"{{"{ws1}":["env:DATABASE_URL"]}}"#),
            &format!(r#"{{"{ws1}":["env:UNIPILE_A_API_KEY"]}}"#),
            &format!(r#"{{"{ws1}":["env:UNIPILE_SHARED"],"{ws2}":["env:UNIPILE_SHARED"]}}"#),
        ] {
            assert!(
                WorkspaceCredentialAllowlist::from_json(bad_allowlist).is_err(),
                "allowlist should reject {bad_allowlist}"
            );
        }

        // Notify URL validation rejects non-HTTPS, loopback in prod, IP literals, userinfo, query strings, wrong paths.
        for bad_prod in [
            "http://comet.example.com/webhooks/unipile/hosted-auth",
            "https://127.0.0.1:4317/webhooks/unipile/hosted-auth",
            "https://169.254.169.254/webhooks/unipile/hosted-auth",
            "https://user:pass@comet.example.com/webhooks/unipile/hosted-auth",
            "https://comet.example.com/webhooks/unipile/hosted-auth?token=leaked",
            "https://comet.example.com/webhooks/unipile/hosted-auth#frag",
            "https://comet.example.com/webhooks/unipile",
            "https://comet.example.com/arbitrary",
        ] {
            assert!(
                HostedAuthConfig::parse(
                    Some("1"),
                    Some(bad_prod),
                    Some(&valid_allowlist),
                    None,
                    Some(TEST_HOSTED_SECRET),
                    None,
                    None,
                    DsnPolicy::ProductionHttpsOnly,
                )
                .is_err(),
                "prod should reject {bad_prod}"
            );
        }
        for bad_loopback in [
            "https://evil.example.invalid/webhooks/unipile/hosted-auth",
            "http://evil.example.invalid/webhooks/unipile/hosted-auth",
            "http://127.0.0.1:4317/webhooks/unipile/hosted-auth?secret=1",
            "http://127.0.0.1:4317/other-path",
        ] {
            assert!(
                HostedAuthConfig::parse(
                    Some("1"),
                    Some(bad_loopback),
                    Some(&valid_allowlist),
                    None,
                    Some(TEST_HOSTED_SECRET),
                    None,
                    None,
                    DsnPolicy::LoopbackHttpOnly,
                )
                .is_err(),
                "loopback should reject {bad_loopback}"
            );
        }

        // Valid configs redact all secrets in Debug output.
        let cfg = AccountCallbacksConfig {
            account_status: AccountStatusConfig::parse(
                Some("1"),
                Some("120"),
                Some(TEST_STATUS_SECRET),
                Some(TEST_STATUS_AUTH),
            )
            .unwrap(),
            hosted_auth: HostedAuthConfig::parse(
                Some("true"),
                Some("https://comet.example.com/webhooks/unipile/hosted-auth"),
                Some(&valid_allowlist),
                Some("120"),
                Some(TEST_HOSTED_SECRET),
                Some(TEST_HOSTED_AUTH),
                None,
                DsnPolicy::ProductionHttpsOnly,
            )
            .unwrap(),
            dsn_policy: DsnPolicy::ProductionHttpsOnly,
        };
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains(TEST_STATUS_SECRET));
        assert!(!dbg.contains(TEST_STATUS_AUTH));
        assert!(!dbg.contains(TEST_HOSTED_SECRET));
        assert!(!dbg.contains(TEST_HOSTED_AUTH));
        assert!(dbg.contains("[REDACTED]"));

        // HostedAuthNotifyPayload redacts the state token (`name`) in Debug.
        let notify = HostedAuthNotifyPayload {
            status: "CREATION_SUCCESS".into(),
            account_id: "acc_1".into(),
            name: "uni_super_secret_state_token_value_1234567890".into(),
        };
        let notify_dbg = format!("{notify:?}");
        assert!(!notify_dbg.contains("uni_super_secret_state_token"));
        assert!(notify_dbg.contains("[REDACTED]"));
    }

    #[sqlx::test]
    async fn routes_fail_closed_when_disabled_and_enforce_dual_auth_without_downgrade(db: PgPool) {
        let http = loopback_http_client();

        // 1. Both routes return 503 when disabled.
        let disabled_srv = CallbackServer::start(
            db.clone(),
            AccountCallbacksConfig::disabled(DsnPolicy::LoopbackHttpOnly),
            Arc::new(|_| None),
        )
        .await;
        for path in [ACCOUNT_STATUS_PATH, HOSTED_AUTH_PATH] {
            let resp = http
                .post(disabled_srv.url(path))
                .body(r#"{"account_id":"acc_1","status":"OK"}"#)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
        }

        // 2. Separately authenticated dual-auth (HMAC + Unipile-Auth) enforces BOTH headers.
        let dummy_ws = Uuid::new_v4();
        let allowlist = allowlist_json(&[(dummy_ws, &["env:UNIPILE_DUMMY"])]);
        let cfg = AccountCallbacksConfig {
            account_status: AccountStatusConfig::parse(
                Some("1"),
                Some("300"),
                Some(TEST_STATUS_SECRET),
                Some(TEST_STATUS_AUTH),
            )
            .unwrap(),
            hosted_auth: HostedAuthConfig::parse(
                Some("1"),
                Some("http://127.0.0.1:4317/webhooks/unipile/hosted-auth"),
                Some(&allowlist),
                Some("300"),
                Some(TEST_HOSTED_SECRET),
                Some(TEST_HOSTED_AUTH),
                None,
                DsnPolicy::LoopbackHttpOnly,
            )
            .unwrap(),
            dsn_policy: DsnPolicy::LoopbackHttpOnly,
        };
        let srv = CallbackServer::start(db.clone(), cfg, Arc::new(|_| None)).await;
        let now = Utc::now().timestamp();
        let body = br#"{"AccountStatus":{"account_id":"acc_unknown","account_type":"LINKEDIN","message":"OK"}}"#;
        let valid_sig = sign(TEST_STATUS_SECRET, now, body);

        // Missing both headers -> 401.
        let r = http
            .post(srv.url(ACCOUNT_STATUS_PATH))
            .body(body.to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

        // Valid signature WITHOUT Unipile-Auth -> 401 (no downgrade).
        let r = http
            .post(srv.url(ACCOUNT_STATUS_PATH))
            .header("unipile-signature", &valid_sig)
            .body(body.to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

        // Valid Unipile-Auth WITHOUT signature -> 401 (no downgrade).
        let r = http
            .post(srv.url(ACCOUNT_STATUS_PATH))
            .header("unipile-auth", TEST_STATUS_AUTH)
            .body(body.to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

        // Wrong secret (such as inbound message webhook secret or hosted-auth secret) -> 401.
        for wrong in [OTHER_INBOUND_SECRET, TEST_HOSTED_SECRET] {
            let wrong_sig = sign(wrong, now, body);
            let r = http
                .post(srv.url(ACCOUNT_STATUS_PATH))
                .header("unipile-signature", &wrong_sig)
                .header("unipile-auth", TEST_STATUS_AUTH)
                .body(body.to_vec())
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        }

        // Tampered body -> 401.
        let r = http
            .post(srv.url(ACCOUNT_STATUS_PATH))
            .header("unipile-signature", &valid_sig)
            .header("unipile-auth", TEST_STATUS_AUTH)
            .body(b"{}".to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

        // Replayed timestamp outside skew window -> 401.
        let stale_sig = sign(TEST_STATUS_SECRET, now - 600, body);
        let r = http
            .post(srv.url(ACCOUNT_STATUS_PATH))
            .header("unipile-signature", &stale_sig)
            .header("unipile-auth", TEST_STATUS_AUTH)
            .body(body.to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

        // Extreme/malformed signature timestamps never panic -> 401.
        for bad_sig in [
            "t=-9223372036854775808,v0=0000000000000000000000000000000000000000000000000000000000000000",
            "t=9999999999999999999999999,v0=0000000000000000000000000000000000000000000000000000000000000000",
            "t=1700000000,v0=nothex",
        ] {
            let r = http
                .post(srv.url(ACCOUNT_STATUS_PATH))
                .header("unipile-signature", bad_sig)
                .header("unipile-auth", TEST_STATUS_AUTH)
                .body(body.to_vec())
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        }

        // Duplicate auth header -> 401.
        let r = http
            .post(srv.url(ACCOUNT_STATUS_PATH))
            .header("unipile-signature", &valid_sig)
            .header("unipile-auth", TEST_STATUS_AUTH)
            .header("unipile-auth", TEST_STATUS_AUTH)
            .body(body.to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

        // Oversized payload (> 256 KiB) -> 413 Payload Too Large.
        let big = vec![b'a'; MAX_BODY_BYTES + 1];
        let r = http
            .post(srv.url(ACCOUNT_STATUS_PATH))
            .body(big)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::PAYLOAD_TOO_LARGE);

        // NUL byte in authenticated body -> 400 Bad Request.
        let nul_body = b"{\"AccountStatus\":{\"account_id\":\"acc_1\0\",\"message\":\"OK\"}}";
        let nul_sig = sign(TEST_STATUS_SECRET, now, nul_body);
        let r = http
            .post(srv.url(ACCOUNT_STATUS_PATH))
            .header("unipile-signature", &nul_sig)
            .header("unipile-auth", TEST_STATUS_AUTH)
            .body(nul_body.to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);

        // Both valid headers on account-status -> 200 unmatched.
        let r = http
            .post(srv.url(ACCOUNT_STATUS_PATH))
            .header("unipile-signature", &valid_sig)
            .header("unipile-auth", TEST_STATUS_AUTH)
            .body(body.to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let payload: Value = r.json().await.unwrap();
        assert_eq!(payload, json!({"ok": true, "outcome": "unmatched"}));

        // Hosted auth route enforces BOTH configured auth headers and rejects account-status secret.
        let ha_body = br#"{"status":"CREATION_SUCCESS","account_id":"acc_1","name":"uni_0123456789abcdef0123456789abcdef"}"#;
        let ha_sig = sign(TEST_HOSTED_SECRET, now, ha_body);
        let r = http
            .post(srv.url(HOSTED_AUTH_PATH))
            .header("unipile-signature", &ha_sig)
            .body(ha_body.to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

        let wrong_ha_sig = sign(TEST_STATUS_SECRET, now, ha_body);
        let r = http
            .post(srv.url(HOSTED_AUTH_PATH))
            .header("unipile-signature", &wrong_ha_sig)
            .header("unipile-auth", TEST_HOSTED_AUTH)
            .body(ha_body.to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    }

    #[sqlx::test]
    async fn hosted_auth_loopback_connect_dedup_fail_reconnect_and_alias_signature(db: PgPool) {
        let provider = FakeProvider::start().await;
        provider.add_email_account(
            "acc_email_cb",
            "CREATION_SUCCESS",
            Some("desk@example.invalid"),
        );
        provider.add_linkedin_account(
            "acc_li_v2",
            "OK",
            Some("fictional-desk"),
            Some("ACoFictional1"),
        );
        let client = provider.client();

        let w1 = TestWs::new(&db, "Workspace One").await;
        let w2 = TestWs::new(&db, "Workspace Two").await;
        let email_sender = w1
            .create_sender("email", "desk@example.invalid", "env:UNIPILE_WS1_CB")
            .await;
        let li_sender = w1
            .create_sender("linkedin", "fictional-desk", "env:UNIPILE_WS1_CB")
            .await;

        let allowlist = allowlist_json(&[
            (w1.workspace_id, &["env:UNIPILE_WS1_CB"]),
            (w2.workspace_id, &["env:UNIPILE_WS2_CB"]),
        ]);
        let cfg = AccountCallbacksConfig {
            account_status: AccountStatusConfig::parse(
                Some("1"),
                Some("300"),
                Some(TEST_STATUS_SECRET),
                Some(TEST_STATUS_AUTH),
            )
            .unwrap(),
            hosted_auth: HostedAuthConfig::parse(
                Some("1"),
                Some("http://127.0.0.1:4317/webhooks/unipile/hosted-auth"),
                Some(&allowlist),
                Some("300"),
                None,
                Some(TEST_HOSTED_AUTH),
                Some("1"),
                DsnPolicy::LoopbackHttpOnly,
            )
            .unwrap(),
            dsn_policy: DsnPolicy::LoopbackHttpOnly,
        };
        let srv = CallbackServer::start(
            db.clone(),
            cfg,
            provider.env_lookup_for_aliases(&[
                ("UNIPILE_WS1_CB", Some(TEST_ALIAS_W1_SECRET)),
                ("UNIPILE_WS2_CB", Some(TEST_ALIAS_W2_SECRET)),
            ]),
        )
        .await;
        let http = loopback_http_client();
        let now = Utc::now().timestamp();

        let post_hosted = |secret: &str, payload: &Value| {
            let client = http.clone();
            let url = srv.url(HOSTED_AUTH_PATH);
            let raw = serde_json::to_vec(payload).unwrap();
            let sig = sign(secret, now, &raw);
            async move {
                let r = client
                    .post(url)
                    .header("unipile-signature", sig)
                    .header("unipile-auth", TEST_HOSTED_AUTH)
                    .body(raw)
                    .send()
                    .await
                    .unwrap();
                let st = r.status();
                let body: Value = r.json().await.unwrap();
                (st, body)
            }
        };

        // Start a connect session with validated loopback notify_url.
        let started = UnipileAccountService::start_connect(
            &db,
            &client,
            w1.workspace_id,
            w1.owner.id,
            email_sender,
            ConnectStartOptions {
                notify_url: Some(srv.url(HOSTED_AUTH_PATH)),
                ..ConnectStartOptions::default()
            },
        )
        .await
        .unwrap();
        let state_token = provider.last_hosted_state_token();
        assert!(state_token.len() >= 64);

        // Verify start_connect debug output redacts URL.
        let started_dbg = format!("{started:?}");
        assert!(!started_dbg.contains(&state_token));
        assert!(!started_dbg.contains(&started.url));

        {
            let st = provider.state.lock().unwrap();
            assert_eq!(st.hosted_link_requests.len(), 1);
            assert_eq!(st.hosted_link_requests[0]["name"], state_token);
            assert_eq!(
                st.hosted_link_requests[0]["notify_url"],
                srv.url(HOSTED_AUTH_PATH)
            );
        }

        // Wrong workspace alias signature (w2's secret for w1's session) is rejected BEFORE provider call!
        let (st, _) = post_hosted(
            TEST_ALIAS_W2_SECRET,
            &json!({
                "status": "CREATION_SUCCESS",
                "account_id": "acc_email_cb",
                "name": state_token
            }),
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        assert_eq!(provider.state.lock().unwrap().get_account_calls, 0);

        // Unknown / forged / low-entropy state tokens fail with 401 and make ZERO provider calls.
        for bad_name in [
            "short",
            "uni_ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
        ] {
            let (st, _) = post_hosted(
                TEST_ALIAS_W1_SECRET,
                &json!({
                    "status": "CREATION_SUCCESS",
                    "account_id": "acc_email_cb",
                    "name": bad_name
                }),
            )
            .await;
            assert_eq!(st, StatusCode::UNAUTHORIZED);
        }
        assert_eq!(provider.state.lock().unwrap().get_account_calls, 0);

        // Deliver Hosted Auth notify with SPOOFED workspace_id/tenant_id/sender_id in body.
        // Delegates to `UnipileAccountService::handle_signed_hosted_auth_notify`.
        let (st, body) = post_hosted(
            TEST_ALIAS_W1_SECRET,
            &json!({
                "status": "CREATION_SUCCESS",
                "account_id": "acc_email_cb",
                "name": state_token,
                "workspace_id": w2.workspace_id,
                "tenant_id": w2.workspace_id,
                "sender_id": Uuid::new_v4()
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, json!({"ok": true, "outcome": "processed"}));
        assert!(!body.to_string().contains(&w1.workspace_id.to_string()));
        assert!(!body.to_string().contains("acc_email_cb"));
        assert_eq!(provider.state.lock().unwrap().get_account_calls, 1);

        // Verify binding exists ONLY in w1, records verified_identity, and zero rows exist in w2.
        let bound: UnipileAccountRecord = sqlx::query_as(
            "SELECT * FROM unipile_accounts WHERE provider_account_id='acc_email_cb'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(bound.workspace_id, w1.workspace_id);
        assert_eq!(bound.sender_id, email_sender);
        assert_eq!(bound.status, "connecting");
        assert_eq!(
            bound.capabilities["verified_identity"],
            "desk@example.invalid"
        );
        let w2_count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM unipile_accounts WHERE workspace_id=$1")
                .bind(w2.workspace_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(w2_count, 0);

        // Verify callback dedup table never stored the raw state token.
        let cb_rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT dedup_key, outcome FROM unipile_account_callbacks WHERE callback_kind='hosted_auth'",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(cb_rows.len(), 1);
        assert!(!cb_rows[0].0.contains(&state_token));
        assert_eq!(cb_rows[0].1, "processed");

        // Unauthenticated retry of completed token still returns 401 (zero state oracle leak!).
        let (st, _) = post_hosted(
            TEST_ALIAS_W2_SECRET,
            &json!({
                "status": "CREATION_SUCCESS",
                "account_id": "acc_email_cb",
                "name": state_token
            }),
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);

        // Authenticated exact retry returns `duplicate` with ZERO extra HTTP calls.
        let (st, body) = post_hosted(
            TEST_ALIAS_W1_SECRET,
            &json!({
                "status": "CREATION_SUCCESS",
                "account_id": "acc_email_cb",
                "name": state_token
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, json!({"ok": true, "outcome": "duplicate"}));
        assert_eq!(provider.state.lock().unwrap().get_account_calls, 1);

        // Replaying consumed state_token with a DIFFERENT account_id returns 401.
        let (st, _) = post_hosted(
            TEST_ALIAS_W1_SECRET,
            &json!({
                "status": "CREATION_SUCCESS",
                "account_id": "acc_other_evil",
                "name": state_token
            }),
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        assert_eq!(provider.state.lock().unwrap().get_account_calls, 1);

        // Stale CREATION_FAIL for an already-completed session is ignored without touching the account.
        let (st, body) = post_hosted(
            TEST_ALIAS_W1_SECRET,
            &json!({
                "status": "CREATION_FAIL",
                "account_id": null,
                "name": state_token
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, json!({"ok": true, "outcome": "ignored"}));

        // AccountStatus OK transitions `connecting -> ok`; sender_list keeps live_senders = 0.
        let ok_body = br#"{"AccountStatus":{"account_id":"acc_email_cb","account_type":"GOOGLE_OAUTH","message":"OK"}}"#;
        let ok_resp = http
            .post(srv.url(ACCOUNT_STATUS_PATH))
            .header("unipile-signature", sign(TEST_STATUS_SECRET, now, ok_body))
            .header("unipile-auth", TEST_STATUS_AUTH)
            .body(ok_body.to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(ok_resp.status(), StatusCode::OK);
        assert_eq!(
            ok_resp.json::<Value>().await.unwrap(),
            json!({"ok": true, "outcome": "processed"})
        );
        let senders = crate::crm::run(&db, &w1.agent, "sender_list", json!({}), None)
            .await
            .unwrap();
        assert_eq!(senders["live_senders"], 0);
        assert_eq!(senders["external_delivery"], false);
        assert!(!senders.to_string().contains("acc_email_cb"));
        let email_entry = senders["senders"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == email_sender.to_string())
            .unwrap();
        assert_eq!(email_entry["connection_status"], "connected");
        assert_eq!(email_entry["account_ready"], true);
        assert_eq!(email_entry["ready_for_delivery"], false);

        // CREATION_FAIL cancels an open session cleanly and deduplicates retries.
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
        let fail_tok = provider.last_hosted_state_token();
        let (st, body) = post_hosted(
            TEST_ALIAS_W1_SECRET,
            &json!({"status": "CREATION_FAIL", "account_id": null, "name": fail_tok}),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, json!({"ok": true, "outcome": "failed"}));
        let (st, body) = post_hosted(
            TEST_ALIAS_W1_SECRET,
            &json!({"status": "CREATION_FAIL", "account_id": null, "name": fail_tok}),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, json!({"ok": true, "outcome": "duplicate"}));
        let (st, _) = post_hosted(
            TEST_ALIAS_W1_SECRET,
            &json!({"status": "CREATION_SUCCESS", "account_id": "acc_li_v2", "name": fail_tok}),
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);

        // v2 `account.add` envelope with `state` binds LinkedIn account cleanly and cancels superseded sessions.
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
        let li_tok_1 = provider.last_hosted_state_token();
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
        let li_tok_2 = provider.last_hosted_state_token();

        let (st, body) = post_hosted(
            TEST_ALIAS_W1_SECRET,
            &json!({
                "id": "evt_add_li_1",
                "type": "account.add",
                "account_id": "acc_li_v2",
                "state": li_tok_2,
                "payload": {"account": {"id": "acc_li_v2", "status": "running"}}
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, json!({"ok": true, "outcome": "processed"}));
        let (st, _) = post_hosted(
            TEST_ALIAS_W1_SECRET,
            &json!({"status": "CREATION_SUCCESS", "account_id": "acc_li_other", "name": li_tok_1}),
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);

        // Reconnect flow rejects mismatched target account id (409, zero HTTP calls) and succeeds on exact match.
        provider.add_email_account("acc_email_cb", "OK", Some("desk@example.invalid"));
        UnipileAccountService::start_reconnect(
            &db,
            &client,
            w1.workspace_id,
            w1.owner.id,
            email_sender,
            ReconnectStartOptions::default(),
        )
        .await
        .unwrap();
        let reconn_tok = provider.last_hosted_state_token();
        let calls_before = provider.state.lock().unwrap().get_account_calls;
        let (st, _) = post_hosted(
            TEST_ALIAS_W1_SECRET,
            &json!({"status": "RECONNECTED", "account_id": "acc_li_v2", "name": reconn_tok}),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert_eq!(
            provider.state.lock().unwrap().get_account_calls,
            calls_before
        );

        let (st, body) = post_hosted(
            TEST_ALIAS_W1_SECRET,
            &json!({"status": "RECONNECTED", "account_id": "acc_email_cb", "name": reconn_tok}),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, json!({"ok": true, "outcome": "processed"}));
    }

    #[sqlx::test]
    async fn hosted_auth_enforces_workspace_allowlist_identity_match_crossover_and_url_policy(
        db: PgPool,
    ) {
        let provider = FakeProvider::start().await;
        provider.add_email_account("acc_w1_owned", "OK", Some("a@example.invalid"));
        provider.add_email_account("acc_wrong_mailbox", "OK", Some("wrong@example.invalid"));
        provider.add_email_account("acc_no_mailbox", "OK", None);
        provider.add_linkedin_account("acc_li_wrong_ch", "OK", Some("li-b"), Some("ACoLiB"));
        provider.add_linkedin_account(
            "acc_li_wrong_slug",
            "OK",
            Some("someone-else"),
            Some("ACoOther"),
        );
        provider.add_email_account("acc_deleted_remote", "DELETED", Some("b@example.invalid"));
        provider.add_email_account("acc_transient_ok", "OK", Some("b@example.invalid"));
        let client = provider.client();

        let w1 = TestWs::new(&db, "Tenant A").await;
        let w2 = TestWs::new(&db, "Tenant B").await;
        let w1_sender = w1
            .create_sender("email", "a@example.invalid", "env:UNIPILE_TENANT_A")
            .await;
        let w2_sender = w2
            .create_sender("email", "b@example.invalid", "env:UNIPILE_TENANT_B")
            .await;
        let w2_stolen_alias_sender = w2
            .create_sender("email", "b2@example.invalid", "env:UNIPILE_TENANT_A")
            .await;

        // Owner `/api/command` rejects caller-supplied arbitrary callback/redirect URLs.
        let key1 = Uuid::new_v4().to_string();
        let err = crate::crm::run(
            &db,
            &w1.owner,
            "unipile_connect_start",
            json!({"sender_id": w1_sender, "notify_url": "https://evil.example/steal"}),
            Some(&key1),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("configured on the server"),
            "{err}"
        );

        let key2 = Uuid::new_v4().to_string();
        let err = crate::crm::run(
            &db,
            &w1.owner,
            "unipile_connect_start",
            json!({"sender_id": w1_sender, "success_redirect_url": "https://evil.example/phish"}),
            Some(&key2),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("configured on the server"),
            "{err}"
        );

        // Direct Rust API also refuses non-loopback / wrong-path / query-string notify_url in loopback mode.
        assert!(
            UnipileAccountService::start_connect(
                &db,
                &client,
                w1.workspace_id,
                w1.owner.id,
                w1_sender,
                ConnectStartOptions {
                    notify_url: Some("https://evil.example/webhooks/unipile/hosted-auth".into()),
                    ..ConnectStartOptions::default()
                },
            )
            .await
            .is_err()
        );

        let allowlist = allowlist_json(&[
            (w1.workspace_id, &["env:UNIPILE_TENANT_A"]),
            (w2.workspace_id, &["env:UNIPILE_TENANT_B"]),
        ]);
        let cfg = AccountCallbacksConfig {
            account_status: AccountStatusConfig::disabled(),
            hosted_auth: HostedAuthConfig::parse(
                Some("1"),
                Some("http://127.0.0.1:4317/webhooks/unipile/hosted-auth"),
                Some(&allowlist),
                Some("300"),
                Some(TEST_HOSTED_SECRET),
                Some(TEST_HOSTED_AUTH),
                None,
                DsnPolicy::LoopbackHttpOnly,
            )
            .unwrap(),
            dsn_policy: DsnPolicy::LoopbackHttpOnly,
        };
        let srv = CallbackServer::start(
            db.clone(),
            cfg,
            provider
                .env_lookup_for_aliases(&[("UNIPILE_TENANT_A", None), ("UNIPILE_TENANT_B", None)]),
        )
        .await;
        let http = loopback_http_client();
        let now = Utc::now().timestamp();

        let post_hosted = |payload: &Value| {
            let client = http.clone();
            let url = srv.url(HOSTED_AUTH_PATH);
            let raw = serde_json::to_vec(payload).unwrap();
            let sig = sign(TEST_HOSTED_SECRET, now, &raw);
            async move {
                let r = client
                    .post(url)
                    .header("unipile-signature", sig)
                    .header("unipile-auth", TEST_HOSTED_AUTH)
                    .body(raw)
                    .send()
                    .await
                    .unwrap();
                let st = r.status();
                let body: Value = r.json().await.unwrap();
                (st, body)
            }
        };

        // Cross-workspace credential alias theft (Tenant B pointing at env:UNIPILE_TENANT_A) fails closed
        // with ZERO provider calls!
        UnipileAccountService::start_connect(
            &db,
            &client,
            w2.workspace_id,
            w2.owner.id,
            w2_stolen_alias_sender,
            ConnectStartOptions::default(),
        )
        .await
        .unwrap();
        let stolen_tok = provider.last_hosted_state_token();
        let (st, _) = post_hosted(&json!({
            "status": "CREATION_SUCCESS",
            "account_id": "acc_w1_owned",
            "name": stolen_tok
        }))
        .await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert_eq!(provider.state.lock().unwrap().get_account_calls, 0);

        // Bind acc_w1_owned in Workspace 1.
        UnipileAccountService::start_connect(
            &db,
            &client,
            w1.workspace_id,
            w1.owner.id,
            w1_sender,
            ConnectStartOptions::default(),
        )
        .await
        .unwrap();
        let tok1 = provider.last_hosted_state_token();
        let (st, _) = post_hosted(&json!({
            "status": "CREATION_SUCCESS",
            "account_id": "acc_w1_owned",
            "name": tok1
        }))
        .await;
        assert_eq!(st, StatusCode::OK);

        // Start a session in Workspace 2 and attempt crossover / identity mismatch / spoofing attacks.
        UnipileAccountService::start_connect(
            &db,
            &client,
            w2.workspace_id,
            w2.owner.id,
            w2_sender,
            ConnectStartOptions::default(),
        )
        .await
        .unwrap();
        let tok2 = provider.last_hosted_state_token();

        // 1. Cross-workspace account claim -> 409 Conflict with ZERO HTTP calls.
        let calls_before = provider.state.lock().unwrap().get_account_calls;
        let (st, _) = post_hosted(&json!({
            "status": "CREATION_SUCCESS",
            "account_id": "acc_w1_owned",
            "name": tok2
        }))
        .await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert_eq!(
            provider.state.lock().unwrap().get_account_calls,
            calls_before
        );

        // 2. Mailbox email identity mismatch -> 409 Conflict.
        let (st, _) = post_hosted(&json!({
            "status": "CREATION_SUCCESS",
            "account_id": "acc_wrong_mailbox",
            "name": tok2
        }))
        .await;
        assert_eq!(st, StatusCode::CONFLICT);

        // 3. Missing mailbox identity in connection_params -> 409 Conflict (fail closed).
        let (st, _) = post_hosted(&json!({
            "status": "CREATION_SUCCESS",
            "account_id": "acc_no_mailbox",
            "name": tok2
        }))
        .await;
        assert_eq!(st, StatusCode::CONFLICT);

        // 4. Channel mismatch (LINKEDIN account for email sender) -> 409 Conflict.
        let (st, _) = post_hosted(&json!({
            "status": "CREATION_SUCCESS",
            "account_id": "acc_li_wrong_ch",
            "name": tok2
        }))
        .await;
        assert_eq!(st, StatusCode::CONFLICT);

        // 5. Forged non-existent account_id (provider returns 404) -> 409 Conflict.
        let (st, _) = post_hosted(&json!({
            "status": "CREATION_SUCCESS",
            "account_id": "acc_does_not_exist",
            "name": tok2
        }))
        .await;
        assert_eq!(st, StatusCode::CONFLICT);

        // 6. Provider returns a mismatched account ID -> 409 Conflict.
        provider.state.lock().unwrap().override_returned_id = Some("acc_different_id".into());
        let (st, _) = post_hosted(&json!({
            "status": "CREATION_SUCCESS",
            "account_id": "acc_transient_ok",
            "name": tok2
        }))
        .await;
        assert_eq!(st, StatusCode::CONFLICT);

        // 7. Remote account already DELETED -> 409 Conflict.
        let (st, _) = post_hosted(&json!({
            "status": "CREATION_SUCCESS",
            "account_id": "acc_deleted_remote",
            "name": tok2
        }))
        .await;
        assert_eq!(st, StatusCode::CONFLICT);

        // 8. Transient 503 during authoritative lookup returns 503 and preserves session for retry.
        provider.state.lock().unwrap().fail_get_once_503 = true;
        let (st, _) = post_hosted(&json!({
            "status": "CREATION_SUCCESS",
            "account_id": "acc_transient_ok",
            "name": tok2
        }))
        .await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);

        // Retry succeeds once provider recovers (matching mailbox b@example.invalid).
        let (st, body) = post_hosted(&json!({
            "status": "CREATION_SUCCESS",
            "account_id": "acc_transient_ok",
            "name": tok2
        }))
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, json!({"ok": true, "outcome": "processed"}));

        // 9. LinkedIn sender identity mismatch vs expired session check.
        let w2_li = w2
            .create_sender(
                "linkedin",
                "https://www.linkedin.com/in/li-b/",
                "env:UNIPILE_TENANT_B",
            )
            .await;
        let li_s = UnipileAccountService::start_connect(
            &db,
            &client,
            w2.workspace_id,
            w2.owner.id,
            w2_li,
            ConnectStartOptions::default(),
        )
        .await
        .unwrap();
        let li_tok = provider.last_hosted_state_token();

        // Wrong LinkedIn publicIdentifier -> 409 Conflict.
        let (st, _) = post_hosted(&json!({
            "status": "CREATION_SUCCESS",
            "account_id": "acc_li_wrong_slug",
            "name": li_tok
        }))
        .await;
        assert_eq!(st, StatusCode::CONFLICT);

        // Expired session fails closed with 401 and zero HTTP calls.
        sqlx::query(
            "UPDATE unipile_connect_sessions SET expires_at=now()-interval '1 minute' WHERE id=$1",
        )
        .bind(li_s.session_id)
        .execute(&db)
        .await
        .unwrap();
        let calls_before_exp = provider.state.lock().unwrap().get_account_calls;
        let (st, _) = post_hosted(&json!({
            "status": "CREATION_SUCCESS",
            "account_id": "acc_li_wrong_ch",
            "name": li_tok
        }))
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        assert_eq!(
            provider.state.lock().unwrap().get_account_calls,
            calls_before_exp
        );
    }

    #[sqlx::test]
    async fn account_status_dedup_out_of_order_channel_mismatch_and_disconnect_protection(
        db: PgPool,
    ) {
        let provider = FakeProvider::start().await;
        provider.add_email_account("acc_st_1", "OK", Some("desk@example.invalid"));
        provider.add_linkedin_account("acc_st_del", "OK", Some("desk-li"), Some("ACoDeskLi"));
        let client = provider.client();

        let w1 = TestWs::new(&db, "Status WS 1").await;
        let w2 = TestWs::new(&db, "Status WS 2").await;
        let email_sender = w1
            .create_sender("email", "desk@example.invalid", "env:UNIPILE_ST_WS1")
            .await;
        let li_sender = w1
            .create_sender("linkedin", "desk-li", "env:UNIPILE_ST_WS1")
            .await;

        let allowlist = allowlist_json(&[(w1.workspace_id, &["env:UNIPILE_ST_WS1"])]);
        let cfg = AccountCallbacksConfig {
            account_status: AccountStatusConfig::parse(
                Some("1"),
                Some("300"),
                Some(TEST_STATUS_SECRET),
                Some(TEST_STATUS_AUTH),
            )
            .unwrap(),
            hosted_auth: HostedAuthConfig::parse(
                Some("1"),
                Some("http://127.0.0.1:4317/webhooks/unipile/hosted-auth"),
                Some(&allowlist),
                Some("300"),
                Some(TEST_HOSTED_SECRET),
                Some(TEST_HOSTED_AUTH),
                None,
                DsnPolicy::LoopbackHttpOnly,
            )
            .unwrap(),
            dsn_policy: DsnPolicy::LoopbackHttpOnly,
        };
        let srv = CallbackServer::start(
            db.clone(),
            cfg,
            provider.env_lookup_for_aliases(&[("UNIPILE_ST_WS1", None)]),
        )
        .await;
        let http = loopback_http_client();
        let now = Utc::now();
        let ts_now = now.timestamp();

        let post_hosted = |payload: &Value| {
            let client = http.clone();
            let url = srv.url(HOSTED_AUTH_PATH);
            let raw = serde_json::to_vec(payload).unwrap();
            let sig = sign(TEST_HOSTED_SECRET, ts_now, &raw);
            async move {
                let r = client
                    .post(url)
                    .header("unipile-signature", sig)
                    .header("unipile-auth", TEST_HOSTED_AUTH)
                    .body(raw)
                    .send()
                    .await
                    .unwrap();
                let st = r.status();
                let body: Value = r.json().await.unwrap();
                (st, body)
            }
        };

        // Connect both accounts via the authenticated Hosted Auth callback route.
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
        let orig_state_token = provider.last_hosted_state_token();
        let (st, _) = post_hosted(&json!({
            "status": "CREATION_SUCCESS",
            "account_id": "acc_st_1",
            "name": orig_state_token
        }))
        .await;
        assert_eq!(st, StatusCode::OK);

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
        let li_state_token = provider.last_hosted_state_token();
        let (st, _) = post_hosted(&json!({
            "status": "CREATION_SUCCESS",
            "account_id": "acc_st_del",
            "name": li_state_token
        }))
        .await;
        assert_eq!(st, StatusCode::OK);

        let post_status = |raw: Vec<u8>, sig_ts: i64| {
            let client = http.clone();
            let url = srv.url(ACCOUNT_STATUS_PATH);
            async move {
                let r = client
                    .post(url)
                    .header("unipile-signature", sign(TEST_STATUS_SECRET, sig_ts, &raw))
                    .header("unipile-auth", TEST_STATUS_AUTH)
                    .body(raw)
                    .send()
                    .await
                    .unwrap();
                let st = r.status();
                let body: Value = r.json().await.unwrap();
                (st, body)
            }
        };

        // 1. Non-account messaging events are ignored and never mistaken for account status.
        let msg_v1 =
            br#"{"event":"message_received","account_id":"acc_st_1","message":"CREDENTIALS"}"#;
        let (st, body) = post_status(msg_v1.to_vec(), ts_now).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, json!({"ok": true, "outcome": "ignored"}));
        let (st, body) = post_status(msg_v1.to_vec(), ts_now).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, json!({"ok": true, "outcome": "duplicate"}));

        let msg_v2 = br#"{"id":"evt_msg_1","account_id":"acc_st_1","type":"message.new","payload":{"text":"DELETED"}}"#;
        let (st, body) = post_status(msg_v2.to_vec(), ts_now).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, json!({"ok": true, "outcome": "ignored"}));

        let status_now: String = sqlx::query_scalar(
            "SELECT status FROM unipile_accounts WHERE provider_account_id='acc_st_1'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(status_now, "ok");

        // 2. Late CREATION_SUCCESS on an already-ok account is ignored as stale.
        let late_create = br#"{"AccountStatus":{"account_id":"acc_st_1","account_type":"GOOGLE_OAUTH","message":"CREATION_SUCCESS"}}"#;
        let (st, body) = post_status(late_create.to_vec(), ts_now).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, json!({"ok": true, "outcome": "ignored"}));
        let status_now: String = sqlx::query_scalar(
            "SELECT status FROM unipile_accounts WHERE provider_account_id='acc_st_1'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(status_now, "ok");

        // 3. Channel mismatch (LINKEDIN on an email account) is ignored and emits mismatch audit event.
        let bad_channel = br#"{"AccountStatus":{"account_id":"acc_st_1","account_type":"LINKEDIN","message":"CREDENTIALS"}}"#;
        let (st, body) = post_status(bad_channel.to_vec(), ts_now).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, json!({"ok": true, "outcome": "ignored"}));
        let mismatch_events: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM events WHERE workspace_id=$1 AND kind='unipile.account_status_mismatch'",
        )
        .bind(w1.workspace_id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(mismatch_events, 1);

        // 4. Official v1 nested AccountStatus CREDENTIALS (with spoofed workspace_id) updates w1 only,
        //    and retries deduplicate cleanly.
        let cred_v1 = serde_json::to_vec(&json!({
            "workspace_id": w2.workspace_id,
            "tenant_id": w2.workspace_id,
            "AccountStatus": {
                "account_id": "acc_st_1",
                "account_type": "GOOGLE_OAUTH",
                "message": "CREDENTIALS"
            }
        }))
        .unwrap();
        let (st, body) = post_status(cred_v1.clone(), ts_now).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, json!({"ok": true, "outcome": "processed"}));
        let (st, body) = post_status(cred_v1.clone(), ts_now).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, json!({"ok": true, "outcome": "duplicate"}));
        let (st, body) = post_status(cred_v1.clone(), ts_now + 1).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, json!({"ok": true, "outcome": "duplicate"}));

        let status_events_w1: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM events WHERE workspace_id=$1 AND kind='unipile.account_status_changed'",
        )
        .bind(w1.workspace_id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(status_events_w1, 1);
        let events_w2: i64 =
            sqlx::query_scalar("SELECT count(*) FROM events WHERE workspace_id=$1")
                .bind(w2.workspace_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(events_w2, 0);

        // 5. v2 `account.status.running` with timestamp T2 recovers account to `ok`;
        //    an out-of-order older event (T1 < T2) is rejected as stale.
        let t2 = now + ChronoDuration::seconds(10);
        let t1 = now - ChronoDuration::seconds(30);
        let run_v2 = serde_json::to_vec(&json!({
            "id": "evt_v2_run_1",
            "created_at": t2.to_rfc3339(),
            "account_id": "acc_st_1",
            "account_provider": "GOOGLE_OAUTH",
            "type": "account.status.running",
            "payload": {"timestamp": t2.to_rfc3339()}
        }))
        .unwrap();
        let (st, body) = post_status(run_v2.clone(), ts_now).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, json!({"ok": true, "outcome": "processed"}));
        let (st, body) = post_status(run_v2, ts_now + 2).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, json!({"ok": true, "outcome": "duplicate"}));

        let old_disc_v2 = serde_json::to_vec(&json!({
            "id": "evt_v2_old_disc",
            "created_at": t1.to_rfc3339(),
            "account_id": "acc_st_1",
            "account_provider": "GOOGLE_OAUTH",
            "type": "account.status.disconnected",
            "payload": {"timestamp": t1.to_rfc3339()}
        }))
        .unwrap();
        let (st, body) = post_status(old_disc_v2, ts_now).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, json!({"ok": true, "outcome": "ignored"}));
        let status_now: String = sqlx::query_scalar(
            "SELECT status FROM unipile_accounts WHERE provider_account_id='acc_st_1'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(status_now, "ok");

        // 6. Legitimate recurrence: timeless Unipile-Auth-only server accepts a NEW CREDENTIALS event
        //    after recovery and deduplicates its immediate retry.
        let auth_only_cfg = AccountCallbacksConfig {
            account_status: AccountStatusConfig::parse(
                Some("1"),
                Some("300"),
                None,
                Some(TEST_STATUS_AUTH),
            )
            .unwrap(),
            hosted_auth: HostedAuthConfig::disabled(),
            dsn_policy: DsnPolicy::LoopbackHttpOnly,
        };
        let auth_only_srv =
            CallbackServer::start(db.clone(), auth_only_cfg, Arc::new(|_| None)).await;
        let raw_cred = br#"{"AccountStatus":{"account_id":"acc_st_1","account_type":"GOOGLE_OAUTH","message":"CREDENTIALS"}}"#;
        let r1 = http
            .post(auth_only_srv.url(ACCOUNT_STATUS_PATH))
            .header("unipile-auth", TEST_STATUS_AUTH)
            .body(raw_cred.to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(
            r1.json::<Value>().await.unwrap(),
            json!({"ok": true, "outcome": "processed"})
        );
        let r2 = http
            .post(auth_only_srv.url(ACCOUNT_STATUS_PATH))
            .header("unipile-auth", TEST_STATUS_AUTH)
            .body(raw_cred.to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(
            r2.json::<Value>().await.unwrap(),
            json!({"ok": true, "outcome": "duplicate"})
        );

        // 7. Explicit owner disconnect: open sessions are cancelled, retried original Hosted Auth
        //    callback stays duplicate, and stale AccountStatus webhooks can NEVER re-enable!
        UnipileAccountService::start_reconnect(
            &db,
            &client,
            w1.workspace_id,
            w1.owner.id,
            email_sender,
            ReconnectStartOptions::default(),
        )
        .await
        .unwrap();
        let pending_reconn_tok = provider.last_hosted_state_token();

        let disc = UnipileAccountService::disconnect_account(
            &db,
            None,
            w1.workspace_id,
            w1.owner.id,
            email_sender,
            false,
            false,
        )
        .await
        .unwrap();
        assert!(disc.disconnected_at.is_some());
        assert_eq!(disc.status, "disconnected");

        let (st, _) = post_hosted(&json!({
            "status": "RECONNECTED",
            "account_id": "acc_st_1",
            "name": pending_reconn_tok
        }))
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);

        let (st, body) = post_hosted(&json!({
            "status": "CREATION_SUCCESS",
            "account_id": "acc_st_1",
            "name": orig_state_token
        }))
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, json!({"ok": true, "outcome": "duplicate"}));

        let t_future = now + ChronoDuration::seconds(120);
        for payload in [
            json!({"AccountStatus":{"account_id":"acc_st_1","account_type":"GOOGLE_OAUTH","message":"OK"}}),
            json!({"AccountStatus":{"account_id":"acc_st_1","account_type":"GOOGLE_OAUTH","message":"RECONNECTED"}}),
            json!({"AccountStatus":{"account_id":"acc_st_1","account_type":"GOOGLE_OAUTH","message":"SYNC_SUCCESS"}}),
            json!({
                "id": "evt_try_reenable",
                "created_at": t_future.to_rfc3339(),
                "account_id": "acc_st_1",
                "account_provider": "GOOGLE_OAUTH",
                "type": "account.status.running",
                "payload": {"timestamp": t_future.to_rfc3339()}
            }),
        ] {
            let raw = serde_json::to_vec(&payload).unwrap();
            let (st, body) = post_status(raw, ts_now).await;
            assert_eq!(st, StatusCode::OK);
            assert_eq!(body, json!({"ok": true, "outcome": "ignored"}));
        }
        let after_disc: UnipileAccountRecord =
            sqlx::query_as("SELECT * FROM unipile_accounts WHERE provider_account_id='acc_st_1'")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(after_disc.status, "disconnected");
        assert!(after_disc.disconnected_at.is_some());

        // 8. Remote `account.remove` / `DELETED` marks active LinkedIn account deleted,
        //    sets disconnected_at, cancels open reconnect sessions, and cannot be undone by OK.
        UnipileAccountService::start_reconnect(
            &db,
            &client,
            w1.workspace_id,
            w1.owner.id,
            li_sender,
            ReconnectStartOptions::default(),
        )
        .await
        .unwrap();
        let li_reconn_tok = provider.last_hosted_state_token();

        let del_v2 = serde_json::to_vec(&json!({
            "id": "evt_li_del_1",
            "created_at": t_future.to_rfc3339(),
            "account_id": "acc_st_del",
            "account_provider": "LINKEDIN",
            "type": "account.remove",
            "payload": {}
        }))
        .unwrap();
        let (st, body) = post_status(del_v2, ts_now).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, json!({"ok": true, "outcome": "processed"}));

        let li_rec: UnipileAccountRecord =
            sqlx::query_as("SELECT * FROM unipile_accounts WHERE provider_account_id='acc_st_del'")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(li_rec.status, "deleted");
        assert!(li_rec.disconnected_at.is_some());

        let (st, _) = post_hosted(&json!({
            "status": "RECONNECTED",
            "account_id": "acc_st_del",
            "name": li_reconn_tok
        }))
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);

        let revive = serde_json::to_vec(&json!({
            "id": "evt_li_revive",
            "created_at": (t_future + ChronoDuration::seconds(30)).to_rfc3339(),
            "account_id": "acc_st_del",
            "account_provider": "LINKEDIN",
            "type": "account.status.running",
            "payload": {}
        }))
        .unwrap();
        let (st, body) = post_status(revive, ts_now).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, json!({"ok": true, "outcome": "ignored"}));
        let li_rec_after: UnipileAccountRecord =
            sqlx::query_as("SELECT * FROM unipile_accounts WHERE provider_account_id='acc_st_del'")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(li_rec_after.status, "deleted");
        assert!(li_rec_after.disconnected_at.is_some());
    }

    #[tokio::test]
    async fn hosted_auth_redirect_html_renders_harksome_branding_and_strict_headers() {
        let cases = [
            (
                StatusCode::OK,
                json!({"ok": true, "outcome": "processed"}),
                "Account Connected",
            ),
            (
                StatusCode::OK,
                json!({"ok": true, "outcome": "duplicate"}),
                "Already Connected",
            ),
            (
                StatusCode::OK,
                json!({"ok": false, "outcome": "failed"}),
                "Connection Not Completed",
            ),
            (
                StatusCode::OK,
                json!({"ok": true, "outcome": "other"}),
                "Connection Updated",
            ),
            (
                StatusCode::UNAUTHORIZED,
                json!({"ok": false}),
                "Verification Failed",
            ),
            (
                StatusCode::CONFLICT,
                json!({"ok": false}),
                "Account Binding Rejected",
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"ok": false}),
                "Temporarily Unavailable",
            ),
            (
                StatusCode::BAD_REQUEST,
                json!({"ok": false}),
                "Connection Error",
            ),
        ];
        for (status, body, expected_heading) in cases {
            let resp = into_redirect_response(CallbackResponse { status, body }, true);
            assert_eq!(resp.status(), status);
            assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");
            assert_eq!(resp.headers()[header::REFERRER_POLICY], "no-referrer");
            assert_eq!(resp.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
            let csp = resp.headers()[header::CONTENT_SECURITY_POLICY]
                .to_str()
                .unwrap()
                .to_owned();
            assert!(csp.contains("default-src 'none'"));
            assert!(csp.contains("img-src 'self'"));
            assert!(csp.contains("font-src 'self'"));
            assert!(csp.contains("frame-ancestors 'none'"));
            assert!(csp.contains("form-action 'none'"));
            assert!(!csp.contains("script-src"));
            let html = String::from_utf8(
                axum::body::to_bytes(resp.into_body(), 65_536)
                    .await
                    .unwrap()
                    .to_vec(),
            )
            .unwrap();
            assert!(html.contains(&format!("<title>{expected_heading} · Harksome</title>")));
            assert!(html.contains("/brand/lockup.svg"));
            assert!(html.contains("/brand/public-sans.woff2"));
            assert!(html.contains("#FF542B"));
            assert!(html.contains("#171719"));
            assert!(html.contains("Harksome"));
            assert!(!html.contains("Comet"));
        }
    }
}

#[cfg(test)]
#[path = "account_callbacks_v2_test.rs"]
mod v2_tests;
