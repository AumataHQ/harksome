// Maintain the existing transport error type for callers and retry classification.
#![allow(clippy::result_large_err)]
//! Unipile API v2 HTTP transport for account lifecycle (`GET /v2/accounts/{id}`,
//! `GET /v2/accounts`, `DELETE /v2/accounts/{id}`, `POST /v2/auth/link`), authoritative provider
//! identity and scope normalization (`linkedin`, `google`, `outlook`, `imap`), and V2 Hosted Auth
//! callback (`state` / `external_id` -> `name`) mapping.
//!
//! Security boundaries:
//! - Production V2 requests only target `https://api.unipile.com` (enforced by `UnipileConfig` /
//!   `UnipileClient::new`) with redirects disabled.
//! - Account retrieval uses `GET /v2/accounts/{id}` directly (no extra provider calls).
//! - Authoritative provider identity comes strictly from `account.user_id` (exact mailbox address
//!   for `google`/`outlook`/`imap`; exact `ACo`/`ACw` provider id for `linkedin`) and NEVER falls
//!   back to unverified display `name`.

use anyhow::{Result, anyhow, bail, ensure};
use chrono::{DateTime, SecondsFormat, Utc};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use super::{
    DeleteAccountOutcome, HostedAuthLinkRequest, HostedAuthLinkResponse, HttpOpKind,
    ProviderCallError, RemoteAccount, RemoteAccountList, RemoteAccountSource, UnipileClient,
    classify_http_error, classify_transport_error, encode_path_segment, parse_json_response,
    truncate_detail, validate_callback_url,
};

const MAX_STATE_TOKEN_BYTES: usize = 200;

/// Official Unipile V2 Account object (`GET /v2/accounts/{account_id}` and `GET /v2/accounts`).
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct V2Account {
    #[serde(default)]
    pub object: Option<String>,
    pub id: String,
    #[serde(default)]
    pub application_id: Option<String>,
    #[serde(default)]
    pub account_scope_id: Option<String>,
    pub provider: String,
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub is_locked: bool,
    #[serde(default)]
    pub oauth_scope: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub metadata: V2AccountMetadata,
    #[serde(default)]
    pub initial_sync: Option<V2InitialSync>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct V2AccountMetadata {
    #[serde(default)]
    pub connection_method: Option<String>,
    #[serde(default)]
    pub v1_account_id: Option<String>,
    #[serde(default)]
    pub v1_instance_port: Option<Value>,
    #[serde(default)]
    pub products_connection_status: BTreeMap<String, String>,
    #[serde(default)]
    pub products_display_names: BTreeMap<String, String>,
    #[serde(default)]
    pub custom_data: BTreeMap<String, String>,
    #[serde(default)]
    pub auto_proxy_country: Option<String>,
    #[serde(default)]
    pub allow_country_fallback: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct V2InitialSync {
    pub status: String,
    #[serde(default)]
    pub started_at: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
struct V2ListAccountsResponse {
    #[serde(default)]
    data: Vec<V2Account>,
    #[serde(default)]
    has_more: bool,
}

#[derive(Clone, Debug, Deserialize)]
struct V2RemoveAccountResponse {
    #[serde(default)]
    success: Option<bool>,
}

/// Query filters supported by `GET /v2/accounts`.
#[allow(dead_code)]
#[derive(Clone, Debug, Default)]
pub struct V2ListAccountsQuery {
    pub account_scope_id: Option<String>,
    pub status: Option<String>,
    pub provider: Option<String>,
    pub search: Option<String>,
    pub offset: Option<u64>,
    pub limit: Option<u32>,
}

/// V2 `POST /v2/auth/link` provider selector: either a wildcard/single string (e.g. `"*:EMAILS"`,
/// `"linkedin"`) or a list of lowercase provider names (e.g. `["google", "outlook", "imap"]`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum V2AuthProviders {
    Single(String),
    List(Vec<String>),
}

/// Native V2 request contract for `POST /v2/auth/link`.
/// Enforces Unipile's mutually exclusive create (`providers`) vs reconnect (`account_id`) schema.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub enum V2AuthLinkTarget {
    Create {
        providers: V2AuthProviders,
        account_scope_id: Option<String>,
    },
    Reconnect {
        account_id: String,
    },
}

#[allow(dead_code)]
#[derive(Clone)]
pub struct V2CreateAuthLinkRequest {
    pub target: V2AuthLinkTarget,
    pub expires_on: String,
    pub redirect_uri: String,
    pub state: Option<String>,
    pub domain: Option<String>,
    pub config: Option<Value>,
}

impl fmt::Debug for V2CreateAuthLinkRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("V2CreateAuthLinkRequest")
            .field("target", &self.target)
            .field("expires_on", &self.expires_on)
            .field("redirect_uri", &self.redirect_uri)
            .field("state", &self.state.as_ref().map(|_| "[REDACTED]"))
            .field("domain", &self.domain)
            .field("config", &self.config.as_ref().map(|_| "[CONFIG]"))
            .finish()
    }
}

/// Evaluated OAuth permission summary for Google and Outlook accounts in Unipile V2.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct V2OAuthScopeSummary {
    pub evaluated: bool,
    pub scopes: Vec<String>,
    pub can_send_email: bool,
    pub can_read_email: bool,
    pub can_list_senders: bool,
    pub has_identity_scope: bool,
    pub missing_send_scopes: Vec<String>,
}

/// Normalized Hosted Auth completion callback mapped from Unipile V2 webhook events
/// (`account.add` / `account.reconnect`), V2 `redirect_uri` query params, or flat callbacks
/// carrying `state` / `external_id` into Comet's existing `name` / `state` session token contract.
#[allow(dead_code)]
#[derive(Clone)]
pub struct MappedV2HostedCallback {
    /// V1-compatible lifecycle status (`"CREATION_SUCCESS"`, `"RECONNECTED"`, `"CREATION_FAIL"`).
    pub status: String,
    /// Unipile account ID (`acc_...`), present on success and optional on failure.
    pub account_id: Option<String>,
    /// Single-use session correlation token mapped from V2 `state` / `external_id` / `name`.
    pub name: String,
    /// Normalized uppercase provider type (e.g. `"LINKEDIN"`, `"GOOGLE"`, `"OUTLOOK"`, `"IMAP"`).
    pub provider_type: Option<String>,
    /// Optional Unipile Scope ID (`scope_...`) reported on the event.
    pub account_scope_id: Option<String>,
    /// Optional Unipile event ID (`evt_...`) for webhook deduplication.
    pub event_id: Option<String>,
    /// Normalized `RemoteAccount` when the V2 webhook embeds `payload.account`.
    pub account: Option<RemoteAccount>,
    /// Optional V2 error code (`error_type`) on failed redirects/events.
    pub error_type: Option<String>,
    /// Optional V2 error description (`error_detail` / `error_title`) on failed redirects/events.
    pub error_detail: Option<String>,
}

impl fmt::Debug for MappedV2HostedCallback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MappedV2HostedCallback")
            .field("status", &self.status)
            .field("account_id", &self.account_id)
            .field("name", &"[REDACTED]")
            .field("provider_type", &self.provider_type)
            .field("account_scope_id", &self.account_scope_id)
            .field("event_id", &self.event_id)
            .field("has_account", &self.account.is_some())
            .field("error_type", &self.error_type)
            .field("error_detail", &self.error_detail)
            .finish()
    }
}

#[allow(dead_code)]
impl MappedV2HostedCallback {
    /// Alias accessor for the mapped correlation token (`state` == `name`).
    pub fn state(&self) -> &str {
        &self.name
    }

    /// Return `(status, account_id, name)` ready for `HostedAuthNotifyPayload` construction.
    pub fn to_notify_fields(&self) -> Result<(String, String, String)> {
        let account_id = self
            .account_id
            .clone()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| anyhow!("V2 hosted callback is missing account_id"))?;
        Ok((self.status.clone(), account_id, self.name.clone()))
    }
}

// ---------------------------------------------------------------------------
// Hosted Auth Link (`POST /v2/auth/link`)
// ---------------------------------------------------------------------------

/// Translate Comet's existing `HostedAuthLinkRequest` into Unipile V2 `POST /v2/auth/link`.
pub async fn create_hosted_auth_link(
    client: &UnipileClient,
    req: &HostedAuthLinkRequest,
) -> Result<HostedAuthLinkResponse, ProviderCallError> {
    let v2_req = translate_hosted_auth_request(client, req)?;
    create_auth_link(client, &v2_req).await
}

/// Execute a native V2 `POST /v2/auth/link` request.
pub async fn create_auth_link(
    client: &UnipileClient,
    req: &V2CreateAuthLinkRequest,
) -> Result<HostedAuthLinkResponse, ProviderCallError> {
    let expires_on = normalize_v2_expires_on(&req.expires_on)?;
    let redirect_uri =
        validate_callback_url("redirect_uri", &req.redirect_uri, client.config().policy())
            .map_err(|e| invalid_param_err(&e.to_string()))?
            .to_string();

    let mut body = Map::new();
    body.insert("expires_on".into(), Value::String(expires_on));
    body.insert("redirect_uri".into(), Value::String(redirect_uri));

    if let Some(raw_state) = req.state.as_deref() {
        let state =
            validate_state_token(raw_state).map_err(|e| invalid_param_err(&e.to_string()))?;
        body.insert("state".into(), Value::String(state.to_owned()));
    }
    if let Some(domain) = req
        .domain
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if domain.contains('/')
            || domain.contains('?')
            || domain.bytes().any(|b| b <= 0x20 || b == 0x7f)
        {
            return Err(invalid_param_err("Invalid V2 Hosted Auth custom domain"));
        }
        body.insert("domain".into(), Value::String(domain.to_owned()));
    }
    if let Some(cfg) = &req.config {
        if !cfg.is_object() {
            return Err(invalid_param_err(
                "V2 Hosted Auth config must be a JSON object",
            ));
        }
        body.insert("config".into(), cfg.clone());
    }

    match &req.target {
        V2AuthLinkTarget::Create {
            providers,
            account_scope_id,
        } => {
            let normalized_providers = validate_v2_auth_providers(providers)?;
            body.insert(
                "providers".into(),
                serde_json::to_value(normalized_providers)
                    .map_err(|e| invalid_param_err(&e.to_string()))?,
            );
            let effective_scope = account_scope_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| client.config().account_scope_id());
            if let Some(scope) = effective_scope {
                if let Some(configured) = client.config().account_scope_id()
                    && configured != scope
                {
                    return Err(ProviderCallError::Permanent {
                        http_status: 403,
                        code: "api/scope_mismatch".into(),
                        detail:
                            "Requested account_scope_id does not match the configured workspace scope"
                                .into(),
                        req_id: None,
                    });
                }
                body.insert("account_scope_id".into(), Value::String(scope.to_owned()));
            }
        }
        V2AuthLinkTarget::Reconnect { account_id } => {
            let trimmed = validate_account_id(account_id)?;
            body.insert("account_id".into(), Value::String(trimmed.to_owned()));
        }
    }

    let resp = client
        .http()
        .post(client.endpoint("/v2/auth/link"))
        .json(&Value::Object(body))
        .send()
        .await
        .map_err(|e| classify_transport_error(e, HttpOpKind::Write))?;
    parse_json_response(resp, HttpOpKind::Write).await
}

fn translate_hosted_auth_request(
    client: &UnipileClient,
    req: &HostedAuthLinkRequest,
) -> Result<V2CreateAuthLinkRequest, ProviderCallError> {
    let redirect_raw = req
        .success_redirect_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            req.failure_redirect_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .ok_or_else(|| {
            invalid_param_err(
                "Unipile V2 Hosted Auth requires redirect_uri (configure success_redirect_url / COMET_UNIPILE_HOSTED_AUTH_SUCCESS_REDIRECT_URL)",
            )
        })?;

    let state = {
        let trimmed = req.name.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(
                validate_state_token(trimmed)
                    .map_err(|e| invalid_param_err(&e.to_string()))?
                    .to_owned(),
            )
        }
    };

    let target = match req.flow_type.trim().to_ascii_lowercase().as_str() {
        "create" => {
            if req
                .reconnect_account
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            {
                return Err(invalid_param_err(
                    "V2 Hosted Auth create link must not specify reconnect_account/account_id",
                ));
            }
            let raw_providers = req
                .providers
                .as_deref()
                .filter(|p| !p.is_empty())
                .ok_or_else(|| {
                    invalid_param_err("V2 Hosted Auth create link requires non-empty providers")
                })?;
            let providers = map_hosted_providers_to_v2(raw_providers)?;
            V2AuthLinkTarget::Create {
                providers,
                account_scope_id: client.config().account_scope_id().map(str::to_owned),
            }
        }
        "reconnect" => {
            if req.providers.as_ref().is_some_and(|p| !p.is_empty()) {
                return Err(invalid_param_err(
                    "V2 Hosted Auth reconnect link must omit providers",
                ));
            }
            let account_id = req.reconnect_account.as_deref().ok_or_else(|| {
                invalid_param_err("V2 Hosted Auth reconnect link requires reconnect_account")
            })?;
            let validated = validate_account_id(account_id)?;
            V2AuthLinkTarget::Reconnect {
                account_id: validated.to_owned(),
            }
        }
        other => {
            return Err(invalid_param_err(&format!(
                "Unsupported Hosted Auth flow_type '{other}' (expected 'create' or 'reconnect')"
            )));
        }
    };

    Ok(V2CreateAuthLinkRequest {
        target,
        expires_on: req.expires_on.clone(),
        redirect_uri: redirect_raw.to_owned(),
        state,
        domain: None,
        config: None,
    })
}

/// Map V1 or V2 provider names (e.g. `GOOGLE`, `OUTLOOK`, `MAIL`, `LINKEDIN`, `imap`) to
/// Unipile V2 `POST /v2/auth/link` provider selectors.
pub fn map_hosted_providers_to_v2(
    providers: &[String],
) -> Result<V2AuthProviders, ProviderCallError> {
    if providers.is_empty() {
        return Err(invalid_param_err("providers must not be empty"));
    }
    if providers.len() == 1 {
        let raw = providers[0].trim();
        if let Some(wildcard) = normalize_v2_wildcard_selector(raw) {
            return Ok(V2AuthProviders::Single(wildcard.to_owned()));
        }
    }
    let mut out = Vec::with_capacity(providers.len());
    for raw in providers {
        let mapped = map_single_provider_to_v2(raw)?;
        if !out.iter().any(|existing: &String| existing == mapped) {
            out.push(mapped.to_owned());
        }
    }
    Ok(V2AuthProviders::List(out))
}

fn validate_v2_auth_providers(
    providers: &V2AuthProviders,
) -> Result<V2AuthProviders, ProviderCallError> {
    match providers {
        V2AuthProviders::Single(raw) => {
            let trimmed = raw.trim();
            if let Some(wildcard) = normalize_v2_wildcard_selector(trimmed) {
                return Ok(V2AuthProviders::Single(wildcard.to_owned()));
            }
            Ok(V2AuthProviders::Single(
                map_single_provider_to_v2(trimmed)?.to_owned(),
            ))
        }
        V2AuthProviders::List(items) => map_hosted_providers_to_v2(items),
    }
}

fn normalize_v2_wildcard_selector(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "*" => Some("*"),
        "*:EMAILS" => Some("*:EMAILS"),
        "*:CALENDAR" => Some("*:CALENDAR"),
        "*:MESSAGING" => Some("*:MESSAGING"),
        "*:SOCIAL" => Some("*:SOCIAL"),
        _ => None,
    }
}

fn map_single_provider_to_v2(raw: &str) -> Result<&'static str, ProviderCallError> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "LINKEDIN" => Ok("linkedin"),
        "GOOGLE" | "GOOGLE_OAUTH" | "GMAIL" => Ok("google"),
        "OUTLOOK" | "MICROSOFT" => Ok("outlook"),
        "MAIL" | "IMAP" | "MESSAGING_MAIL" => Ok("imap"),
        "WHATSAPP" => Ok("whatsapp"),
        "TELEGRAM" => Ok("telegram"),
        "INSTAGRAM" => Ok("instagram"),
        "FACEBOOK" => Ok("facebook"),
        "GOOGLE_MESSAGES" => Ok("google_messages"),
        "MOCK" => Ok("mock"),
        other => Err(invalid_param_err(&format!(
            "Unsupported Unipile V2 provider '{other}'"
        ))),
    }
}

fn normalize_v2_expires_on(raw: &str) -> Result<String, ProviderCallError> {
    let trimmed = raw.trim();
    let parsed = DateTime::parse_from_rfc3339(trimmed).map_err(|_| {
        invalid_param_err("expires_on must be a valid RFC3339 / ISO 8601 UTC timestamp")
    })?;
    Ok(parsed
        .with_timezone(&Utc)
        .to_rfc3339_opts(SecondsFormat::Millis, true))
}

// ---------------------------------------------------------------------------
// Account Get / List / Disconnect (`GET/DELETE /v2/accounts...`)
// ---------------------------------------------------------------------------

/// Fetch a single account via `GET /v2/accounts/{account_id}`, enforce configured scope isolation,
/// and normalize directly into Comet's existing `RemoteAccount` with zero extra provider calls.
pub async fn get_account(
    client: &UnipileClient,
    provider_account_id: &str,
) -> Result<RemoteAccount, ProviderCallError> {
    let account_id = validate_account_id(provider_account_id)?;
    let encoded = encode_path_segment(account_id);
    let resp = client
        .http()
        .get(client.endpoint(&format!("/v2/accounts/{encoded}")))
        .send()
        .await
        .map_err(|e| classify_transport_error(e, HttpOpKind::Read))?;
    let account: V2Account = parse_json_response(resp, HttpOpKind::Read).await?;

    if let Some(expected_scope) = client.config().account_scope_id()
        && account.account_scope_id.as_deref() != Some(expected_scope)
    {
        return Err(ProviderCallError::Permanent {
            http_status: 403,
            code: "api/scope_mismatch".into(),
            detail: "Remote Unipile V2 account does not belong to the configured workspace scope"
                .into(),
            req_id: None,
        });
    }

    Ok(normalize_v2_account(&account))
}

/// List accounts via `GET /v2/accounts` with V2 offset/limit pagination adapted to Comet's
/// existing `RemoteAccountList { items, cursor }`.
pub async fn list_accounts(
    client: &UnipileClient,
    limit: u32,
    cursor: Option<&str>,
) -> Result<RemoteAccountList, ProviderCallError> {
    let offset = parse_v2_offset_cursor(cursor)?;
    let query = V2ListAccountsQuery {
        account_scope_id: client.config().account_scope_id().map(str::to_owned),
        offset,
        limit: Some(limit.clamp(1, 250)),
        ..V2ListAccountsQuery::default()
    };
    list_accounts_filtered(client, &query).await
}

/// List accounts via `GET /v2/accounts` with explicit V2 filter parameters.
pub async fn list_accounts_filtered(
    client: &UnipileClient,
    query: &V2ListAccountsQuery,
) -> Result<RemoteAccountList, ProviderCallError> {
    let effective_scope = match (
        client.config().account_scope_id(),
        query
            .account_scope_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    ) {
        (Some(configured), Some(requested)) if configured != requested => {
            return Err(ProviderCallError::Permanent {
                http_status: 403,
                code: "api/scope_mismatch".into(),
                detail: "Requested account_scope_id does not match the configured workspace scope"
                    .into(),
                req_id: None,
            });
        }
        (Some(configured), _) => Some(configured.to_owned()),
        (None, Some(requested)) => Some(requested.to_owned()),
        (None, None) => None,
    };

    let limit = query.limit.unwrap_or(20).clamp(1, 250);
    let mut params: Vec<(&str, String)> = vec![("limit", limit.to_string())];
    if let Some(offset) = query.offset {
        params.push(("offset", offset.to_string()));
    }
    if let Some(scope) = &effective_scope {
        params.push(("account_scope_id", scope.clone()));
    }
    if let Some(status) = query
        .status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        params.push(("status", status.to_ascii_lowercase()));
    }
    if let Some(provider) = query
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let mapped = map_single_provider_to_v2(provider)?;
        params.push(("provider", mapped.to_owned()));
    }
    if let Some(search) = query
        .search
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        params.push(("search", search.to_owned()));
    }

    let resp = client
        .http()
        .get(client.endpoint("/v2/accounts"))
        .query(&params)
        .send()
        .await
        .map_err(|e| classify_transport_error(e, HttpOpKind::Read))?;
    let parsed: V2ListAccountsResponse = parse_json_response(resp, HttpOpKind::Read).await?;

    let start_offset = query.offset.unwrap_or(0);
    let returned_count = parsed.data.len() as u64;
    let items: Vec<RemoteAccount> = parsed
        .data
        .iter()
        .filter(|acct| match effective_scope.as_deref() {
            None => true,
            Some("none") => acct.account_scope_id.is_none(),
            Some(scope) => acct.account_scope_id.as_deref() == Some(scope),
        })
        .map(normalize_v2_account)
        .collect();

    let next_cursor = if parsed.has_more {
        Some(
            start_offset
                .saturating_add(returned_count.max(1))
                .to_string(),
        )
    } else {
        None
    };

    Ok(RemoteAccountList {
        items,
        cursor: next_cursor,
    })
}

/// Remove an account via `DELETE /v2/accounts/{account_id}`.
/// Per Unipile V2 OpenAPI, `removeAccount` accepts no query params and returns `{"success": true}`
/// (or HTTP 404 when already absent).
pub async fn delete_account(
    client: &UnipileClient,
    provider_account_id: &str,
) -> Result<DeleteAccountOutcome, ProviderCallError> {
    let account_id = validate_account_id(provider_account_id)?;
    let encoded = encode_path_segment(account_id);
    let resp = client
        .http()
        .delete(client.endpoint(&format!("/v2/accounts/{encoded}")))
        .send()
        .await
        .map_err(|e| classify_transport_error(e, HttpOpKind::Write))?;
    let status = resp.status();
    if status.is_redirection() {
        return Err(ProviderCallError::Permanent {
            http_status: status.as_u16(),
            code: "http/unexpected_redirect".into(),
            detail: "Unipile client refuses redirects to protect API credentials".into(),
            req_id: None,
        });
    }
    if status == StatusCode::NOT_FOUND {
        return Ok(DeleteAccountOutcome::AlreadyAbsent);
    }
    if status == StatusCode::NO_CONTENT {
        return Ok(DeleteAccountOutcome::Deleted);
    }
    if !status.is_success() {
        return Err(classify_http_error(resp, HttpOpKind::Write).await);
    }

    let req_id = resp
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let body = resp
        .bytes()
        .await
        .map_err(|e| classify_transport_error(e, HttpOpKind::Write))?;
    if body.is_empty() {
        return Ok(DeleteAccountOutcome::Deleted);
    }
    let parsed: V2RemoveAccountResponse =
        serde_json::from_slice(&body).map_err(|e| ProviderCallError::Uncertain {
            http_status: Some(status.as_u16()),
            code: "provider/malformed_success_response".into(),
            detail: truncate_detail(&format!(
                "V2 deleteAccount 2xx response could not be parsed: {e}"
            )),
            req_id: req_id.clone(),
        })?;
    match parsed.success {
        Some(true) => Ok(DeleteAccountOutcome::Deleted),
        Some(false) => Err(ProviderCallError::Uncertain {
            http_status: Some(status.as_u16()),
            code: "provider/delete_not_confirmed".into(),
            detail: "Unipile V2 removeAccount returned success=false".into(),
            req_id,
        }),
        None => Err(ProviderCallError::Uncertain {
            http_status: Some(status.as_u16()),
            code: "provider/malformed_success_response".into(),
            detail: "Unipile V2 removeAccount 2xx response omitted required 'success' field".into(),
            req_id,
        }),
    }
}

// ---------------------------------------------------------------------------
// Normalization to Existing `RemoteAccount` & Authoritative Identity / Scopes
// ---------------------------------------------------------------------------

/// Map a Unipile V2 provider slug (`linkedin`, `google`, `outlook`, `imap`, ...) to Comet's
/// existing uppercase `RemoteAccount.account_type` convention.
pub fn normalize_v2_provider_type(provider: &str) -> String {
    match provider.trim().to_ascii_lowercase().as_str() {
        "google" | "google_oauth" => "GOOGLE".to_owned(),
        "outlook" | "microsoft" => "OUTLOOK".to_owned(),
        "imap" => "IMAP".to_owned(),
        "linkedin" => "LINKEDIN".to_owned(),
        other => other.to_ascii_uppercase(),
    }
}

/// Parse V2 OAuth scopes (`oauth_scope` may be comma-separated per OpenAPI or whitespace-separated)
/// into a deterministic sorted deduplicated list.
pub fn parse_oauth_scopes(raw: Option<&str>) -> Vec<String> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    let mut set = BTreeSet::new();
    for token in raw.split(|c: char| c == ',' || c.is_ascii_whitespace()) {
        let trimmed = token.trim();
        if !trimmed.is_empty() {
            set.insert(trimmed.to_owned());
        }
    }
    set.into_iter().collect()
}

/// Evaluate granted OAuth scopes for `google` and `outlook` against official Unipile V2
/// `oauth-permissions` requirements.
pub fn evaluate_oauth_scopes(provider: &str, raw: Option<&str>) -> V2OAuthScopeSummary {
    let scopes = parse_oauth_scopes(raw);
    let lower_provider = provider.trim().to_ascii_lowercase();
    if scopes.is_empty() || !matches!(lower_provider.as_str(), "google" | "outlook") {
        return V2OAuthScopeSummary {
            evaluated: false,
            scopes,
            ..V2OAuthScopeSummary::default()
        };
    }

    match lower_provider.as_str() {
        "google" => {
            let short: BTreeSet<String> = scopes
                .iter()
                .map(|s| {
                    let lower = s.to_ascii_lowercase();
                    lower
                        .strip_prefix("https://www.googleapis.com/auth/")
                        .unwrap_or(&lower)
                        .to_owned()
                })
                .collect();
            let has = |name: &str| short.contains(name);
            let has_full_mail = has("https://mail.google.com/") || has("https://mail.google.com");
            let can_send_email =
                has_full_mail || has("gmail.modify") || has("gmail.compose") || has("gmail.send");
            let can_read_email = has_full_mail || has("gmail.modify") || has("gmail.readonly");
            let can_list_senders = has_full_mail
                || has("gmail.modify")
                || has("gmail.readonly")
                || has("gmail.settings.basic");
            let has_identity_scope =
                has("email") || has("openid") || has("userinfo.email") || has("userinfo.profile");
            let missing_send_scopes = if can_send_email {
                Vec::new()
            } else {
                vec!["gmail.send|gmail.compose|gmail.modify".to_owned()]
            };
            V2OAuthScopeSummary {
                evaluated: true,
                scopes,
                can_send_email,
                can_read_email,
                can_list_senders,
                has_identity_scope,
                missing_send_scopes,
            }
        }
        "outlook" => {
            let short: BTreeSet<String> = scopes
                .iter()
                .map(|s| {
                    let lower = s.to_ascii_lowercase();
                    lower
                        .strip_prefix("https://graph.microsoft.com/")
                        .unwrap_or(&lower)
                        .to_owned()
                })
                .collect();
            let has = |name: &str| short.contains(name);
            let has_mail_send = has("mail.send");
            let has_mail_rw = has("mail.readwrite");
            let can_send_email = has_mail_send && has_mail_rw;
            let can_read_email = has_mail_rw || has("mail.read");
            let has_identity_scope = has("user.read") || has("email") || has("openid");
            let can_list_senders = has("user.read");
            let mut missing_send_scopes = Vec::new();
            if !has_mail_send {
                missing_send_scopes.push("Mail.Send".to_owned());
            }
            if !has_mail_rw {
                missing_send_scopes.push("Mail.ReadWrite".to_owned());
            }
            V2OAuthScopeSummary {
                evaluated: true,
                scopes,
                can_send_email,
                can_read_email,
                can_list_senders,
                has_identity_scope,
                missing_send_scopes,
            }
        }
        _ => V2OAuthScopeSummary {
            evaluated: false,
            scopes,
            ..V2OAuthScopeSummary::default()
        },
    }
}

/// Normalize a Unipile V2 `Account` directly into Comet's existing `RemoteAccount` shape so
/// `verify_remote_account_identity` and `normalize_remote_account` work identically across V1
/// and V2 with zero extra API calls.
pub fn normalize_v2_account(account: &V2Account) -> RemoteAccount {
    let provider_lower = account.provider.trim().to_ascii_lowercase();
    let account_type = normalize_v2_provider_type(&account.provider);
    let (normalized_status, sources) = normalize_v2_status_and_sources(account, &provider_lower);
    let oauth_summary = evaluate_oauth_scopes(&provider_lower, account.oauth_scope.as_deref());

    let mut conn = Map::new();
    let mut identity_source = "unverified";

    match provider_lower.as_str() {
        "linkedin" => {
            let mut im = Map::new();
            let user_id = account.user_id.trim();
            if !user_id.is_empty() {
                im.insert("id".into(), Value::String(user_id.to_owned()));
                im.insert("provider_id".into(), Value::String(user_id.to_owned()));
                identity_source = "account.user_id";
            }

            // Map running LinkedIn products from `metadata.products_connection_status` into
            // `im.premiumFeatures` so InMail capability is surfaced accurately without extra calls.
            let mut premium_features: Vec<String> = Vec::new();
            for (product, status) in &account.metadata.products_connection_status {
                if status.trim().eq_ignore_ascii_case("running") {
                    let norm_prod = product.trim().to_ascii_lowercase();
                    if matches!(
                        norm_prod.as_str(),
                        "premium" | "sales_navigator" | "recruiter" | "inmail"
                    ) && !premium_features.contains(&norm_prod)
                    {
                        premium_features.push(norm_prod);
                    }
                }
            }
            im.insert("premiumFeatures".into(), json!(premium_features));
            conn.insert("im".into(), Value::Object(im));
        }
        "google" | "outlook" | "imap" => {
            let mut mail = Map::new();
            let user_id = account.user_id.trim();
            if !user_id.is_empty() {
                mail.insert("id".into(), Value::String(user_id.to_owned()));
            }

            // Authoritative mailbox identity comes strictly from `account.user_id`; never promote
            // unverified display `account.name`.
            if is_valid_email_str(user_id) {
                let email = user_id.to_ascii_lowercase();
                identity_source = "account.user_id";
                mail.insert("username".into(), Value::String(email.clone()));
                mail.insert("email".into(), Value::String(email));
            }

            conn.insert("mail".into(), Value::Object(mail));
        }
        _ => {}
    }

    let mut v2_meta = Map::new();
    v2_meta.insert("api_version".into(), json!("v2"));
    v2_meta.insert("provider".into(), json!(provider_lower));
    v2_meta.insert("application_id".into(), json!(account.application_id));
    v2_meta.insert("user_id".into(), json!(account.user_id.trim()));
    v2_meta.insert("account_scope_id".into(), json!(account.account_scope_id));
    v2_meta.insert("status".into(), json!(account.status.trim()));
    v2_meta.insert("is_locked".into(), json!(account.is_locked));
    v2_meta.insert("identity_source".into(), json!(identity_source));
    v2_meta.insert("oauth_scope_raw".into(), json!(account.oauth_scope));
    v2_meta.insert("oauth_scopes".into(), json!(oauth_summary.scopes));
    v2_meta.insert(
        "oauth_capabilities".into(),
        json!({
            "evaluated": oauth_summary.evaluated,
            "can_send_email": oauth_summary.can_send_email,
            "can_read_email": oauth_summary.can_read_email,
            "can_list_senders": oauth_summary.can_list_senders,
            "has_identity_scope": oauth_summary.has_identity_scope,
            "missing_send_scopes": oauth_summary.missing_send_scopes,
        }),
    );
    if !account.metadata.products_connection_status.is_empty() {
        v2_meta.insert(
            "products_connection_status".into(),
            json!(account.metadata.products_connection_status),
        );
    }
    if let Some(method) = &account.metadata.connection_method {
        v2_meta.insert("connection_method".into(), json!(method));
    }
    if let Some(v1_id) = &account.metadata.v1_account_id {
        v2_meta.insert("v1_account_id".into(), json!(v1_id));
    }
    if let Some(sync) = &account.initial_sync {
        v2_meta.insert("initial_sync".into(), json!(sync));
    }
    conn.insert("v2".into(), Value::Object(v2_meta));

    RemoteAccount {
        id: account.id.trim().to_owned(),
        account_type,
        name: account
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        status: Some(normalized_status),
        sources,
        connection_params: Value::Object(conn),
    }
}

fn normalize_v2_status_and_sources(
    account: &V2Account,
    provider_lower: &str,
) -> (String, Vec<RemoteAccountSource>) {
    if account.is_locked {
        return (
            "LOCKED".to_owned(),
            vec![RemoteAccountSource {
                id: Some(format!("{}:lock", account.id.trim())),
                status: Some("LOCKED".to_owned()),
            }],
        );
    }

    let top = map_v2_account_status(&account.status);
    if account.metadata.products_connection_status.is_empty() {
        return (
            top.clone(),
            vec![RemoteAccountSource {
                id: Some(format!("{}:{}", account.id.trim(), provider_lower)),
                status: Some(top),
            }],
        );
    }

    let mut product_sources: Vec<(u8, String, String)> = account
        .metadata
        .products_connection_status
        .iter()
        .map(|(product, st)| {
            let mapped = map_v2_product_status(st);
            let rank = status_severity_rank(&mapped);
            (rank, product.clone(), mapped)
        })
        .collect();
    // Put highest-severity statuses first so `normalize_remote_account`'s `raw_status`
    // (`sources.first()`) accurately reflects non-OK states on degraded/partial accounts.
    product_sources.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let sources = product_sources
        .into_iter()
        .map(|(_, product, status)| RemoteAccountSource {
            id: Some(product),
            status: Some(status),
        })
        .collect();
    (top, sources)
}

fn map_v2_account_status(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "running" | "ok" => "OK".to_owned(),
        "disconnected" => "CREDENTIALS".to_owned(),
        "errored" | "error" => "ERROR".to_owned(),
        "partial" => "CREDENTIALS".to_owned(),
        "degraded" => "STOPPED".to_owned(),
        "locked" | "restricted" | "suspended" => "LOCKED".to_owned(),
        "deleted" => "DELETED".to_owned(),
        "" => "CONNECTING".to_owned(),
        other => other.to_ascii_uppercase(),
    }
}

fn map_v2_product_status(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "running" | "ok" => "OK".to_owned(),
        "disconnected" => "CREDENTIALS".to_owned(),
        "errored" | "error" => "ERROR".to_owned(),
        other => other.to_ascii_uppercase(),
    }
}

fn status_severity_rank(mapped_status: &str) -> u8 {
    match mapped_status {
        "DELETED" => 0,
        "LOCKED" | "RESTRICTED" | "SUSPENDED" => 1,
        "CREDENTIALS" | "INVALID_CREDENTIALS" | "CHECKPOINT" => 2,
        "ERROR" | "STOPPED" => 3,
        "DISCONNECTED" => 4,
        "OK" => 5,
        _ => 6,
    }
}

fn is_valid_email_str(s: &str) -> bool {
    let parts: Vec<_> = s.split('@').collect();
    parts.len() == 2
        && !parts[0].is_empty()
        && parts[1].contains('.')
        && !parts[1].starts_with('.')
        && !parts[1].ends_with('.')
        && s.len() <= 320
        && !s.chars().any(char::is_whitespace)
        && !s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

// ---------------------------------------------------------------------------
// V2 Hosted Auth Callback Mapping (`state` / `external_id` -> existing `name` / `state`)
// ---------------------------------------------------------------------------

/// Extract the single-use correlation token from a V2 Hosted Auth callback JSON object,
/// checking V2 `state` and `external_id` alongside existing `name` in `payload` and root.
#[allow(dead_code)]
pub fn extract_v2_callback_state(raw: &Value) -> Option<&str> {
    let root = raw.as_object()?;
    let payload = root.get("payload").and_then(Value::as_object);
    let candidates = [
        payload.and_then(|p| p.get("state")),
        root.get("state"),
        payload.and_then(|p| p.get("external_id")),
        root.get("external_id"),
        payload.and_then(|p| p.get("name")),
        root.get("name"),
    ];
    candidates
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .find(|s| validate_state_token(s).is_ok())
}

/// Map a Unipile V2 Hosted Auth webhook event (`account.add`, `account.reconnect`, or failure)
/// or flat callback carrying `state` / `external_id` into Comet's existing `name` / `state`
/// callback fields.
#[allow(dead_code)]
pub fn map_v2_hosted_callback_json(raw: &Value) -> Result<MappedV2HostedCallback> {
    let root = raw
        .as_object()
        .ok_or_else(|| anyhow!("V2 hosted callback payload must be a JSON object"))?;
    let name = extract_v2_callback_state(raw)
        .ok_or_else(|| {
            anyhow!("V2 hosted callback is missing a valid state/external_id/name token")
        })?
        .to_owned();
    let event_id =
        opt_clean_str(root.get("id"), 200).or_else(|| opt_clean_str(root.get("event_id"), 200));
    let top_scope = opt_clean_str(root.get("account_scope_id"), 128);

    if let (Some(event_type), Some(payload)) = (
        opt_clean_str(root.get("type"), 100),
        root.get("payload").and_then(Value::as_object),
    ) {
        let lower = event_type.to_ascii_lowercase();
        let status = match lower.as_str() {
            "account.add" => "CREATION_SUCCESS".to_owned(),
            "account.reconnect" => "RECONNECTED".to_owned(),
            "account.add.failed" | "account.reconnect.failed" => "CREATION_FAIL".to_owned(),
            other => bail!("Unsupported V2 hosted callback event type '{other}'"),
        };

        let embedded_v2 = payload
            .get("account")
            .filter(|v| v.is_object())
            .and_then(|v| serde_json::from_value::<V2Account>(v.clone()).ok());
        let embedded_remote = embedded_v2.as_ref().map(normalize_v2_account);

        let account_id = opt_clean_str(root.get("account_id"), 200)
            .or_else(|| opt_clean_str(payload.get("account_id"), 200))
            .or_else(|| embedded_remote.as_ref().map(|a| a.id.clone()));
        if status != "CREATION_FAIL" {
            ensure!(
                account_id.is_some(),
                "V2 hosted callback success event is missing account_id"
            );
        }

        let provider_type = opt_clean_str(root.get("account_provider"), 64)
            .or_else(|| opt_clean_str(payload.get("provider"), 64))
            .map(|p| normalize_v2_provider_type(&p))
            .or_else(|| embedded_remote.as_ref().map(|a| a.account_type.clone()));
        let account_scope_id = top_scope
            .or_else(|| opt_clean_str(payload.get("account_scope_id"), 128))
            .or_else(|| {
                embedded_v2
                    .as_ref()
                    .and_then(|a| a.account_scope_id.clone())
            });
        let error_type = opt_clean_str(payload.get("error_type"), 128)
            .or_else(|| opt_clean_str(payload.get("error"), 128));
        let error_detail = opt_clean_str(payload.get("error_detail"), 512)
            .or_else(|| opt_clean_str(payload.get("error_title"), 256))
            .or_else(|| opt_clean_str(payload.get("detail"), 512));

        return Ok(MappedV2HostedCallback {
            status,
            account_id,
            name,
            provider_type,
            account_scope_id,
            event_id,
            account: embedded_remote,
            error_type,
            error_detail,
        });
    }

    // Flat callback carrying `status`, `account_id`, and `state` / `external_id` / `name`.
    let raw_status = opt_clean_str(root.get("status"), 64)
        .ok_or_else(|| anyhow!("V2 hosted callback is missing status or event type"))?
        .to_ascii_uppercase();
    let status = match raw_status.as_str() {
        "CREATION_SUCCESS" | "RECONNECTED" | "OK" => raw_status,
        "CREATION_FAIL" | "RECONNECT_FAIL" | "FAILED" | "ERROR" | "CANCELLED" => {
            "CREATION_FAIL".to_owned()
        }
        other => bail!("Unsupported V2 hosted callback status '{other}'"),
    };
    let account_id = opt_clean_str(root.get("account_id"), 200);
    if status != "CREATION_FAIL" {
        ensure!(
            account_id.is_some(),
            "V2 hosted callback is missing account_id"
        );
    }
    let provider_type = opt_clean_str(root.get("provider"), 64)
        .or_else(|| opt_clean_str(root.get("account_provider"), 64))
        .or_else(|| opt_clean_str(root.get("account_type"), 64))
        .map(|p| normalize_v2_provider_type(&p));

    Ok(MappedV2HostedCallback {
        status,
        account_id,
        name,
        provider_type,
        account_scope_id: top_scope,
        event_id,
        account: None,
        error_type: opt_clean_str(root.get("error_type"), 128),
        error_detail: opt_clean_str(root.get("error_detail"), 512)
            .or_else(|| opt_clean_str(root.get("error_title"), 256)),
    })
}

/// Map a Unipile V2 Hosted Auth `redirect_uri` query string (`?account_id=...&provider=...&state=...`
/// or `?error_type=...&error_title=...&state=...`, plus `external_id` alias) into Comet's existing
/// `name` / `state` callback representation.
#[allow(dead_code)]
pub fn map_v2_hosted_redirect_query(raw_query: &str) -> Result<MappedV2HostedCallback> {
    let query = raw_query
        .trim()
        .strip_prefix('?')
        .unwrap_or(raw_query.trim());
    let mut params: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        let key = k.trim().to_owned();
        let val = v.trim().to_owned();
        if key.is_empty() {
            continue;
        }
        ensure!(
            !val.bytes().any(|b| b < 0x20 || b == 0x7f),
            "V2 hosted redirect query contains invalid control characters"
        );
        if let Some(prev) = params.get(&key) {
            ensure!(
                prev == &val,
                "Conflicting duplicate query parameter '{key}' in V2 hosted redirect"
            );
        } else {
            params.insert(key, val);
        }
    }

    let state = params
        .get("state")
        .or_else(|| params.get("external_id"))
        .or_else(|| params.get("name"))
        .ok_or_else(|| anyhow!("V2 hosted redirect query is missing state/external_id/name"))?;
    let name = validate_state_token(state)?.to_owned();

    let error_type = params.get("error_type").filter(|s| !s.is_empty()).cloned();
    let error_title = params.get("error_title").filter(|s| !s.is_empty()).cloned();
    let error_detail = params
        .get("error_detail")
        .filter(|s| !s.is_empty())
        .cloned()
        .or(error_title);

    let account_id = params.get("account_id").filter(|s| !s.is_empty()).cloned();
    let provider_type = params
        .get("provider")
        .filter(|s| !s.is_empty())
        .map(|p| normalize_v2_provider_type(p));

    if error_type.is_some() || error_detail.is_some() {
        return Ok(MappedV2HostedCallback {
            status: "CREATION_FAIL".to_owned(),
            account_id,
            name,
            provider_type,
            account_scope_id: None,
            event_id: None,
            account: None,
            error_type,
            error_detail,
        });
    }

    let account_id =
        account_id.ok_or_else(|| anyhow!("V2 hosted redirect query is missing account_id"))?;
    let status = match params
        .get("flow")
        .or_else(|| params.get("flow_type"))
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("reconnect") => "RECONNECTED".to_owned(),
        _ => "CREATION_SUCCESS".to_owned(),
    };

    Ok(MappedV2HostedCallback {
        status,
        account_id: Some(account_id),
        name,
        provider_type,
        account_scope_id: None,
        event_id: None,
        account: None,
        error_type: None,
        error_detail: None,
    })
}

// ---------------------------------------------------------------------------
// Input validation helpers
// ---------------------------------------------------------------------------

fn parse_v2_offset_cursor(cursor: Option<&str>) -> Result<Option<u64>, ProviderCallError> {
    let Some(raw) = cursor.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let numeric = raw.strip_prefix("offset:").unwrap_or(raw);
    numeric.parse::<u64>().map(Some).map_err(|_| {
        invalid_param_err("Unipile V2 list_accounts cursor must be a non-negative integer offset")
    })
}

fn validate_account_id(raw: &str) -> Result<&str, ProviderCallError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 200
        || matches!(trimmed, "." | "..")
        || trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f)
    {
        return Err(invalid_param_err("Invalid Unipile V2 account_id"));
    }
    Ok(trimmed)
}

fn validate_state_token(raw: &str) -> Result<&str> {
    let trimmed = raw.trim();
    ensure!(
        !trimmed.is_empty()
            && trimmed.len() <= MAX_STATE_TOKEN_BYTES
            && !trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f),
        "Invalid Hosted Auth state token"
    );
    Ok(trimmed)
}

fn opt_clean_str(val: Option<&Value>, max_len: usize) -> Option<String> {
    let s = val?.as_str()?.trim();
    if s.is_empty() || s.len() > max_len || s.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    Some(s.to_owned())
}

fn invalid_param_err(detail: &str) -> ProviderCallError {
    ProviderCallError::Permanent {
        http_status: 400,
        code: "api/invalid_parameters".into(),
        detail: truncate_detail(detail),
        req_id: None,
    }
}
