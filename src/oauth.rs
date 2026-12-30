//! Interoperable MCP OAuth 2.1 resource discovery and authorization server endpoints.
//!
//! Security invariants:
//! - Canonical issuer and resource URLs are derived strictly from the validated `domain`
//!   argument (`RAILWAY_PUBLIC_DOMAIN`), never from `Host` or forwarded request headers.
//! - Zero outbound network calls: external client metadata URLs (`client_id` as URL,
//!   `logo_uri`, `jwks_uri`, etc.) are never fetched or rendered.
//! - Authorization code flow requires S256 PKCE and registered `redirect_uri` matching
//!   (exact match for HTTPS; loopback HTTP ignores port per RFC 8252 §7.3 while matching
//!   scheme, host, and path, and binding the exact requested URI to the authorization code).
//! - Consent requires an authenticated human owner/admin browser session from `crate::login`,
//!   same-origin `Origin` + `Sec-Fetch-Site` enforcement, server-resolved workspace membership,
//!   and a single-use session- and workspace-bound CSRF challenge. Only existing enabled
//!   non-human, non-system, non-linked actors in the chosen workspace may be authorized.
//! - Scopes (`mcp:read`, `mcp:write`) can only narrow access and never elevate actor
//!   permissions in `actors`; write-scoped tokens defer per-operation and mandate checks to
//!   live actor permissions and active owner mandates.
//! - Codes, access tokens, and rotating refresh tokens are opaque high-entropy secrets stored
//!   only as domain-separated SHA-256 hashes, with audience binding, expiry, replay/reuse
//!   revocation, and RFC 7009 + same-origin owner revocation.

use anyhow::Result;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, RawQuery, State},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use std::{
    collections::{HashMap, HashSet},
    env,
    net::{Ipv4Addr, Ipv6Addr},
};
use url::{Host, Url};
use uuid::Uuid;

use crate::{
    Actor,
    login::{self, Login},
    tenants,
};

pub const SCOPE_READ: &str = "mcp:read";
pub const SCOPE_WRITE: &str = "mcp:write";

const ALLOWED_REDIRECT_HOSTS_ENV: &str = "COMET_OAUTH_ALLOWED_REDIRECT_HOSTS";
const RAILWAY_PUBLIC_DOMAIN_ENV: &str = "RAILWAY_PUBLIC_DOMAIN";

const TOKEN_HASH_DOMAIN: &[u8] = b"comet-oauth-v1:";
const ACCESS_TOKEN_PREFIX: &str = "cmt_oa_";
const REFRESH_TOKEN_PREFIX: &str = "cmt_or_";
const AUTH_CODE_PREFIX: &str = "cmt_oc_";
const CSRF_TOKEN_PREFIX: &str = "cmt_ox_";
const CLIENT_ID_PREFIX: &str = "cmt_cl_";

const ACCESS_TOKEN_TTL_SECS: i64 = 3600;

const MAX_BODY_BYTES: usize = 8192;
const MAX_FORM_BODY_BYTES: usize = 4096;
const MAX_REDIRECT_URIS: usize = 8;
const MAX_REDIRECT_URI_BYTES: usize = 512;
const MAX_CLIENT_NAME_BYTES: usize = 120;
const MAX_STATE_BYTES: usize = 512;
const MAX_DYNAMIC_CLIENTS_PER_15M: i64 = 60;
const MAX_DYNAMIC_CLIENTS_TOTAL: i64 = 5000;

const DCR_LOCK_ID: i64 = 739_104_218;
const EVENT_FENCE_SALT: i64 = 17;

const SEC_FETCH_SITE: HeaderName = HeaderName::from_static("sec-fetch-site");
const X_ROBOTS_TAG: HeaderName = HeaderName::from_static("x-robots-tag");

#[derive(Clone)]
struct OAuthState {
    db: PgPool,
    host: String,
    issuer: String,
    resource: String,
    login: Option<Login>,
    allowed_https_hosts: Option<Vec<String>>,
}

#[cfg(test)]
pub(crate) async fn browser_fixture(db: PgPool, login: Login, origin: &str) -> Router {
    let state = OAuthState {
        db: db.clone(),
        host: "comet.example.invalid".into(),
        issuer: origin.into(),
        resource: "https://comet.example.invalid/mcp".into(),
        login: Some(login),
        allowed_https_hosts: None,
    };
    sqlx::query("INSERT INTO oauth_clients(client_id,client_name,registration_kind,redirect_uris,grant_types,response_types,scope) VALUES('local-browser','Fiction Browser','static',ARRAY[$1],ARRAY['authorization_code'],ARRAY['code'],'mcp:read')")
        .bind(format!("{origin}/test/callback")).execute(&db).await.unwrap();
    Router::new()
        .route("/oauth/authorize", get(authorize_get).post(authorize_post))
        .route(
            "/test/callback",
            get(|| async { "Loopback test completed" }),
        )
        .with_state(state)
}

/// Mount MCP OAuth 2.1 discovery, registration, authorization, token, and revocation routes.
/// Returns an empty router when `domain` is absent or not a valid bare public hostname.
pub fn routes(db: PgPool, domain: Option<&str>, login: Option<Login>) -> Router {
    let allowed_https_hosts = allowed_redirect_hosts_from_env();
    routes_with_allowed_hosts(db, domain, login, allowed_https_hosts)
}

fn routes_with_allowed_hosts(
    db: PgPool,
    domain: Option<&str>,
    login: Option<Login>,
    allowed_https_hosts: Option<Vec<String>>,
) -> Router {
    let Some(host) = domain.and_then(normalize_domain) else {
        return Router::new();
    };
    let issuer = format!("https://{host}");
    let resource = canonical_resource(&host);
    let state = OAuthState {
        db,
        host,
        issuer,
        resource,
        login,
        allowed_https_hosts,
    };
    Router::new()
        .route(
            "/.well-known/oauth-protected-resource",
            get(protected_resource_metadata).options(cors_preflight_get),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(protected_resource_metadata).options(cors_preflight_get),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(authorization_server_metadata).options(cors_preflight_get),
        )
        .route(
            "/oauth/register",
            post(register).options(cors_preflight_post),
        )
        .route("/oauth/authorize", get(authorize_get).post(authorize_post))
        .route("/oauth/token", post(token).options(cors_preflight_post))
        .route("/oauth/revoke", post(revoke).options(cors_preflight_post))
        .route("/oauth/grants", get(list_grants))
        .route("/oauth/grants/revoke", post(revoke_grant))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state)
}

/// Resolve an opaque OAuth 2.1 access token into its active non-human actor and read-only flag.
/// Returns `Ok(Some((actor, read_only)))` where `read_only` is `true` whenever the token is
/// scoped read-only (`mcp:read`), while write-scoped tokens defer per-operation and mandate
/// enforcement to live actor permissions and active owner mandates.
/// When `RAILWAY_PUBLIC_DOMAIN` is set in the environment, audience match is strictly enforced.
pub async fn resolve(db: &PgPool, token: &str) -> Result<Option<(Actor, bool)>> {
    let expected_audience = match env::var(RAILWAY_PUBLIC_DOMAIN_ENV) {
        Ok(raw) => match normalize_domain(&raw) {
            Some(host) => Some(canonical_resource(&host)),
            None => return Ok(None),
        },
        Err(env::VarError::NotPresent) => None,
        Err(env::VarError::NotUnicode(_)) => return Ok(None),
    };
    resolve_with_audience(db, token, expected_audience.as_deref()).await
}

/// Resolve an opaque OAuth 2.1 access token with an explicit public `domain` audience check.
/// Fails closed (`Ok(None)`) if `domain` is `None` or invalid.
pub async fn resolve_for_domain(
    db: &PgPool,
    token: &str,
    domain: Option<&str>,
) -> Result<Option<(Actor, bool)>> {
    let Some(host) = domain.and_then(normalize_domain) else {
        return Ok(None);
    };
    let expected = canonical_resource(&host);
    resolve_with_audience(db, token, Some(&expected)).await
}

/// Canonical RFC 9728 Protected Resource Metadata URL for Comet's `/mcp` resource.
pub fn resource_metadata_url(domain: Option<&str>) -> Option<String> {
    let host = domain.and_then(normalize_domain)?;
    Some(format!(
        "https://{host}/.well-known/oauth-protected-resource/mcp"
    ))
}

/// Build an RFC 9728 / RFC 6750 `WWW-Authenticate` Bearer challenge header value for `/mcp`.
/// Returns `None` when `domain` is absent or invalid, or if `error` / `scope` contain unsafe bytes.
pub fn www_authenticate(
    domain: Option<&str>,
    error: Option<&str>,
    scope: Option<&str>,
) -> Option<HeaderValue> {
    let metadata_url = resource_metadata_url(domain)?;
    let mut parts = vec![format!(r#"resource_metadata="{metadata_url}""#)];
    if let Some(err) = error {
        if err.is_empty()
            || !err
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        {
            return None;
        }
        parts.push(format!(r#"error="{err}""#));
    }
    if let Some(sc) = scope {
        let parsed = ScopeSet::parse(sc)?;
        parts.push(format!(r#"scope="{}""#, parsed.canonical()));
    }
    HeaderValue::from_str(&format!("Bearer {}", parts.join(", "))).ok()
}

/// Build a `401 Unauthorized` response with an RFC 9728 discovery challenge header for `/mcp`.
pub fn unauthorized_challenge(domain: Option<&str>, invalid_token: bool) -> Response {
    let mut resp = StatusCode::UNAUTHORIZED.into_response();
    let err = invalid_token.then_some("invalid_token");
    if let Some(value) = www_authenticate(domain, err, None) {
        resp.headers_mut().insert(header::WWW_AUTHENTICATE, value);
    }
    resp
}

/// Build a `403 Forbidden` response with an `insufficient_scope` challenge header for `/mcp`.
#[cfg(test)]
pub fn insufficient_scope_challenge(domain: Option<&str>, scope: &str) -> Response {
    let mut resp = StatusCode::FORBIDDEN.into_response();
    if let Some(value) = www_authenticate(domain, Some("insufficient_scope"), Some(scope)) {
        resp.headers_mut().insert(header::WWW_AUTHENTICATE, value);
    }
    resp
}

#[derive(sqlx::FromRow)]
struct ResolvedTokenRow {
    id: Uuid,
    workspace_id: Uuid,
    name: String,
    human: bool,
    can_write: bool,
    can_publish: bool,
    send_mode: String,
    autonomy_mode: String,
    scope: String,
    audience: String,
}

async fn resolve_with_audience(
    db: &PgPool,
    token: &str,
    expected_audience: Option<&str>,
) -> Result<Option<(Actor, bool)>> {
    if !is_valid_secret_token(token, ACCESS_TOKEN_PREFIX) {
        return Ok(None);
    }
    let row = sqlx::query_as::<_, ResolvedTokenRow>(
        r#"SELECT a.id,
                  a.workspace_id,
                  a.name,
                  a.human,
                  a.can_write,
                  a.can_publish,
                  a.send_mode,
                  a.autonomy_mode,
                  t.scope,
                  t.audience
           FROM oauth_access_tokens t
           JOIN oauth_grants g
             ON g.id = t.grant_id
           JOIN actors a
             ON a.workspace_id = g.workspace_id
            AND a.id = g.actor_id
            AND a.key_hash = g.actor_key_hash
           WHERE t.token_hash = $1
             AND t.revoked_at IS NULL
             AND t.expires_at > now()
             AND g.revoked_at IS NULL
             AND t.audience = g.audience
             AND NOT a.human
             AND a.enabled
             AND NOT EXISTS (SELECT 1 FROM system_actors sa WHERE sa.actor_id = a.id)
             AND NOT EXISTS (SELECT 1 FROM agency_agent_links al WHERE al.target_actor_id = a.id)"#,
    )
    .bind(hash_token(token))
    .fetch_optional(db)
    .await?;

    let Some(row) = row else {
        return Ok(None);
    };
    if row.human || !is_canonical_resource(&row.audience) {
        return Ok(None);
    }
    if let Some(expected) = expected_audience
        && row.audience != expected
    {
        return Ok(None);
    }
    let Some(scope) = ScopeSet::parse(&row.scope) else {
        return Ok(None);
    };

    let read_only = !scope.write;

    let actor = if !scope.write {
        Actor {
            id: row.id,
            workspace_id: row.workspace_id,
            name: row.name,
            human: false,
            can_write: false,
            can_publish: false,
            send_mode: "deny".into(),
            autonomy_mode: "review".into(),
        }
    } else {
        Actor {
            id: row.id,
            workspace_id: row.workspace_id,
            name: row.name,
            human: false,
            can_write: row.can_write,
            can_publish: row.can_publish,
            send_mode: row.send_mode,
            autonomy_mode: row.autonomy_mode,
        }
    };
    Ok(Some((actor, read_only)))
}

// ---------------------------------------------------------------------------
// Discovery endpoints (RFC 9728 & RFC 8414)
// ---------------------------------------------------------------------------

async fn protected_resource_metadata(State(state): State<OAuthState>) -> Response {
    let body = json!({
        "resource": state.resource,
        "authorization_servers": [state.issuer],
        "scopes_supported": [SCOPE_READ, SCOPE_WRITE],
        "bearer_methods_supported": ["header"],
        "resource_name": "Harksome MCP"
    });
    with_public_cors(json_no_store(StatusCode::OK, body), "GET, OPTIONS")
}

async fn authorization_server_metadata(State(state): State<OAuthState>) -> Response {
    let body = json!({
        "issuer": state.issuer,
        "authorization_endpoint": format!("{}/oauth/authorize", state.issuer),
        "token_endpoint": format!("{}/oauth/token", state.issuer),
        "revocation_endpoint": format!("{}/oauth/revoke", state.issuer),
        "registration_endpoint": format!("{}/oauth/register", state.issuer),
        "response_types_supported": ["code"],
        "response_modes_supported": ["query"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "token_endpoint_auth_methods_supported": ["none"],
        "revocation_endpoint_auth_methods_supported": ["none"],
        "code_challenge_methods_supported": ["S256"],
        "scopes_supported": [SCOPE_READ, SCOPE_WRITE],
        "client_id_metadata_document_supported": false
    });
    with_public_cors(json_no_store(StatusCode::OK, body), "GET, OPTIONS")
}

async fn cors_preflight_get() -> Response {
    cors_preflight("GET, OPTIONS")
}

async fn cors_preflight_post() -> Response {
    cors_preflight("POST, OPTIONS")
}

fn cors_preflight(methods: &'static str) -> Response {
    let mut resp = StatusCode::NO_CONTENT.into_response();
    let h = resp.headers_mut();
    h.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    h.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static(methods),
    );
    h.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Authorization, Content-Type, MCP-Protocol-Version"),
    );
    h.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static("600"),
    );
    resp
}

fn with_public_cors(mut resp: Response, methods: &'static str) -> Response {
    let h = resp.headers_mut();
    h.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    h.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static(methods),
    );
    resp
}

// ---------------------------------------------------------------------------
// Dynamic Client Registration (RFC 7591, public clients only)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct RegisterRequest {
    redirect_uris: Vec<String>,
    #[serde(default)]
    client_name: Option<String>,
    #[serde(default)]
    token_endpoint_auth_method: Option<String>,
    #[serde(default)]
    grant_types: Option<Vec<String>>,
    #[serde(default)]
    response_types: Option<Vec<String>>,
    #[serde(default)]
    scope: Option<String>,
}

async fn register(State(state): State<OAuthState>, headers: HeaderMap, body: Bytes) -> Response {
    let respond = |resp: Response| with_public_cors(resp, "POST, OPTIONS");
    if !content_type_is(&headers, "application/json") {
        return respond(oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "Content-Type must be application/json",
        ));
    }
    let req: RegisterRequest = match serde_json::from_slice(&body) {
        Ok(parsed) => parsed,
        Err(_) => {
            return respond(oauth_error_json(
                StatusCode::BAD_REQUEST,
                "invalid_client_metadata",
                "Invalid JSON registration payload",
            ));
        }
    };

    if let Some(auth_method) = req.token_endpoint_auth_method.as_deref()
        && auth_method != "none"
    {
        return respond(oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "Only public clients (token_endpoint_auth_method=none) are supported",
        ));
    }

    if req.redirect_uris.is_empty() || req.redirect_uris.len() > MAX_REDIRECT_URIS {
        return respond(oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            "Provide between 1 and 8 redirect_uris",
        ));
    }
    let mut redirect_uris = Vec::with_capacity(req.redirect_uris.len());
    let mut seen_uris = HashSet::new();
    for uri in &req.redirect_uris {
        if let Err(msg) =
            validate_redirect_uri(uri, &state.host, state.allowed_https_hosts.as_deref())
        {
            return respond(oauth_error_json(
                StatusCode::BAD_REQUEST,
                "invalid_redirect_uri",
                msg,
            ));
        }
        if seen_uris.insert(uri.clone()) {
            redirect_uris.push(uri.clone());
        }
    }

    let grant_types = match normalize_grant_types(req.grant_types) {
        Ok(gt) => gt,
        Err(msg) => {
            return respond(oauth_error_json(
                StatusCode::BAD_REQUEST,
                "invalid_client_metadata",
                msg,
            ));
        }
    };
    let response_types = match normalize_response_types(req.response_types) {
        Ok(rt) => rt,
        Err(msg) => {
            return respond(oauth_error_json(
                StatusCode::BAD_REQUEST,
                "invalid_client_metadata",
                msg,
            ));
        }
    };
    let client_name = match req.client_name {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || trimmed.len() > MAX_CLIENT_NAME_BYTES
                || trimmed.chars().any(char::is_control)
            {
                return respond(oauth_error_json(
                    StatusCode::BAD_REQUEST,
                    "invalid_client_metadata",
                    "Invalid client_name",
                ));
            }
            trimmed.to_owned()
        }
        None => "MCP Client".to_owned(),
    };
    let scope = match req.scope.as_deref() {
        Some(raw) if !raw.trim().is_empty() => match ScopeSet::parse(raw) {
            Some(parsed) => parsed.canonical(),
            None => {
                return respond(oauth_error_json(
                    StatusCode::BAD_REQUEST,
                    "invalid_client_metadata",
                    "Unsupported scope requested",
                ));
            }
        },
        _ => "mcp:read mcp:write",
    };

    let client_id = format!("{CLIENT_ID_PREFIX}{}", Uuid::new_v4().simple());
    let issued_at: DateTime<Utc> = match insert_dynamic_client(
        &state.db,
        &client_id,
        &client_name,
        &redirect_uris,
        &grant_types,
        &response_types,
        scope,
    )
    .await
    {
        Ok(Some(ts)) => ts,
        Ok(None) => {
            let mut resp = oauth_error_json(
                StatusCode::TOO_MANY_REQUESTS,
                "slow_down",
                "Client registration rate limit exceeded",
            );
            resp.headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
            return respond(resp);
        }
        Err(_) => {
            return respond(oauth_error_json(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Registration temporarily unavailable",
            ));
        }
    };

    respond(json_no_store(
        StatusCode::CREATED,
        json!({
            "client_id": client_id,
            "client_id_issued_at": issued_at.timestamp(),
            "client_name": client_name,
            "redirect_uris": redirect_uris,
            "grant_types": grant_types,
            "response_types": response_types,
            "token_endpoint_auth_method": "none",
            "scope": scope
        }),
    ))
}

async fn insert_dynamic_client(
    db: &PgPool,
    client_id: &str,
    client_name: &str,
    redirect_uris: &[String],
    grant_types: &[String],
    response_types: &[String],
    scope: &str,
) -> sqlx::Result<Option<DateTime<Utc>>> {
    let mut tx = db.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(DCR_LOCK_ID)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        r#"DELETE FROM oauth_clients c
           WHERE c.registration_kind = 'dynamic'
             AND c.created_at < now() - interval '24 hours'
             AND NOT EXISTS (SELECT 1 FROM oauth_grants g WHERE g.client_id = c.client_id)
             AND NOT EXISTS (SELECT 1 FROM oauth_auth_codes a WHERE a.client_id = c.client_id)
             AND NOT EXISTS (SELECT 1 FROM oauth_consent_requests r WHERE r.client_id = c.client_id)"#,
    )
    .execute(&mut *tx)
    .await?;

    let (recent, total): (i64, i64) = sqlx::query_as(
        r#"SELECT count(*) FILTER (WHERE created_at > now() - interval '15 minutes'),
                  count(*)
           FROM oauth_clients
           WHERE registration_kind = 'dynamic'"#,
    )
    .fetch_one(&mut *tx)
    .await?;
    if recent >= MAX_DYNAMIC_CLIENTS_PER_15M || total >= MAX_DYNAMIC_CLIENTS_TOTAL {
        tx.commit().await?;
        return Ok(None);
    }

    let created_at: DateTime<Utc> = sqlx::query_scalar(
        r#"INSERT INTO oauth_clients(
               client_id,
               client_name,
               registration_kind,
               redirect_uris,
               grant_types,
               response_types,
               scope
           )
           VALUES($1, $2, 'dynamic', $3, $4, $5, $6)
           RETURNING created_at"#,
    )
    .bind(client_id)
    .bind(client_name)
    .bind(redirect_uris)
    .bind(grant_types)
    .bind(response_types)
    .bind(scope)
    .fetch_one(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(Some(created_at))
}

// ---------------------------------------------------------------------------
// Authorization & Same-Origin Owner Consent (`GET` / `POST /oauth/authorize`)
// ---------------------------------------------------------------------------

#[derive(sqlx::FromRow)]
struct ClientRow {
    client_id: String,
    client_name: String,
    registration_kind: String,
    redirect_uris: Vec<String>,
    grant_types: Vec<String>,
    scope: String,
}

#[derive(sqlx::FromRow)]
struct CandidateActor {
    id: Uuid,
    name: String,
    can_write: bool,
    can_publish: bool,
    send_mode: String,
    autonomy_mode: String,
}

async fn authorize_get(
    State(state): State<OAuthState>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let Some(login) = state.login.as_ref().filter(|l| l.origin() == state.issuer) else {
        return html_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Owner sign-in is not configured for OAuth authorization on this Harksome instance.",
        );
    };

    let raw_query = raw_query.unwrap_or_default();
    let (params, duplicates) = parse_unique_pairs(raw_query.as_bytes());

    // Never redirect before client_id and exact redirect_uri are verified.
    if duplicates.contains("client_id") || duplicates.contains("redirect_uri") {
        return html_error(
            StatusCode::BAD_REQUEST,
            "Duplicate client_id or redirect_uri parameter.",
        );
    }
    let Some(client_id) = params.get("client_id").filter(|s| is_valid_client_id(s)) else {
        return html_error(StatusCode::BAD_REQUEST, "Missing or invalid client_id.");
    };
    let Some(redirect_uri) = params.get("redirect_uri").filter(|s| !s.is_empty()) else {
        return html_error(StatusCode::BAD_REQUEST, "Missing redirect_uri.");
    };
    let client = match fetch_client(&state.db, client_id).await {
        Ok(Some(c)) => c,
        Ok(None) => return html_error(StatusCode::BAD_REQUEST, "Unknown OAuth client."),
        Err(_) => {
            return html_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Authorization service temporarily unavailable.",
            );
        }
    };
    if !client
        .redirect_uris
        .iter()
        .any(|u| redirect_uri_matches(u, redirect_uri))
    {
        return html_error(
            StatusCode::BAD_REQUEST,
            "redirect_uri does not match a registered callback for this client.",
        );
    }
    let redirect_info = match validate_redirect_uri(
        redirect_uri,
        &state.host,
        if client.registration_kind == "dynamic" {
            state.allowed_https_hosts.as_deref()
        } else {
            None
        },
    ) {
        Ok(info) => info,
        Err(_) => {
            return html_error(
                StatusCode::BAD_REQUEST,
                "Registered redirect_uri is no longer permitted.",
            );
        }
    };

    // State validation before issuing error redirects.
    if duplicates.contains("state") {
        return redirect_oauth_error(
            &redirect_info,
            StatusCode::FOUND,
            "invalid_request",
            "Duplicate state parameter",
            None,
        );
    }
    let state_param = match params.get("state") {
        Some(raw) if !raw.is_empty() => {
            if !is_valid_state(raw) {
                return redirect_oauth_error(
                    &redirect_info,
                    StatusCode::FOUND,
                    "invalid_request",
                    "Invalid state parameter",
                    None,
                );
            }
            Some(raw.as_str())
        }
        _ => None,
    };

    for key in [
        "response_type",
        "code_challenge",
        "code_challenge_method",
        "scope",
        "resource",
    ] {
        if duplicates.contains(key) {
            return redirect_oauth_error(
                &redirect_info,
                StatusCode::FOUND,
                "invalid_request",
                "Duplicate authorization parameter",
                state_param,
            );
        }
    }

    if params.get("response_type").map(String::as_str) != Some("code") {
        return redirect_oauth_error(
            &redirect_info,
            StatusCode::FOUND,
            "unsupported_response_type",
            "Only response_type=code is supported",
            state_param,
        );
    }
    if params.get("code_challenge_method").map(String::as_str) != Some("S256") {
        return redirect_oauth_error(
            &redirect_info,
            StatusCode::FOUND,
            "invalid_request",
            "PKCE code_challenge_method=S256 is required",
            state_param,
        );
    }
    let Some(code_challenge) = params
        .get("code_challenge")
        .filter(|cc| is_valid_s256_challenge(cc))
    else {
        return redirect_oauth_error(
            &redirect_info,
            StatusCode::FOUND,
            "invalid_request",
            "Valid S256 code_challenge is required",
            state_param,
        );
    };

    if let Some(resource) = params.get("resource")
        && resource != &state.resource
    {
        return redirect_oauth_error(
            &redirect_info,
            StatusCode::FOUND,
            "invalid_target",
            "Requested resource does not match this MCP server",
            state_param,
        );
    }

    let Some(client_scope) = ScopeSet::parse(&client.scope) else {
        return html_error(StatusCode::INTERNAL_SERVER_ERROR, "Invalid client scope.");
    };
    let requested_scope = match params.get("scope").map(String::as_str) {
        Some(raw) if !raw.trim().is_empty() => match ScopeSet::parse(raw) {
            Some(parsed) if parsed.is_subset_of(client_scope) => parsed,
            _ => {
                return redirect_oauth_error(
                    &redirect_info,
                    StatusCode::FOUND,
                    "invalid_scope",
                    "Requested scope is not permitted",
                    state_param,
                );
            }
        },
        _ => ScopeSet {
            read: true,
            write: false,
        },
    };

    if duplicates.contains("workspace_id") {
        return html_error(StatusCode::BAD_REQUEST, "Duplicate workspace_id parameter.");
    }
    let requested_workspace_id = match params.get("workspace_id") {
        Some(raw) if !raw.is_empty() => match raw.parse::<Uuid>().ok().filter(|id| !id.is_nil()) {
            Some(id) => Some(id),
            None => {
                return html_error(StatusCode::BAD_REQUEST, "Invalid workspace_id parameter.");
            }
        },
        _ => None,
    };

    // Require an existing authenticated human session from crate::login.
    let session_owner = match login.session(&state.db, &headers).await {
        Ok(Some(actor)) if actor.human => actor,
        Ok(_) => {
            let reload_path = build_authorize_reload_path(
                &client.client_id,
                redirect_uri,
                code_challenge,
                requested_scope.canonical(),
                &state.resource,
                state_param,
                requested_workspace_id,
            );
            return render_sign_in_required(&client.client_name, &reload_path);
        }
        Err(_) => {
            return html_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Could not verify browser session.",
            );
        }
    };
    let Some(session_hash) = login::cookie_hash(&headers) else {
        return html_error(StatusCode::UNAUTHORIZED, "Active session cookie required.");
    };

    let allowed_workspaces = match fetch_authorizable_workspaces(&state.db, &session_owner).await {
        Ok(rows) => rows,
        Err(_) => {
            return html_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Could not verify workspace membership.",
            );
        }
    };
    if allowed_workspaces.is_empty() {
        return html_error(
            StatusCode::FORBIDDEN,
            "Only workspace owners and admins may authorize MCP clients.",
        );
    }
    let selected_workspace = match requested_workspace_id {
        Some(target_ws) => match allowed_workspaces
            .iter()
            .find(|ws| ws.workspace_id == target_ws)
        {
            Some(ws) => ws,
            None => {
                return html_error(
                    StatusCode::FORBIDDEN,
                    "Only workspace owners and admins may authorize MCP clients in the selected workspace.",
                );
            }
        },
        None => &allowed_workspaces[0],
    };

    let candidates = match fetch_eligible_agents(&state.db, selected_workspace.workspace_id).await {
        Ok(rows) => rows,
        Err(_) => {
            return html_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Could not load workspace agents.",
            );
        }
    };

    let csrf_token = generate_secret(CSRF_TOKEN_PREFIX);
    if insert_consent_request(
        &state.db,
        &hash_token(&csrf_token),
        &session_hash,
        selected_workspace.workspace_id,
        selected_workspace.owner_actor_id,
        &client.client_id,
        redirect_uri,
        requested_scope.canonical(),
        &state.resource,
        code_challenge,
        state_param,
    )
    .await
    .is_err()
    {
        return html_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Could not prepare consent request.",
        );
    }

    render_consent_page(
        &client,
        &redirect_info,
        &state.resource,
        code_challenge,
        state_param,
        &allowed_workspaces,
        selected_workspace,
        requested_scope,
        &candidates,
        &csrf_token,
    )
}

async fn authorize_post(
    State(state): State<OAuthState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(login) = state.login.as_ref().filter(|l| l.origin() == state.issuer) else {
        return html_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Owner sign-in is not configured for OAuth authorization on this Harksome instance.",
        );
    };
    if !login.same_origin(&headers) || !same_origin_header(&headers, &state.issuer) {
        return html_error(StatusCode::FORBIDDEN, "Cross-origin submission rejected.");
    }
    if let Some(fetch_site) = headers.get(&SEC_FETCH_SITE)
        && fetch_site.to_str().ok() != Some("same-origin")
    {
        return html_error(StatusCode::FORBIDDEN, "Cross-site submission rejected.");
    }
    if body.len() > MAX_FORM_BODY_BYTES
        || !content_type_is(&headers, "application/x-www-form-urlencoded")
    {
        return html_error(StatusCode::BAD_REQUEST, "Invalid form submission.");
    }

    let Some(session_hash) = login::cookie_hash(&headers) else {
        return html_error(StatusCode::UNAUTHORIZED, "Owner sign-in required.");
    };
    let session_owner = match login.session(&state.db, &headers).await {
        Ok(Some(actor)) if actor.human => actor,
        Ok(_) => return html_error(StatusCode::UNAUTHORIZED, "Owner sign-in required."),
        Err(_) => {
            return html_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Could not verify browser session.",
            );
        }
    };

    let (params, duplicates) = parse_unique_pairs(&body);
    if !duplicates.is_empty() {
        return html_error(StatusCode::BAD_REQUEST, "Duplicate form field.");
    }
    let Some(csrf_token) = params
        .get("csrf_token")
        .filter(|t| is_valid_secret_token(t, CSRF_TOKEN_PREFIX))
    else {
        return html_error(StatusCode::FORBIDDEN, "Missing or invalid consent token.");
    };
    let decision = params.get("decision").map(String::as_str).unwrap_or("");
    if !matches!(decision, "approve" | "deny") {
        return html_error(StatusCode::BAD_REQUEST, "Invalid consent decision.");
    }
    let posted_workspace_id = match params.get("workspace_id") {
        Some(raw) if !raw.is_empty() => match raw.parse::<Uuid>().ok().filter(|id| !id.is_nil()) {
            Some(id) => Some(id),
            None => return html_error(StatusCode::BAD_REQUEST, "Invalid workspace_id."),
        },
        _ => None,
    };

    let mut tx = match state.db.begin().await {
        Ok(tx) => tx,
        Err(_) => {
            return html_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Authorization service temporarily unavailable.",
            );
        }
    };

    #[derive(sqlx::FromRow)]
    struct ConsentRow {
        owner_workspace_id: Uuid,
        owner_actor_id: Uuid,
        client_id: String,
        redirect_uri: String,
        requested_scope: String,
        audience: String,
        code_challenge: String,
        state: Option<String>,
    }

    let consent = match sqlx::query_as::<_, ConsentRow>(
        r#"UPDATE oauth_consent_requests
           SET used_at = now()
           WHERE csrf_hash = $1
             AND session_hash = $2
             AND used_at IS NULL
             AND expires_at > now()
           RETURNING owner_workspace_id,
                     owner_actor_id,
                     client_id,
                     redirect_uri,
                     requested_scope,
                     audience,
                     code_challenge,
                     state"#,
    )
    .bind(hash_token(csrf_token))
    .bind(&session_hash)
    .fetch_optional(&mut *tx)
    .await
    {
        Ok(Some(row)) => row,
        Ok(None) => {
            return html_error(
                StatusCode::FORBIDDEN,
                "Consent request expired, already used, or does not match this session.",
            );
        }
        Err(_) => {
            return html_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Could not verify consent request.",
            );
        }
    };

    if posted_workspace_id.is_some_and(|ws| ws != consent.owner_workspace_id) {
        let _ = tx.commit().await;
        return html_error(
            StatusCode::FORBIDDEN,
            "Selected workspace does not match this consent request.",
        );
    }

    // Re-verify client, registered redirect URI match, and audience before doing anything else.
    let client = match fetch_client_conn(&mut tx, &consent.client_id).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            let _ = tx.commit().await;
            return html_error(
                StatusCode::BAD_REQUEST,
                "OAuth client is no longer available.",
            );
        }
        Err(_) => {
            return html_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Could not load OAuth client.",
            );
        }
    };
    if !client
        .redirect_uris
        .iter()
        .any(|u| redirect_uri_matches(u, &consent.redirect_uri))
        || consent.audience != state.resource
    {
        let _ = tx.commit().await;
        return html_error(
            StatusCode::BAD_REQUEST,
            "Consent target is no longer valid.",
        );
    }
    let redirect_info = match validate_redirect_uri(
        &consent.redirect_uri,
        &state.host,
        if client.registration_kind == "dynamic" {
            state.allowed_https_hosts.as_deref()
        } else {
            None
        },
    ) {
        Ok(info) => info,
        Err(_) => {
            let _ = tx.commit().await;
            return html_error(
                StatusCode::BAD_REQUEST,
                "Redirect target is no longer permitted.",
            );
        }
    };

    match verify_session_workspace_admin_conn(
        &mut tx,
        &session_owner,
        consent.owner_workspace_id,
        consent.owner_actor_id,
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => {
            let _ = tx.commit().await;
            return html_error(
                StatusCode::FORBIDDEN,
                "Only workspace owners and admins may authorize MCP clients.",
            );
        }
        Err(_) => {
            return html_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Could not verify workspace membership.",
            );
        }
    }

    if decision == "deny" {
        if tx.commit().await.is_err() {
            return html_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Could not record authorization denial.",
            );
        }
        return redirect_oauth_error(
            &redirect_info,
            StatusCode::SEE_OTHER,
            "access_denied",
            "Authorization denied by workspace owner",
            consent.state.as_deref(),
        );
    }

    // Approve path: validate target non-human actor in the chosen workspace and narrow scope.
    let Some(target_actor_id) = params
        .get("actor_id")
        .and_then(|raw| raw.parse::<Uuid>().ok())
        .filter(|id| !id.is_nil())
    else {
        let _ = tx.commit().await;
        return html_error(
            StatusCode::BAD_REQUEST,
            "Choose an enabled workspace agent.",
        );
    };

    let Some(requested_scope) = ScopeSet::parse(&consent.requested_scope) else {
        let _ = tx.commit().await;
        return html_error(StatusCode::BAD_REQUEST, "Invalid stored scope.");
    };
    let chosen_scope = match params.get("scope").map(String::as_str) {
        Some(raw) if !raw.trim().is_empty() => match ScopeSet::parse(raw) {
            Some(parsed) if parsed.is_subset_of(requested_scope) => parsed,
            _ => {
                let _ = tx.commit().await;
                return html_error(
                    StatusCode::BAD_REQUEST,
                    "Selected scope exceeds the requested OAuth scope.",
                );
            }
        },
        _ => ScopeSet {
            read: true,
            write: false,
        },
    };

    #[derive(sqlx::FromRow)]
    struct TargetActorRow {
        id: Uuid,
        key_hash: Vec<u8>,
    }

    let target = match sqlx::query_as::<_, TargetActorRow>(
        r#"SELECT id, key_hash
           FROM actors
           WHERE workspace_id = $1
             AND id = $2
             AND NOT human
             AND enabled
             AND NOT EXISTS (SELECT 1 FROM system_actors sa WHERE sa.actor_id = actors.id)
             AND NOT EXISTS (SELECT 1 FROM agency_agent_links al WHERE al.target_actor_id = actors.id)
           FOR SHARE"#,
    )
    .bind(consent.owner_workspace_id)
    .bind(target_actor_id)
    .fetch_optional(&mut *tx)
    .await
    {
        Ok(Some(row)) => row,
        Ok(None) => {
            let _ = tx.commit().await;
            return html_error(
                StatusCode::FORBIDDEN,
                "Selected actor must be an enabled non-human agent in the selected workspace.",
            );
        }
        Err(_) => {
            return html_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Could not verify selected workspace agent.",
            );
        }
    };

    let code = generate_secret(AUTH_CODE_PREFIX);
    if sqlx::query(
        r#"INSERT INTO oauth_auth_codes(
               code_hash,
               client_id,
               workspace_id,
               actor_id,
               actor_key_hash,
               granted_by_actor_id,
               redirect_uri,
               scope,
               audience,
               code_challenge,
               expires_at
           )
           VALUES($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, now() + interval '300 seconds')"#,
    )
    .bind(hash_token(&code))
    .bind(&consent.client_id)
    .bind(consent.owner_workspace_id)
    .bind(target.id)
    .bind(&target.key_hash)
    .bind(consent.owner_actor_id)
    .bind(&consent.redirect_uri)
    .bind(chosen_scope.canonical())
    .bind(&consent.audience)
    .bind(&consent.code_challenge)
    .execute(&mut *tx)
    .await
    .is_err()
    {
        return html_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Could not issue authorization code.",
        );
    }

    if tx.commit().await.is_err() {
        return html_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Could not commit authorization code.",
        );
    }

    redirect_oauth_code(&redirect_info, &code, consent.state.as_deref())
}

// ---------------------------------------------------------------------------
// Token Endpoint (`POST /oauth/token`: authorization_code & refresh_token)
// ---------------------------------------------------------------------------

async fn token(State(state): State<OAuthState>, headers: HeaderMap, body: Bytes) -> Response {
    let respond = |resp: Response| with_public_cors(resp, "POST, OPTIONS");
    if headers.contains_key(header::AUTHORIZATION) {
        return respond(oauth_error_json(
            StatusCode::UNAUTHORIZED,
            "invalid_client",
            "Public clients must not send Authorization headers to the token endpoint",
        ));
    }
    if !content_type_is(&headers, "application/x-www-form-urlencoded") {
        return respond(oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Content-Type must be application/x-www-form-urlencoded",
        ));
    }

    let (params, duplicates) = parse_unique_pairs(&body);
    if !duplicates.is_empty() {
        return respond(oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Duplicate token request parameter",
        ));
    }
    if params
        .get("client_secret")
        .is_some_and(|secret| !secret.is_empty())
    {
        return respond(oauth_error_json(
            StatusCode::UNAUTHORIZED,
            "invalid_client",
            "Client secrets are not supported for public clients",
        ));
    }

    match params.get("grant_type").map(String::as_str) {
        Some("authorization_code") => respond(exchange_authorization_code(&state, &params).await),
        Some("refresh_token") => respond(exchange_refresh_token(&state, &params).await),
        Some(_) => respond(oauth_error_json(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            "Only authorization_code and refresh_token grants are supported",
        )),
        None => respond(oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Missing grant_type",
        )),
    }
}

async fn exchange_authorization_code(
    state: &OAuthState,
    params: &HashMap<String, String>,
) -> Response {
    let Some(code) = params.get("code").filter(|c| !c.is_empty()) else {
        return oauth_error_json(StatusCode::BAD_REQUEST, "invalid_request", "Missing code");
    };
    let Some(client_id) = params.get("client_id").filter(|c| is_valid_client_id(c)) else {
        return oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Missing or invalid client_id",
        );
    };
    let Some(redirect_uri) = params.get("redirect_uri").filter(|u| !u.is_empty()) else {
        return oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Missing redirect_uri",
        );
    };
    let Some(code_verifier) = params
        .get("code_verifier")
        .filter(|v| is_valid_pkce_verifier(v))
    else {
        return oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Valid PKCE code_verifier is required",
        );
    };
    let resource_param = params.get("resource").map(String::as_str);

    if !is_valid_secret_token(code, AUTH_CODE_PREFIX) {
        return oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "Invalid authorization code",
        );
    }

    let mut tx = match state.db.begin().await {
        Ok(tx) => tx,
        Err(_) => {
            return oauth_error_json(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Token service temporarily unavailable",
            );
        }
    };

    #[derive(sqlx::FromRow)]
    struct AuthCodeRow {
        client_id: String,
        workspace_id: Uuid,
        actor_id: Uuid,
        actor_key_hash: Vec<u8>,
        granted_by_actor_id: Uuid,
        redirect_uri: String,
        scope: String,
        audience: String,
        code_challenge: String,
        expired: bool,
        used_at: Option<DateTime<Utc>>,
        grant_id: Option<Uuid>,
    }

    let code_hash = hash_token(code);
    let row = match sqlx::query_as::<_, AuthCodeRow>(
        r#"SELECT client_id,
                  workspace_id,
                  actor_id,
                  actor_key_hash,
                  granted_by_actor_id,
                  redirect_uri,
                  scope,
                  audience,
                  code_challenge,
                  (expires_at <= now()) AS expired,
                  used_at,
                  grant_id
           FROM oauth_auth_codes
           WHERE code_hash = $1
           FOR UPDATE"#,
    )
    .bind(&code_hash)
    .fetch_optional(&mut *tx)
    .await
    {
        Ok(Some(row)) => row,
        Ok(None) => {
            return oauth_error_json(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "Invalid authorization code",
            );
        }
        Err(_) => {
            return oauth_error_json(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Could not verify authorization code",
            );
        }
    };

    // OAuth 2.1 §4.1.2: replay of a spent code revokes the previously issued grant family.
    if row.used_at.is_some() {
        if let Some(grant_id) = row.grant_id
            && (revoke_grant_family_tx(
                &mut tx,
                grant_id,
                row.workspace_id,
                row.granted_by_actor_id,
                "auth_code_replay",
            )
            .await
            .is_err()
                || tx.commit().await.is_err())
        {
            return oauth_error_json(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Could not revoke replayed authorization grant",
            );
        }
        return oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "Authorization code has already been used",
        );
    }

    if row.expired {
        let _ = mark_auth_code_used_tx(&mut tx, &code_hash, None).await;
        let _ = tx.commit().await;
        return oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "Authorization code has expired",
        );
    }

    if row.client_id != *client_id || row.redirect_uri != *redirect_uri {
        let _ = mark_auth_code_used_tx(&mut tx, &code_hash, None).await;
        let _ = tx.commit().await;
        return oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "Authorization code binding mismatch",
        );
    }

    if row.audience != state.resource || resource_param.is_some_and(|res| res != row.audience) {
        let _ = mark_auth_code_used_tx(&mut tx, &code_hash, None).await;
        let _ = tx.commit().await;
        return oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_target",
            "Requested resource does not match authorization audience",
        );
    }

    let expected_challenge = s256_challenge(code_verifier);
    if !constant_time_eq(expected_challenge.as_bytes(), row.code_challenge.as_bytes()) {
        let _ = mark_auth_code_used_tx(&mut tx, &code_hash, None).await;
        let _ = tx.commit().await;
        return oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "PKCE verification failed",
        );
    }

    let client = match fetch_client_conn(&mut tx, &row.client_id).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            let _ = mark_auth_code_used_tx(&mut tx, &code_hash, None).await;
            let _ = tx.commit().await;
            return oauth_error_json(
                StatusCode::BAD_REQUEST,
                "invalid_client",
                "Unknown OAuth client",
            );
        }
        Err(_) => {
            return oauth_error_json(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Could not load OAuth client",
            );
        }
    };

    match live_target_actor_exists_tx(&mut tx, row.workspace_id, row.actor_id, &row.actor_key_hash)
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            let _ = mark_auth_code_used_tx(&mut tx, &code_hash, None).await;
            let _ = tx.commit().await;
            return oauth_error_json(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "Authorized workspace agent is no longer enabled",
            );
        }
        Err(_) => {
            return oauth_error_json(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Could not verify workspace agent",
            );
        }
    }

    let Some(effective_scope) = ScopeSet::parse(&row.scope) else {
        let _ = mark_auth_code_used_tx(&mut tx, &code_hash, None).await;
        let _ = tx.commit().await;
        return oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "Invalid authorization scope",
        );
    };

    let grant_id: Uuid = match sqlx::query_scalar(
        r#"INSERT INTO oauth_grants(
               client_id,
               workspace_id,
               actor_id,
               actor_key_hash,
               granted_by_actor_id,
               scope,
               audience
           )
           VALUES($1, $2, $3, $4, $5, $6, $7)
           RETURNING id"#,
    )
    .bind(&row.client_id)
    .bind(row.workspace_id)
    .bind(row.actor_id)
    .bind(&row.actor_key_hash)
    .bind(row.granted_by_actor_id)
    .bind(effective_scope.canonical())
    .bind(&row.audience)
    .fetch_one(&mut *tx)
    .await
    {
        Ok(id) => id,
        Err(_) => {
            return oauth_error_json(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Could not create OAuth grant",
            );
        }
    };

    if mark_auth_code_used_tx(&mut tx, &code_hash, Some(grant_id))
        .await
        .is_err()
    {
        return oauth_error_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "Could not finalize authorization code",
        );
    }

    let access_token = generate_secret(ACCESS_TOKEN_PREFIX);
    if insert_access_token_tx(
        &mut tx,
        &hash_token(&access_token),
        grant_id,
        effective_scope.canonical(),
        &row.audience,
    )
    .await
    .is_err()
    {
        return oauth_error_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "Could not issue access token",
        );
    }

    let refresh_token = if client.grant_types.iter().any(|g| g == "refresh_token") {
        let rt = generate_secret(REFRESH_TOKEN_PREFIX);
        if sqlx::query(
            r#"INSERT INTO oauth_refresh_tokens(token_hash, grant_id, expires_at)
               VALUES($1, $2, now() + interval '14 days')"#,
        )
        .bind(hash_token(&rt))
        .bind(grant_id)
        .execute(&mut *tx)
        .await
        .is_err()
        {
            return oauth_error_json(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Could not issue refresh token",
            );
        }
        Some(rt)
    } else {
        None
    };

    if record_oauth_event_tx(
        &mut tx,
        row.workspace_id,
        row.granted_by_actor_id,
        "oauth.granted",
        json!({
            "grant_id": grant_id,
            "client_id": row.client_id,
            "client_name": client.client_name,
            "actor_id": row.actor_id,
            "scope": effective_scope.canonical(),
        }),
    )
    .await
    .is_err()
    {
        return oauth_error_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "Could not record OAuth grant event",
        );
    }

    if tx.commit().await.is_err() {
        return oauth_error_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "Could not commit OAuth tokens",
        );
    }

    let mut payload = json!({
        "access_token": access_token,
        "token_type": "Bearer",
        "expires_in": ACCESS_TOKEN_TTL_SECS,
        "scope": effective_scope.canonical(),
    });
    if let Some(rt) = refresh_token {
        payload["refresh_token"] = json!(rt);
    }
    json_no_store(StatusCode::OK, payload)
}

async fn exchange_refresh_token(state: &OAuthState, params: &HashMap<String, String>) -> Response {
    let Some(refresh_token) = params.get("refresh_token").filter(|t| !t.is_empty()) else {
        return oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Missing refresh_token",
        );
    };
    let Some(client_id) = params.get("client_id").filter(|c| is_valid_client_id(c)) else {
        return oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Missing or invalid client_id",
        );
    };
    let resource_param = params.get("resource").map(String::as_str);
    let requested_scope_raw = params.get("scope").map(String::as_str);

    if !is_valid_secret_token(refresh_token, REFRESH_TOKEN_PREFIX) {
        return oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "Invalid refresh token",
        );
    }

    let mut tx = match state.db.begin().await {
        Ok(tx) => tx,
        Err(_) => {
            return oauth_error_json(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Token service temporarily unavailable",
            );
        }
    };

    #[derive(sqlx::FromRow)]
    struct RefreshRow {
        grant_id: Uuid,
        expired: bool,
        rotated_at: Option<DateTime<Utc>>,
        revoked_at: Option<DateTime<Utc>>,
    }

    #[derive(sqlx::FromRow)]
    struct GrantRow {
        client_id: String,
        workspace_id: Uuid,
        actor_id: Uuid,
        actor_key_hash: Vec<u8>,
        granted_by_actor_id: Uuid,
        scope: String,
        audience: String,
        max_lifetime_expired: bool,
        revoked_at: Option<DateTime<Utc>>,
    }

    let old_hash = hash_token(refresh_token);
    let rt = match sqlx::query_as::<_, RefreshRow>(
        r#"SELECT grant_id, (expires_at <= now()) AS expired, rotated_at, revoked_at
           FROM oauth_refresh_tokens
           WHERE token_hash = $1
           FOR UPDATE"#,
    )
    .bind(&old_hash)
    .fetch_optional(&mut *tx)
    .await
    {
        Ok(Some(row)) => row,
        Ok(None) => {
            return oauth_error_json(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "Invalid refresh token",
            );
        }
        Err(_) => {
            return oauth_error_json(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Could not verify refresh token",
            );
        }
    };

    let grant = match sqlx::query_as::<_, GrantRow>(
        r#"SELECT client_id,
                  workspace_id,
                  actor_id,
                  actor_key_hash,
                  granted_by_actor_id,
                  scope,
                  audience,
                  (created_at + interval '30 days' <= now()) AS max_lifetime_expired,
                  revoked_at
           FROM oauth_grants
           WHERE id = $1
           FOR UPDATE"#,
    )
    .bind(rt.grant_id)
    .fetch_optional(&mut *tx)
    .await
    {
        Ok(Some(row)) => row,
        Ok(None) => {
            return oauth_error_json(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "OAuth grant not found",
            );
        }
        Err(_) => {
            return oauth_error_json(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Could not load OAuth grant",
            );
        }
    };

    // OAuth 2.1 §4.3.1: replay of a rotated refresh token revokes the entire grant family.
    if rt.rotated_at.is_some() {
        if revoke_grant_family_tx(
            &mut tx,
            rt.grant_id,
            grant.workspace_id,
            grant.granted_by_actor_id,
            "refresh_token_reuse",
        )
        .await
        .is_err()
            || tx.commit().await.is_err()
        {
            return oauth_error_json(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Could not revoke reused refresh token grant",
            );
        }
        return oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "Refresh token reuse detected; grant revoked",
        );
    }

    if rt.revoked_at.is_some()
        || grant.revoked_at.is_some()
        || rt.expired
        || grant.max_lifetime_expired
        || grant.client_id != *client_id
    {
        return oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "Refresh token is expired, revoked, or does not match client",
        );
    }

    if grant.audience != state.resource || resource_param.is_some_and(|res| res != grant.audience) {
        return oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_target",
            "Requested resource does not match grant audience",
        );
    }

    let Some(grant_scope) = ScopeSet::parse(&grant.scope) else {
        return oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "Stored grant scope is invalid",
        );
    };
    let next_scope = match requested_scope_raw {
        Some(raw) if !raw.trim().is_empty() => match ScopeSet::parse(raw) {
            Some(parsed) if parsed.is_subset_of(grant_scope) => parsed,
            _ => {
                return oauth_error_json(
                    StatusCode::BAD_REQUEST,
                    "invalid_scope",
                    "Requested scope exceeds originally granted scope",
                );
            }
        },
        _ => grant_scope,
    };

    match fetch_client_conn(&mut tx, &grant.client_id).await {
        Ok(Some(c)) if c.grant_types.iter().any(|g| g == "refresh_token") => {}
        Ok(_) => {
            return oauth_error_json(
                StatusCode::BAD_REQUEST,
                "unauthorized_client",
                "Client is not authorized for refresh_token grant",
            );
        }
        Err(_) => {
            return oauth_error_json(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Could not load OAuth client",
            );
        }
    }

    match live_target_actor_exists_tx(
        &mut tx,
        grant.workspace_id,
        grant.actor_id,
        &grant.actor_key_hash,
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => {
            return oauth_error_json(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "Authorized workspace agent is no longer enabled",
            );
        }
        Err(_) => {
            return oauth_error_json(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Could not verify workspace agent",
            );
        }
    }

    let new_access_token = generate_secret(ACCESS_TOKEN_PREFIX);
    let new_refresh_token = generate_secret(REFRESH_TOKEN_PREFIX);
    let new_rt_hash = hash_token(&new_refresh_token);

    if !sqlx::query(
        r#"UPDATE oauth_refresh_tokens
           SET rotated_at = now(), replaced_by_hash = $2
           WHERE token_hash = $1 AND rotated_at IS NULL AND revoked_at IS NULL"#,
    )
    .bind(&old_hash)
    .bind(&new_rt_hash)
    .execute(&mut *tx)
    .await
    .map(|r| r.rows_affected() == 1)
    .unwrap_or(false)
    {
        return oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "Refresh token rotation conflict",
        );
    }

    if sqlx::query(
        r#"INSERT INTO oauth_refresh_tokens(token_hash, grant_id, expires_at)
           SELECT $1, g.id, LEAST(now() + interval '14 days', g.created_at + interval '30 days')
           FROM oauth_grants g
           WHERE g.id = $2"#,
    )
    .bind(&new_rt_hash)
    .bind(rt.grant_id)
    .execute(&mut *tx)
    .await
    .is_err()
    {
        return oauth_error_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "Could not rotate refresh token",
        );
    }

    if insert_access_token_tx(
        &mut tx,
        &hash_token(&new_access_token),
        rt.grant_id,
        next_scope.canonical(),
        &grant.audience,
    )
    .await
    .is_err()
    {
        return oauth_error_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "Could not issue refreshed access token",
        );
    }

    if tx.commit().await.is_err() {
        return oauth_error_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "Could not commit refreshed tokens",
        );
    }

    json_no_store(
        StatusCode::OK,
        json!({
            "access_token": new_access_token,
            "token_type": "Bearer",
            "expires_in": ACCESS_TOKEN_TTL_SECS,
            "scope": next_scope.canonical(),
            "refresh_token": new_refresh_token,
        }),
    )
}

// ---------------------------------------------------------------------------
// Token Revocation (`POST /oauth/revoke`, RFC 7009) & Owner Grant Management
// ---------------------------------------------------------------------------

async fn revoke(State(state): State<OAuthState>, headers: HeaderMap, body: Bytes) -> Response {
    let respond = |resp: Response| with_public_cors(resp, "POST, OPTIONS");
    if headers.contains_key(header::AUTHORIZATION) {
        return respond(oauth_error_json(
            StatusCode::UNAUTHORIZED,
            "invalid_client",
            "Public clients must not send Authorization headers to the revocation endpoint",
        ));
    }
    if body.len() > MAX_FORM_BODY_BYTES
        || !content_type_is(&headers, "application/x-www-form-urlencoded")
    {
        return respond(oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Content-Type must be application/x-www-form-urlencoded",
        ));
    }

    let (params, duplicates) = parse_unique_pairs(&body);
    if !duplicates.is_empty() {
        return respond(oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Duplicate revocation parameter",
        ));
    }
    if params
        .get("client_secret")
        .is_some_and(|secret| !secret.is_empty())
    {
        return respond(oauth_error_json(
            StatusCode::UNAUTHORIZED,
            "invalid_client",
            "Client secrets are not supported for public clients",
        ));
    }
    let Some(token) = params.get("token").filter(|t| !t.is_empty()) else {
        return respond(oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Missing token parameter",
        ));
    };

    let client_filter = match params.get("client_id").filter(|c| !c.is_empty()) {
        Some(cid) => {
            if !is_valid_client_id(cid) {
                return respond(oauth_error_json(
                    StatusCode::BAD_REQUEST,
                    "invalid_client",
                    "Invalid client_id",
                ));
            }
            match fetch_client(&state.db, cid).await {
                Ok(Some(_)) => Some(cid.as_str()),
                Ok(None) => {
                    return respond(oauth_error_json(
                        StatusCode::BAD_REQUEST,
                        "invalid_client",
                        "Unknown client_id",
                    ));
                }
                Err(_) => {
                    return respond(oauth_error_json(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "server_error",
                        "Revocation temporarily unavailable",
                    ));
                }
            }
        }
        None => None,
    };

    if is_valid_secret_token(token, REFRESH_TOKEN_PREFIX) {
        if revoke_by_refresh_token(&state.db, token, client_filter)
            .await
            .is_err()
        {
            return respond(oauth_error_json(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Revocation temporarily unavailable",
            ));
        }
    } else if is_valid_secret_token(token, ACCESS_TOKEN_PREFIX)
        && revoke_by_access_token(&state.db, token, client_filter)
            .await
            .is_err()
    {
        return respond(oauth_error_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "Revocation temporarily unavailable",
        ));
    }

    // RFC 7009 §2.2: always return 200 OK for unknown, already-revoked, or foreign tokens.
    let mut resp = StatusCode::OK.into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp.headers_mut()
        .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    respond(resp)
}

async fn revoke_by_refresh_token(
    db: &PgPool,
    token: &str,
    client_id: Option<&str>,
) -> sqlx::Result<()> {
    let mut tx = db.begin().await?;
    let row: Option<(Uuid, Uuid, Uuid, bool)> = sqlx::query_as(
        r#"SELECT g.id, g.workspace_id, g.granted_by_actor_id, (g.revoked_at IS NULL)
           FROM oauth_refresh_tokens rt
           JOIN oauth_grants g ON g.id = rt.grant_id
           WHERE rt.token_hash = $1
             AND ($2::text IS NULL OR g.client_id = $2)
           FOR UPDATE OF g"#,
    )
    .bind(hash_token(token))
    .bind(client_id)
    .fetch_optional(&mut *tx)
    .await?;

    if let Some((grant_id, workspace_id, granted_by, was_active)) = row {
        if was_active {
            revoke_grant_family_tx(
                &mut tx,
                grant_id,
                workspace_id,
                granted_by,
                "client_revoked_refresh_token",
            )
            .await?;
        } else {
            sqlx::query(
                "UPDATE oauth_refresh_tokens SET revoked_at = coalesce(revoked_at, now()) WHERE grant_id = $1",
            )
            .bind(grant_id)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE oauth_access_tokens SET revoked_at = coalesce(revoked_at, now()) WHERE grant_id = $1",
            )
            .bind(grant_id)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await
}

async fn revoke_by_access_token(
    db: &PgPool,
    token: &str,
    client_id: Option<&str>,
) -> sqlx::Result<()> {
    let mut tx = db.begin().await?;
    let row: Option<(Uuid, Uuid, Uuid, bool)> = sqlx::query_as(
        r#"SELECT g.id, g.workspace_id, g.granted_by_actor_id, (t.revoked_at IS NULL)
           FROM oauth_access_tokens t
           JOIN oauth_grants g ON g.id = t.grant_id
           WHERE t.token_hash = $1
             AND ($2::text IS NULL OR g.client_id = $2)
           FOR UPDATE OF t"#,
    )
    .bind(hash_token(token))
    .bind(client_id)
    .fetch_optional(&mut *tx)
    .await?;

    if let Some((grant_id, workspace_id, granted_by, was_active)) = row
        && was_active
    {
        sqlx::query("UPDATE oauth_access_tokens SET revoked_at = now() WHERE token_hash = $1")
            .bind(hash_token(token))
            .execute(&mut *tx)
            .await?;
        record_oauth_event_tx(
            &mut tx,
            workspace_id,
            granted_by,
            "oauth.revoked",
            json!({
                "grant_id": grant_id,
                "reason": "client_revoked_access_token",
            }),
        )
        .await?;
    }
    tx.commit().await
}

async fn list_grants(State(state): State<OAuthState>, headers: HeaderMap) -> Response {
    let owner = match authenticate_console_admin(&state, &headers, &Method::GET).await {
        Ok(actor) => actor,
        Err(resp) => return resp,
    };

    #[derive(sqlx::FromRow)]
    struct GrantSummaryRow {
        id: Uuid,
        client_id: String,
        client_name: String,
        registration_kind: String,
        actor_id: Uuid,
        actor_name: String,
        scope: String,
        audience: String,
        created_at: DateTime<Utc>,
        revoked_at: Option<DateTime<Utc>>,
    }

    let rows = match sqlx::query_as::<_, GrantSummaryRow>(
        r#"SELECT g.id,
                  g.client_id,
                  c.client_name,
                  c.registration_kind,
                  g.actor_id,
                  a.name AS actor_name,
                  g.scope,
                  g.audience,
                  g.created_at,
                  g.revoked_at
           FROM oauth_grants g
           JOIN oauth_clients c ON c.client_id = g.client_id
           JOIN actors a ON a.workspace_id = g.workspace_id AND a.id = g.actor_id
           WHERE g.workspace_id = $1
           ORDER BY (g.revoked_at IS NULL) DESC, g.created_at DESC
           LIMIT 100"#,
    )
    .bind(owner.workspace_id)
    .fetch_all(&state.db)
    .await
    {
        Ok(rows) => rows,
        Err(_) => {
            return oauth_error_json(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Could not list OAuth grants",
            );
        }
    };

    let grants: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            json!({
                "id": row.id,
                "client_id": row.client_id,
                "client_name": row.client_name,
                "registration_kind": row.registration_kind,
                "actor_id": row.actor_id,
                "actor_name": row.actor_name,
                "scope": row.scope,
                "audience": row.audience,
                "created_at": row.created_at,
                "revoked_at": row.revoked_at,
            })
        })
        .collect();
    json_no_store(StatusCode::OK, json!({"grants": grants}))
}

#[derive(Deserialize)]
struct RevokeGrantRequest {
    grant_id: Option<Uuid>,
    actor_id: Option<Uuid>,
}

async fn revoke_grant(
    State(state): State<OAuthState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let owner = match authenticate_console_admin(&state, &headers, &Method::POST).await {
        Ok(actor) => actor,
        Err(resp) => return resp,
    };
    if body.len() > MAX_FORM_BODY_BYTES || !content_type_is(&headers, "application/json") {
        return oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Content-Type must be application/json",
        );
    }
    let req: RevokeGrantRequest = match serde_json::from_slice(&body) {
        Ok(parsed) => parsed,
        Err(_) => {
            return oauth_error_json(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Invalid JSON revocation payload",
            );
        }
    };

    let target = match (req.grant_id, req.actor_id) {
        (Some(gid), None) if !gid.is_nil() => (Some(gid), None),
        (None, Some(aid)) if !aid.is_nil() => (None, Some(aid)),
        _ => {
            return oauth_error_json(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Provide exactly one non-nil grant_id or actor_id",
            );
        }
    };

    let mut tx = match state.db.begin().await {
        Ok(tx) => tx,
        Err(_) => {
            return oauth_error_json(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Could not revoke OAuth grants",
            );
        }
    };

    let revoked_ids: Vec<Uuid> = match target {
        (Some(gid), None) => {
            match sqlx::query_scalar(
                r#"UPDATE oauth_grants
                   SET revoked_at = now()
                   WHERE workspace_id = $1 AND id = $2 AND revoked_at IS NULL
                   RETURNING id"#,
            )
            .bind(owner.workspace_id)
            .bind(gid)
            .fetch_all(&mut *tx)
            .await
            {
                Ok(ids) => ids,
                Err(_) => {
                    return oauth_error_json(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "server_error",
                        "Could not revoke grant",
                    );
                }
            }
        }
        (None, Some(aid)) => {
            if sqlx::query(
                r#"UPDATE oauth_auth_codes
                   SET used_at = coalesce(used_at, now())
                   WHERE workspace_id = $1 AND actor_id = $2 AND used_at IS NULL"#,
            )
            .bind(owner.workspace_id)
            .bind(aid)
            .execute(&mut *tx)
            .await
            .is_err()
            {
                return oauth_error_json(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "server_error",
                    "Could not revoke actor authorization codes",
                );
            }
            match sqlx::query_scalar(
                r#"UPDATE oauth_grants
                   SET revoked_at = now()
                   WHERE workspace_id = $1 AND actor_id = $2 AND revoked_at IS NULL
                   RETURNING id"#,
            )
            .bind(owner.workspace_id)
            .bind(aid)
            .fetch_all(&mut *tx)
            .await
            {
                Ok(ids) => ids,
                Err(_) => {
                    return oauth_error_json(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "server_error",
                        "Could not revoke actor grants",
                    );
                }
            }
        }
        _ => unreachable!(),
    };

    for gid in &revoked_ids {
        if sqlx::query(
            "UPDATE oauth_access_tokens SET revoked_at = coalesce(revoked_at, now()) WHERE grant_id = $1",
        )
        .bind(gid)
        .execute(&mut *tx)
        .await
        .is_err()
            || sqlx::query(
                "UPDATE oauth_refresh_tokens SET revoked_at = coalesce(revoked_at, now()) WHERE grant_id = $1",
            )
            .bind(gid)
            .execute(&mut *tx)
            .await
            .is_err()
        {
            return oauth_error_json(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Could not revoke grant tokens",
            );
        }
    }

    if !revoked_ids.is_empty()
        && record_oauth_event_tx(
            &mut tx,
            owner.workspace_id,
            owner.id,
            "oauth.revoked",
            json!({
                "grant_ids": revoked_ids,
                "actor_id": target.1,
                "reason": "owner_revoked",
            }),
        )
        .await
        .is_err()
    {
        return oauth_error_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "Could not record grant revocation event",
        );
    }

    if tx.commit().await.is_err() {
        return oauth_error_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "Could not commit grant revocation",
        );
    }

    json_no_store(StatusCode::OK, json!({"revoked_grants": revoked_ids.len()}))
}

async fn authenticate_console_admin(
    state: &OAuthState,
    headers: &HeaderMap,
    method: &Method,
) -> std::result::Result<Actor, Response> {
    let Some(login) = state.login.as_ref().filter(|l| l.origin() == state.issuer) else {
        return Err(oauth_error_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "Owner sign-in is not configured",
        ));
    };
    if !login.console_request(headers, method) {
        return Err(oauth_error_json(
            StatusCode::FORBIDDEN,
            "access_denied",
            "Same-origin console request required",
        ));
    }
    if *method == Method::POST
        && (!same_origin_header(headers, &state.issuer)
            || headers
                .get(&SEC_FETCH_SITE)
                .is_some_and(|v| v.to_str().ok() != Some("same-origin")))
    {
        return Err(oauth_error_json(
            StatusCode::FORBIDDEN,
            "access_denied",
            "Same-origin POST required",
        ));
    }
    let owner = match login.session(&state.db, headers).await {
        Ok(Some(actor)) if actor.human => actor,
        Ok(_) => {
            return Err(oauth_error_json(
                StatusCode::UNAUTHORIZED,
                "access_denied",
                "Owner session required",
            ));
        }
        Err(_) => {
            return Err(oauth_error_json(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Could not verify owner session",
            ));
        }
    };
    let selected = match tenants::select(&state.db, owner, headers).await {
        Ok(actor) => actor,
        Err(_) => {
            return Err(oauth_error_json(
                StatusCode::FORBIDDEN,
                "access_denied",
                "Workspace access denied",
            ));
        }
    };
    match verify_owner_admin(&state.db, &selected).await {
        Ok(Some(_)) => Ok(selected),
        Ok(None) => Err(oauth_error_json(
            StatusCode::FORBIDDEN,
            "access_denied",
            "Workspace owner or admin role required",
        )),
        Err(_) => Err(oauth_error_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "Could not verify workspace role",
        )),
    }
}

// ---------------------------------------------------------------------------
// Database helpers
// ---------------------------------------------------------------------------

async fn fetch_client(db: &PgPool, client_id: &str) -> sqlx::Result<Option<ClientRow>> {
    let mut conn = db.acquire().await?;
    fetch_client_conn(&mut conn, client_id).await
}

async fn fetch_client_conn(
    conn: &mut PgConnection,
    client_id: &str,
) -> sqlx::Result<Option<ClientRow>> {
    sqlx::query_as(
        r#"SELECT client_id, client_name, registration_kind, redirect_uris, grant_types, scope
           FROM oauth_clients
           WHERE client_id = $1"#,
    )
    .bind(client_id)
    .fetch_optional(conn)
    .await
}

async fn verify_owner_admin(db: &PgPool, owner: &Actor) -> sqlx::Result<Option<String>> {
    let mut conn = db.acquire().await?;
    verify_owner_admin_conn(&mut conn, owner).await
}

async fn verify_owner_admin_conn(
    conn: &mut PgConnection,
    owner: &Actor,
) -> sqlx::Result<Option<String>> {
    if !owner.human {
        return Ok(None);
    }
    let row: Option<(String, bool)> = sqlx::query_as(
        r#"SELECT w.name,
                  (
                      a.human
                      AND a.enabled
                      AND NOT EXISTS (SELECT 1 FROM system_actors sa WHERE sa.actor_id = a.id)
                      AND (
                          w.organization_id IS NULL
                          OR EXISTS (
                              SELECT 1
                              FROM workspace_members m
                              WHERE m.workspace_id = w.id
                                AND m.actor_id = a.id
                                AND m.role IN ('owner', 'admin')
                          )
                      )
                  ) AS allowed
           FROM workspaces w
           JOIN actors a ON a.workspace_id = w.id AND a.id = $2
           WHERE w.id = $1"#,
    )
    .bind(owner.workspace_id)
    .bind(owner.id)
    .fetch_optional(conn)
    .await?;
    Ok(row.and_then(|(name, allowed)| allowed.then_some(name)))
}

#[derive(sqlx::FromRow)]
struct AuthorizableWorkspace {
    workspace_id: Uuid,
    workspace_name: String,
    owner_actor_id: Uuid,
    owner_name: String,
}

async fn fetch_authorizable_workspaces(
    db: &PgPool,
    session_owner: &Actor,
) -> sqlx::Result<Vec<AuthorizableWorkspace>> {
    if !session_owner.human {
        return Ok(Vec::new());
    }
    sqlx::query_as(
        r#"SELECT workspace_id, workspace_name, owner_actor_id, owner_name
           FROM (
               SELECT w.id AS workspace_id,
                      w.name AS workspace_name,
                      a.id AS owner_actor_id,
                      a.name AS owner_name,
                      true AS is_home
               FROM workspaces w
               JOIN actors a
                 ON a.workspace_id = w.id
                AND a.id = $2
               LEFT JOIN workspace_members m
                 ON m.workspace_id = w.id
                AND m.actor_id = a.id
               WHERE w.id = $1
                 AND a.human
                 AND a.enabled
                 AND NOT EXISTS (SELECT 1 FROM system_actors sa WHERE sa.actor_id = a.id)
                 AND (
                     w.organization_id IS NULL
                     OR m.role IN ('owner', 'admin')
                 )
               UNION ALL
               SELECT w.id AS workspace_id,
                      w.name AS workspace_name,
                      b.id AS owner_actor_id,
                      b.name AS owner_name,
                      false AS is_home
               FROM workspace_members src
               JOIN actors s
                 ON s.workspace_id = src.workspace_id
                AND s.id = src.actor_id
               JOIN workspace_members dest
                 ON dest.email = src.email
               JOIN actors b
                 ON b.workspace_id = dest.workspace_id
                AND b.id = dest.actor_id
               JOIN workspaces w
                 ON w.id = dest.workspace_id
               WHERE src.workspace_id = $1
                 AND src.actor_id = $2
                 AND dest.workspace_id <> $1
                 AND s.human
                 AND s.enabled
                 AND NOT EXISTS (SELECT 1 FROM system_actors sa WHERE sa.actor_id = s.id)
                 AND b.human
                 AND b.enabled
                 AND NOT EXISTS (SELECT 1 FROM system_actors sa WHERE sa.actor_id = b.id)
                 AND dest.role IN ('owner', 'admin')
           ) allowed
           ORDER BY is_home DESC, workspace_name ASC, workspace_id ASC
           LIMIT 500"#,
    )
    .bind(session_owner.workspace_id)
    .bind(session_owner.id)
    .fetch_all(db)
    .await
}

async fn verify_session_workspace_admin_conn(
    conn: &mut PgConnection,
    session_owner: &Actor,
    target_workspace_id: Uuid,
    expected_owner_actor_id: Uuid,
) -> sqlx::Result<bool> {
    if !session_owner.human {
        return Ok(false);
    }
    if target_workspace_id == session_owner.workspace_id {
        if expected_owner_actor_id != session_owner.id {
            return Ok(false);
        }
        return Ok(verify_owner_admin_conn(conn, session_owner)
            .await?
            .is_some());
    }
    sqlx::query_scalar(
        r#"SELECT EXISTS(
               SELECT 1
               FROM workspace_members src
               JOIN actors s
                 ON s.workspace_id = src.workspace_id
                AND s.id = src.actor_id
               JOIN workspace_members dest
                 ON dest.email = src.email
               JOIN actors b
                 ON b.workspace_id = dest.workspace_id
                AND b.id = dest.actor_id
               WHERE src.workspace_id = $1
                 AND src.actor_id = $2
                 AND dest.workspace_id = $3
                 AND dest.actor_id = $4
                 AND s.human
                 AND s.enabled
                 AND NOT EXISTS (SELECT 1 FROM system_actors sa WHERE sa.actor_id = s.id)
                 AND b.human
                 AND b.enabled
                 AND NOT EXISTS (SELECT 1 FROM system_actors sa WHERE sa.actor_id = b.id)
                 AND dest.role IN ('owner', 'admin')
           )"#,
    )
    .bind(session_owner.workspace_id)
    .bind(session_owner.id)
    .bind(target_workspace_id)
    .bind(expected_owner_actor_id)
    .fetch_one(conn)
    .await
}

async fn fetch_eligible_agents(
    db: &PgPool,
    workspace_id: Uuid,
) -> sqlx::Result<Vec<CandidateActor>> {
    sqlx::query_as(
        r#"SELECT id, name, can_write, can_publish, send_mode, autonomy_mode
           FROM actors
           WHERE workspace_id = $1
             AND NOT human
             AND enabled
             AND NOT EXISTS (SELECT 1 FROM system_actors sa WHERE sa.actor_id = actors.id)
             AND NOT EXISTS (SELECT 1 FROM agency_agent_links al WHERE al.target_actor_id = actors.id)
           ORDER BY name, id"#,
    )
    .bind(workspace_id)
    .fetch_all(db)
    .await
}

#[allow(clippy::too_many_arguments)]
async fn insert_consent_request(
    db: &PgPool,
    csrf_hash: &[u8],
    session_hash: &[u8],
    owner_workspace_id: Uuid,
    owner_actor_id: Uuid,
    client_id: &str,
    redirect_uri: &str,
    requested_scope: &str,
    audience: &str,
    code_challenge: &str,
    state: Option<&str>,
) -> sqlx::Result<()> {
    let mut tx = db.begin().await?;
    sqlx::query("DELETE FROM oauth_consent_requests WHERE expires_at < now() - interval '1 hour'")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        r#"INSERT INTO oauth_consent_requests(
               csrf_hash,
               session_hash,
               owner_workspace_id,
               owner_actor_id,
               client_id,
               redirect_uri,
               requested_scope,
               audience,
               code_challenge,
               state,
               expires_at
           )
           VALUES($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, now() + interval '600 seconds')"#,
    )
    .bind(csrf_hash)
    .bind(session_hash)
    .bind(owner_workspace_id)
    .bind(owner_actor_id)
    .bind(client_id)
    .bind(redirect_uri)
    .bind(requested_scope)
    .bind(audience)
    .bind(code_challenge)
    .bind(state)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

async fn live_target_actor_exists_tx(
    tx: &mut PgConnection,
    workspace_id: Uuid,
    actor_id: Uuid,
    actor_key_hash: &[u8],
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        r#"SELECT EXISTS(
               SELECT 1
               FROM actors
               WHERE workspace_id = $1
                 AND id = $2
                 AND key_hash = $3
                 AND NOT human
                 AND enabled
                 AND NOT EXISTS (SELECT 1 FROM system_actors sa WHERE sa.actor_id = actors.id)
                 AND NOT EXISTS (SELECT 1 FROM agency_agent_links al WHERE al.target_actor_id = actors.id)
           )"#,
    )
    .bind(workspace_id)
    .bind(actor_id)
    .bind(actor_key_hash)
    .fetch_one(tx)
    .await
}

async fn mark_auth_code_used_tx(
    tx: &mut PgConnection,
    code_hash: &[u8],
    grant_id: Option<Uuid>,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE oauth_auth_codes SET used_at = coalesce(used_at, now()), grant_id = coalesce(grant_id, $2) WHERE code_hash = $1",
    )
    .bind(code_hash)
    .bind(grant_id)
    .execute(tx)
    .await?;
    Ok(())
}

async fn insert_access_token_tx(
    tx: &mut PgConnection,
    token_hash: &[u8],
    grant_id: Uuid,
    scope: &str,
    audience: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        r#"INSERT INTO oauth_access_tokens(token_hash, grant_id, scope, audience, expires_at)
           VALUES($1, $2, $3, $4, now() + interval '3600 seconds')"#,
    )
    .bind(token_hash)
    .bind(grant_id)
    .bind(scope)
    .bind(audience)
    .execute(tx)
    .await?;
    Ok(())
}

async fn revoke_grant_family_tx(
    tx: &mut PgConnection,
    grant_id: Uuid,
    workspace_id: Uuid,
    event_actor_id: Uuid,
    reason: &str,
) -> sqlx::Result<()> {
    let changed = sqlx::query(
        "UPDATE oauth_grants SET revoked_at = now() WHERE id = $1 AND revoked_at IS NULL",
    )
    .bind(grant_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    sqlx::query(
        "UPDATE oauth_access_tokens SET revoked_at = coalesce(revoked_at, now()) WHERE grant_id = $1",
    )
    .bind(grant_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE oauth_refresh_tokens SET revoked_at = coalesce(revoked_at, now()) WHERE grant_id = $1",
    )
    .bind(grant_id)
    .execute(&mut *tx)
    .await?;
    if changed == 1 {
        record_oauth_event_tx(
            tx,
            workspace_id,
            event_actor_id,
            "oauth.revoked",
            json!({
                "grant_id": grant_id,
                "reason": reason,
            }),
        )
        .await?;
    }
    Ok(())
}

async fn record_oauth_event_tx(
    tx: &mut PgConnection,
    workspace_id: Uuid,
    actor_id: Uuid,
    kind: &str,
    detail: Value,
) -> sqlx::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::uuid::text, $2))")
        .bind(workspace_id)
        .bind(EVENT_FENCE_SALT)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO events(workspace_id, actor_id, kind, contact_id, detail) VALUES($1, $2, $3, NULL, $4)",
    )
    .bind(workspace_id)
    .bind(actor_id)
    .bind(kind)
    .bind(detail)
    .execute(tx)
    .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// HTML rendering (zero scripts, escaped content, tight CSP)
// ---------------------------------------------------------------------------

const OAUTH_HEAD_BRANDING: &str = concat!(
    r#"<link rel="icon" href="/brand/favicon.svg" type="image/svg+xml">"#,
    r#"<link rel="icon" href="/favicon.ico" sizes="16x16 32x32 48x48">"#,
    r#"<link rel="apple-touch-icon" href="/brand/apple-touch-icon.png">"#,
    r#"<style>"#,
    r#"@font-face{font-family:'Public Sans';font-style:normal;font-weight:100 900;font-display:swap;src:url('/brand/public-sans.woff2') format('woff2')}"#,
    r#"@font-face{font-family:'Public Sans';font-style:italic;font-weight:100 900;font-display:swap;src:url('/brand/public-sans-italic.woff2') format('woff2')}"#,
    r#":root{--hs-ink:#171719;--hs-vermilion:#FF542B;--hs-cream:#FFF2DF;--hs-paper:#FFFFFF;--hs-ember:#B63310;--hs-ember-hover:#9A2B0D;--hs-graphite:#5E5C59;--hs-mist:#F6F5F2;--hs-line:#E6E2DC;--hs-peach:#FFEBE4}"#,
    r#"*,*::before,*::after{box-sizing:border-box}"#,
    r#"body{margin:0;min-height:100vh;padding:2rem 1rem;background:var(--hs-mist);color:var(--hs-ink);font-family:'Public Sans','Helvetica Neue',Arial,sans-serif;font-weight:430;font-size:.96875rem;line-height:1.55;letter-spacing:-.01em;-webkit-font-smoothing:antialiased}"#,
    r#".card{max-width:36rem;margin:0 auto;background:var(--hs-paper);border:1px solid var(--hs-line);border-top:4px solid var(--hs-vermilion);border-radius:16px;padding:1.75rem;box-shadow:0 1px 3px rgba(23,23,25,.05)}"#,
    r#".card.wide{max-width:40rem}"#,
    r#".brand-head{margin:0 0 1.5rem;padding-bottom:1.125rem;border-bottom:1px solid var(--hs-line)}"#,
    r#".brand-link{display:inline-flex;align-items:center;text-decoration:none;border-radius:8px}"#,
    r#".brand-logo{display:block;width:156px;height:41px;max-width:100%}"#,
    r#"h1{margin:.625rem 0 .75rem;font-size:1.625rem;line-height:1.18;font-weight:680;letter-spacing:-.035em;color:var(--hs-ink)}"#,
    r#"p{margin:.75rem 0;color:var(--hs-graphite)}"#,
    r#"strong{color:var(--hs-ink);font-weight:620}"#,
    r#"code{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:.875em;color:var(--hs-ink);background:var(--hs-paper);padding:.05rem .3rem;border-radius:4px;border:1px solid var(--hs-line)}"#,
    r#".badge{display:inline-block;padding:.2rem .65rem;border-radius:999px;font-size:.8125rem;line-height:1.385;font-weight:600;background:var(--hs-peach);color:var(--hs-ember)}"#,
    r#".badge.unverified{background:var(--hs-cream);color:var(--hs-ink);border:1px solid var(--hs-line)}"#,
    r#".meta{font-size:.875rem;background:var(--hs-mist);border:1px solid var(--hs-line);border-radius:8px;padding:.85rem 1rem;margin:1rem 0;word-break:break-word;overflow-wrap:anywhere;color:var(--hs-ink)}"#,
    r#".meta div+div{margin-top:.45rem}"#,
    r#".ws-form{margin:1.25rem 0;padding-bottom:1.25rem;border-bottom:1px solid var(--hs-line)}"#,
    r#".field,.opt{display:block;margin:.85rem 0;color:var(--hs-ink);font-weight:500}"#,
    r#".opt{font-weight:430;display:flex;align-items:flex-start;gap:.55rem;cursor:pointer}"#,
    r#".opt input{margin-top:.25rem;flex:none;accent-color:var(--hs-ember)}"#,
    r#"select{display:block;width:100%;margin-top:.4rem;padding:.6rem .75rem;min-height:44px;border-radius:8px;border:1px solid var(--hs-line);background:var(--hs-paper);color:var(--hs-ink);font:inherit}"#,
    r#"fieldset{border:1px solid var(--hs-line);border-radius:8px;padding:.85rem 1rem;margin:1.1rem 0;background:var(--hs-paper)}"#,
    r#"legend{padding:0 .35rem;font-weight:620;font-size:.875rem;color:var(--hs-ink)}"#,
    r#".actions{display:flex;flex-wrap:wrap;gap:.75rem;margin-top:1.35rem}"#,
    r#"button,.btn{display:inline-flex;align-items:center;justify-content:center;min-height:44px;padding:.65rem 1.15rem;border-radius:8px;border:1px solid transparent;text-decoration:none;font:620 .9375rem/1.333 'Public Sans','Helvetica Neue',Arial,sans-serif;letter-spacing:-.01em;cursor:pointer}"#,
    r#".pri{background:var(--hs-ember);color:var(--hs-paper)}"#,
    r#".pri:hover{background:var(--hs-ember-hover)}"#,
    r#".sec{background:var(--hs-mist);color:var(--hs-ink);border-color:var(--hs-line)}"#,
    r#".sec:hover{background:#EAE6DF}"#,
    r#".warn{margin:1rem 0;padding:.85rem 1rem;border-radius:8px;background:var(--hs-cream);border:1px solid var(--hs-line);color:var(--hs-ember);font-weight:500}"#,
    r#"a:focus-visible,button:focus-visible,select:focus-visible,input:focus-visible{outline:2px solid var(--hs-ember);outline-offset:2px}"#,
    r#"@media(max-width:480px){body{padding:1rem .75rem}.card{padding:1.25rem}.actions{flex-direction:column}.actions button,.actions .btn{width:100%}}"#,
    r#"</style>"#,
);

const OAUTH_BRAND_HEADER: &str = r#"<header class="brand-head"><a class="brand-link" href="/" aria-label="Harksome home"><img class="brand-logo" src="/brand/lockup.svg" width="156" height="41" alt="Harksome"></a></header>"#;

fn render_sign_in_required(client_name: &str, reload_path: &str) -> Response {
    let client = escape_html(client_name);
    let reload = escape_html(reload_path);
    let body = format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Sign in to Harksome</title>{OAUTH_HEAD_BRANDING}</head><body><main class="card">{OAUTH_BRAND_HEADER}<h1>Sign in to Harksome</h1><p>Sign in as a workspace owner or admin before authorizing <strong>{client}</strong>.</p><div class="actions"><a class="btn pri" href="/">Open Harksome sign-in</a><a class="btn sec" href="{reload}">Reload after signing in</a></div></main></body></html>"#
    );
    html_response(StatusCode::OK, body, "form-action 'none'")
}

#[allow(clippy::too_many_arguments)]
fn render_consent_page(
    client: &ClientRow,
    redirect: &RedirectInfo,
    audience: &str,
    code_challenge: &str,
    state_param: Option<&str>,
    allowed_workspaces: &[AuthorizableWorkspace],
    selected_workspace: &AuthorizableWorkspace,
    requested_scope: ScopeSet,
    candidates: &[CandidateActor],
    csrf_token: &str,
) -> Response {
    let client_name = escape_html(&client.client_name);
    let (trust_badge, trust_class) = if client.registration_kind == "static" {
        ("Approved built-in client", "badge")
    } else {
        (
            "Dynamically registered client (unverified)",
            "badge unverified",
        )
    };
    let redirect_escaped = escape_html(&redirect.raw);
    let audience_escaped = escape_html(audience);
    let workspace_escaped = escape_html(&selected_workspace.workspace_name);
    let owner_escaped = escape_html(&selected_workspace.owner_name);
    let selected_ws_id = selected_workspace.workspace_id;
    let csrf_escaped = escape_html(csrf_token);

    let workspace_picker = if allowed_workspaces.len() > 1 {
        let mut ws_options = String::new();
        for ws in allowed_workspaces {
            let selected_attr = if ws.workspace_id == selected_ws_id {
                " selected"
            } else {
                ""
            };
            ws_options.push_str(&format!(
                r#"<option value="{}"{selected_attr}>{}</option>"#,
                ws.workspace_id,
                escape_html(&ws.workspace_name),
            ));
        }
        let state_input = match state_param {
            Some(st) => format!(
                r#"<input type="hidden" name="state" value="{}">"#,
                escape_html(st)
            ),
            None => String::new(),
        };
        let client_id_escaped = escape_html(&client.client_id);
        let challenge_escaped = escape_html(code_challenge);
        let requested_scope_canonical = requested_scope.canonical();
        format!(
            r#"<form method="get" action="/oauth/authorize" class="ws-form"><input type="hidden" name="response_type" value="code"><input type="hidden" name="client_id" value="{client_id_escaped}"><input type="hidden" name="redirect_uri" value="{redirect_escaped}"><input type="hidden" name="code_challenge" value="{challenge_escaped}"><input type="hidden" name="code_challenge_method" value="S256"><input type="hidden" name="scope" value="{requested_scope_canonical}"><input type="hidden" name="resource" value="{audience_escaped}">{state_input}<label class="field">Workspace<select name="workspace_id">{ws_options}</select></label><button type="submit" class="sec">Switch workspace</button></form>"#
        )
    } else {
        String::new()
    };

    let mut actor_options = String::new();
    for actor in candidates {
        let perms = describe_actor_permissions(actor);
        actor_options.push_str(&format!(
            r#"<option value="{}">{} ({})</option>"#,
            actor.id,
            escape_html(&actor.name),
            escape_html(&perms),
        ));
    }

    let scope_control = if requested_scope.write {
        let write_value = requested_scope.canonical();
        format!(
            r#"<fieldset><legend>Access scope</legend><label class="opt"><input type="radio" name="scope" value="{SCOPE_READ}" checked><span>Read only (<code>{SCOPE_READ}</code>)</span></label><label class="opt"><input type="radio" name="scope" value="{write_value}"><span>Read and write (<code>{write_value}</code>, enforced by the chosen agent's permissions and active owner mandates)</span></label></fieldset>"#
        )
    } else {
        format!(
            r#"<input type="hidden" name="scope" value="{SCOPE_READ}"><p><strong>Scope:</strong> <code>{SCOPE_READ}</code> (read only)</p>"#
        )
    };

    let form_body = if candidates.is_empty() {
        r#"<p class="warn">No enabled non-human agents exist in this workspace. Create or enable an agent in Harksome first.</p><div class="actions"><button type="submit" name="decision" value="deny" class="sec">Deny</button></div>"#.to_owned()
    } else {
        format!(
            r#"<label class="field">Workspace agent<select name="actor_id" required>{actor_options}</select></label>{scope_control}<div class="actions"><button type="submit" name="decision" value="approve" class="pri">Authorize</button><button type="submit" name="decision" value="deny" class="sec">Deny</button></div>"#
        )
    };

    let html = format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Authorize MCP client · Harksome</title>{OAUTH_HEAD_BRANDING}</head><body><main class="card wide">{OAUTH_BRAND_HEADER}<span class="{trust_class}">{trust_badge}</span><h1>Authorize {client_name}</h1><p>Signed in as <strong>{owner_escaped}</strong> in workspace <strong>{workspace_escaped}</strong>.</p><div class="meta"><div><strong>MCP resource:</strong> <code>{audience_escaped}</code></div><div><strong>Redirect URI:</strong> <code>{redirect_escaped}</code></div></div>{workspace_picker}<form method="post" action="/oauth/authorize"><input type="hidden" name="csrf_token" value="{csrf_escaped}"><input type="hidden" name="workspace_id" value="{selected_ws_id}">{form_body}</form></main></body></html>"#
    );

    let form_action = format!("form-action 'self' {}", redirect.csp_origin);
    html_response(StatusCode::OK, html, &form_action)
}

fn describe_actor_permissions(actor: &CandidateActor) -> String {
    if !actor_can_write_any(actor.can_write, actor.can_publish, &actor.send_mode) {
        return "read-only".to_owned();
    }
    let mut parts = Vec::new();
    if actor.can_write {
        parts.push("write".to_owned());
    }
    if actor.can_publish {
        parts.push("publish".to_owned());
    }
    if actor.send_mode != "deny" {
        parts.push(format!("send: {}", actor.autonomy_mode));
    }
    parts.join(", ")
}

fn html_error(status: StatusCode, message: &str) -> Response {
    let escaped = escape_html(message);
    let body = format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Authorization error · Harksome</title>{OAUTH_HEAD_BRANDING}</head><body><main class="card">{OAUTH_BRAND_HEADER}<h1>Authorization error</h1><p>{escaped}</p></main></body></html>"#
    );
    html_response(status, body, "form-action 'none'")
}

fn html_response(status: StatusCode, body: String, form_action: &str) -> Response {
    let mut resp = (status, Html(body)).into_response();
    let h = resp.headers_mut();
    let csp = format!(
        "default-src 'none'; style-src 'unsafe-inline'; img-src 'self'; font-src 'self'; frame-ancestors 'none'; object-src 'none'; base-uri 'none'; {form_action}"
    );
    if let Ok(val) = HeaderValue::from_str(&csp) {
        h.insert(header::CONTENT_SECURITY_POLICY, val);
    }
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(X_ROBOTS_TAG, HeaderValue::from_static("noindex, nofollow"));
    resp
}

fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn build_authorize_reload_path(
    client_id: &str,
    redirect_uri: &str,
    code_challenge: &str,
    scope: &str,
    resource: &str,
    state: Option<&str>,
    workspace_id: Option<Uuid>,
) -> String {
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    ser.append_pair("response_type", "code")
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("code_challenge", code_challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("scope", scope)
        .append_pair("resource", resource);
    if let Some(st) = state {
        ser.append_pair("state", st);
    }
    if let Some(ws) = workspace_id {
        ser.append_pair("workspace_id", &ws.to_string());
    }
    format!("/oauth/authorize?{}", ser.finish())
}

// ---------------------------------------------------------------------------
// Redirect, JSON & Validation Helpers
// ---------------------------------------------------------------------------

struct RedirectInfo {
    raw: String,
    parsed: Url,
    csp_origin: String,
}

fn is_loopback_http_url(url: &Url) -> bool {
    url.scheme() == "http"
        && match url.host() {
            Some(Host::Ipv4(ip)) => ip == Ipv4Addr::LOCALHOST,
            Some(Host::Ipv6(ip)) => ip == Ipv6Addr::LOCALHOST,
            Some(Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
            None => false,
        }
}

/// Match a requested `redirect_uri` against a registered callback URI.
/// Loopback HTTP URIs (`localhost`, `127.0.0.1`, `[::1]`) ignore the port per RFC 8252 §7.3
/// while matching scheme, host, and path. HTTPS URIs require exact string equality.
fn redirect_uri_matches(registered: &str, requested: &str) -> bool {
    if registered == requested {
        return true;
    }
    let (Ok(reg), Ok(req)) = (Url::parse(registered), Url::parse(requested)) else {
        return false;
    };
    if !is_loopback_http_url(&reg) || !is_loopback_http_url(&req) {
        return false;
    }
    if req.port() == Some(0)
        || (req.as_str() != requested && format!("{requested}/") != req.as_str())
    {
        return false;
    }
    reg.username().is_empty()
        && reg.password().is_none()
        && reg.query().is_none()
        && reg.fragment().is_none()
        && req.username().is_empty()
        && req.password().is_none()
        && req.query().is_none()
        && req.fragment().is_none()
        && reg.host() == req.host()
        && reg.path() == req.path()
}

fn validate_redirect_uri(
    raw: &str,
    own_host: &str,
    allowed_https_hosts: Option<&[String]>,
) -> std::result::Result<RedirectInfo, &'static str> {
    if raw.is_empty()
        || raw.len() > MAX_REDIRECT_URI_BYTES
        || raw
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace() || b == b'\\')
    {
        return Err("Invalid redirect_uri characters or length");
    }
    let parsed = Url::parse(raw).map_err(|_| "Malformed redirect_uri")?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("redirect_uri must not contain userinfo");
    }
    if parsed.fragment().is_some() {
        return Err("redirect_uri must not contain a fragment");
    }
    if parsed.query().is_some() {
        return Err("redirect_uri must not contain a query string");
    }
    if parsed.as_str() != raw && format!("{raw}/") != parsed.as_str() {
        return Err("redirect_uri must be in canonical form");
    }
    if parsed.port() == Some(0) {
        return Err("redirect_uri port must be non-zero");
    }

    let csp_origin = match parsed.scheme() {
        "http" => {
            if !is_loopback_http_url(&parsed) {
                return Err("http redirect_uri is only permitted for loopback addresses");
            }
            format_origin(&parsed)
        }
        "https" => {
            let Some(Host::Domain(domain)) = parsed.host() else {
                return Err("https redirect_uri must use a DNS hostname");
            };
            if !is_valid_public_redirect_host(domain, own_host) {
                return Err("https redirect_uri host is not permitted");
            }
            if let Some(allowlist) = allowed_https_hosts
                && !allowlist.iter().any(|h| h.eq_ignore_ascii_case(domain))
            {
                return Err("https redirect_uri host is not in allowed redirect hosts");
            }
            format_origin(&parsed)
        }
        _ => return Err("redirect_uri must use https or loopback http"),
    };

    Ok(RedirectInfo {
        raw: raw.to_owned(),
        parsed,
        csp_origin,
    })
}

fn format_origin(url: &Url) -> String {
    let scheme = url.scheme();
    let host = url.host_str().unwrap_or_default();
    match url.port() {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    }
}

fn is_valid_public_redirect_host(host: &str, own_host: &str) -> bool {
    let Some(norm) = normalize_domain(host) else {
        return false;
    };
    if !norm.contains('.') || norm == own_host {
        return false;
    }
    if norm == "localhost"
        || norm.ends_with(".localhost")
        || norm.ends_with(".local")
        || norm.ends_with(".internal")
        || norm.ends_with(".arpa")
    {
        return false;
    }
    true
}

fn redirect_oauth_code(redirect: &RedirectInfo, code: &str, state: Option<&str>) -> Response {
    let mut url = redirect.parsed.clone();
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("code", code);
        if let Some(st) = state {
            pairs.append_pair("state", st);
        }
    }
    build_redirect_response(StatusCode::SEE_OTHER, redirect, url)
}

fn redirect_oauth_error(
    redirect: &RedirectInfo,
    status: StatusCode,
    error: &str,
    description: &str,
    state: Option<&str>,
) -> Response {
    let mut url = redirect.parsed.clone();
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("error", error);
        pairs.append_pair("error_description", description);
        if let Some(st) = state {
            pairs.append_pair("state", st);
        }
    }
    build_redirect_response(status, redirect, url)
}

fn build_redirect_response(status: StatusCode, expected: &RedirectInfo, target: Url) -> Response {
    if target.scheme() != expected.parsed.scheme()
        || target.host_str() != expected.parsed.host_str()
        || target.port() != expected.parsed.port()
        || target.path() != expected.parsed.path()
        || target.fragment().is_some()
    {
        return html_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Redirect validation failed.",
        );
    }
    let Ok(location) = HeaderValue::from_str(target.as_str()) else {
        return html_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Invalid redirect target.",
        );
    };
    let mut resp = status.into_response();
    let h = resp.headers_mut();
    h.insert(header::LOCATION, location);
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    resp
}

fn json_no_store(status: StatusCode, body: Value) -> Response {
    let mut resp = (status, Json(body)).into_response();
    let h = resp.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp
}

fn oauth_error_json(status: StatusCode, error: &str, description: &str) -> Response {
    json_no_store(
        status,
        json!({
            "error": error,
            "error_description": description,
        }),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ScopeSet {
    read: bool,
    write: bool,
}

impl ScopeSet {
    fn parse(raw: &str) -> Option<Self> {
        let mut read = false;
        let mut write = false;
        let mut count = 0usize;
        for token in raw.split_ascii_whitespace() {
            count += 1;
            if count > 8 {
                return None;
            }
            match token {
                SCOPE_READ => read = true,
                SCOPE_WRITE => write = true,
                _ => return None,
            }
        }
        (read || write).then_some(Self { read, write })
    }

    fn allows_read(self) -> bool {
        self.read || self.write
    }

    fn is_subset_of(self, allowed: Self) -> bool {
        (!self.read || allowed.allows_read()) && (!self.write || allowed.write)
    }

    fn canonical(self) -> &'static str {
        match (self.read, self.write) {
            (true, true) => "mcp:read mcp:write",
            (true, false) => SCOPE_READ,
            (false, true) => SCOPE_WRITE,
            (false, false) => SCOPE_READ,
        }
    }
}

fn normalize_grant_types(
    raw: Option<Vec<String>>,
) -> std::result::Result<Vec<String>, &'static str> {
    let list = raw.unwrap_or_else(|| vec!["authorization_code".to_owned()]);
    if list.is_empty() || list.len() > 4 {
        return Err("Invalid grant_types");
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in list {
        if !matches!(item.as_str(), "authorization_code" | "refresh_token") {
            return Err("Only authorization_code and refresh_token grant_types are supported");
        }
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    if !seen.contains("authorization_code") {
        return Err("grant_types must include authorization_code");
    }
    Ok(out)
}

fn normalize_response_types(
    raw: Option<Vec<String>>,
) -> std::result::Result<Vec<String>, &'static str> {
    let list = raw.unwrap_or_else(|| vec!["code".to_owned()]);
    if list.is_empty() || list.iter().any(|r| r != "code") {
        return Err("Only response_types=[\"code\"] is supported");
    }
    Ok(vec!["code".to_owned()])
}

fn allowed_redirect_hosts_from_env() -> Option<Vec<String>> {
    let raw = env::var(ALLOWED_REDIRECT_HOSTS_ENV).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut hosts = Vec::new();
    for entry in trimmed.split(',') {
        let candidate = entry.trim();
        if candidate.is_empty() {
            continue;
        }
        match normalize_domain(candidate) {
            Some(host) => hosts.push(host),
            None => {
                eprintln!(
                    "Invalid {ALLOWED_REDIRECT_HOSTS_ENV} entry; blocking non-loopback HTTPS DCR redirects."
                );
                return Some(Vec::new());
            }
        }
    }
    Some(hosts)
}

fn normalize_domain(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 253 {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with('.') || lower.ends_with('.') || lower.contains("..") {
        return None;
    }
    for label in lower.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return None;
        }
    }
    Some(lower)
}

fn canonical_resource(host: &str) -> String {
    format!("https://{host}/mcp")
}

fn is_canonical_resource(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("https://") else {
        return false;
    };
    let Some(host) = rest.strip_suffix("/mcp") else {
        return false;
    };
    normalize_domain(host).as_deref() == Some(host)
}

fn is_valid_client_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && !value.contains("://")
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn is_valid_state(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_STATE_BYTES
        && value.bytes().all(|b| (0x20..=0x7E).contains(&b))
}

fn is_valid_s256_challenge(value: &str) -> bool {
    if value.len() != 43 {
        return false;
    }
    let Ok(decoded) = URL_SAFE_NO_PAD.decode(value) else {
        return false;
    };
    decoded.len() == 32 && URL_SAFE_NO_PAD.encode(&decoded) == value
}

fn is_valid_pkce_verifier(value: &str) -> bool {
    (43..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
}

fn s256_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn actor_can_write_any(can_write: bool, can_publish: bool, send_mode: &str) -> bool {
    can_write || can_publish || send_mode != "deny"
}

fn generate_secret(prefix: &str) -> String {
    format!(
        "{prefix}{}{}",
        Uuid::new_v4().simple(),
        Uuid::new_v4().simple()
    )
}

fn is_valid_secret_token(value: &str, prefix: &str) -> bool {
    let Some(hex_part) = value.strip_prefix(prefix) else {
        return false;
    };
    hex_part.len() == 64
        && hex_part
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn hash_token(token: &str) -> Vec<u8> {
    let mut hasher = Sha256::new();
    hasher.update(TOKEN_HASH_DOMAIN);
    hasher.update(token.as_bytes());
    hasher.finalize().to_vec()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn same_origin_header(headers: &HeaderMap, expected_origin: &str) -> bool {
    headers.get_all(header::ORIGIN).iter().count() == 1
        && headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) == Some(expected_origin)
}

fn content_type_is(headers: &HeaderMap, expected: &str) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|ct| ct.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case(expected))
}

fn parse_unique_pairs(input: &[u8]) -> (HashMap<String, String>, HashSet<String>) {
    let mut map = HashMap::new();
    let mut duplicates = HashSet::new();
    for (k, v) in url::form_urlencoded::parse(input) {
        let key = k.into_owned();
        match map.entry(key) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(v.into_owned());
            }
            std::collections::hash_map::Entry::Occupied(entry) => {
                duplicates.insert(entry.key().clone());
            }
        }
    }
    (map, duplicates)
}

#[cfg(test)]
#[path = "oauth_test.rs"]
mod tests;
