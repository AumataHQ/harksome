//! Self-service Resend sending domain onboarding per workspace.
//!
//! Security and isolation invariants:
//! - Authorized human workspace owners/admins only (re-checked against live `actors` and
//!   `workspace_members` rows; agents, disabled actors, and lower roles fail closed).
//! - Uses exclusively the workspace's optional server-only `domains_key_ref` from
//!   `COMET_RESEND_TENANTS` or the global optional `COMET_RESEND_DOMAINS_KEY`; never reads or
//!   falls back to `COMET_RESEND_API_KEY` or any tenant sending `api_key_ref`.
//! - Strictly pins `https://api.resend.com/domains` in production with HTTPS-only transport,
//!   redirects disabled, automatic retries disabled, explicit timeouts, bounded response sizes,
//!   and redacted credentials (no secrets or raw upstream bodies logged or returned).
//! - When no domains key is configured, allows local `draft` status with no global cross-tenant
//!   reservation and zero external HTTP calls.
//! - Protects existing domains and fails closed: blocks the platform's `COMET_RESEND_FROM`
//!   domain and domains statically assigned to other tenant routes, enforces unique cross-tenant
//!   domain reservation upon registration, enforces any server-pinned domain/from on the
//!   workspace's route, never lists or adopts pre-existing Resend domains, and never deletes
//!   Resend domains.
//! - Never enables delivery switches and never modifies `sender_accounts`; verified rows in
//!   `workspace_sender_domains` supply the verified sending identity for workspaces explicitly
//!   authorized in `COMET_RESEND_TENANTS`.

use anyhow::{Result, anyhow, bail, ensure};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use reqwest::{Client, StatusCode, redirect};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use std::fmt;
use std::sync::OnceLock;
use std::time::Duration;
use url::Url;
use uuid::Uuid;

const DOMAINS_KEY_ENV: &str = "COMET_RESEND_DOMAINS_KEY";
#[cfg(test)]
const PLATFORM_FROM_ENV: &str = "COMET_RESEND_FROM";

const RESEND_API_HOST: &str = "api.resend.com";
const RESEND_API_ORIGIN: &str = "https://api.resend.com";
const RESEND_DOMAINS_PATH: &str = "/domains";
const RESEND_DOMAINS_URL: &str = "https://api.resend.com/domains";

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

const MIN_API_KEY_BYTES: usize = 4;
const MAX_API_KEY_BYTES: usize = 256;
const MAX_RESPONSE_BODY_BYTES: usize = 65_536;
const MAX_DNS_RECORDS: usize = 64;
const MAX_RECORD_TYPE_BYTES: usize = 32;
const MAX_RECORD_NAME_BYTES: usize = 512;
const MAX_RECORD_VALUE_BYTES: usize = 4_096;

/// Verified, reserved workspace sending identity from `workspace_sender_domains`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VerifiedWorkspaceSender {
    pub domain: String,
    pub from_address: String,
}

#[derive(sqlx::FromRow)]
struct VerifiedSenderRow {
    domain: String,
    from_address: String,
    provider_domain_id: Option<String>,
}

/// Load the workspace's verified, reserved sending domain from `workspace_sender_domains`.
/// Returns `Ok(None)` when no row exists or the domain is not currently `verified`.
pub(crate) async fn verified_workspace_sender(
    conn: &mut PgConnection,
    workspace_id: Uuid,
) -> Result<Option<VerifiedWorkspaceSender>> {
    let row = sqlx::query_as::<_, VerifiedSenderRow>(
        r#"SELECT domain, from_address, provider_domain_id
        FROM workspace_sender_domains
        WHERE workspace_id = $1
          AND status = 'verified'
          AND reserved = true
          AND provider_domain_id IS NOT NULL
          AND verified_at IS NOT NULL"#,
    )
    .bind(workspace_id)
    .fetch_optional(conn)
    .await?;

    let Some(row) = row else {
        return Ok(None);
    };
    if row
        .provider_domain_id
        .as_deref()
        .and_then(parse_canonical_uuid)
        .is_none()
    {
        return Ok(None);
    }
    let Ok(from_address) = crate::resend::validate_bare_email("from_address", &row.from_address)
    else {
        return Ok(None);
    };
    let Some((_, addr_domain)) = from_address.split_once('@') else {
        return Ok(None);
    };
    if addr_domain == "localhost"
        || addr_domain.ends_with(".localhost")
        || !addr_domain.eq_ignore_ascii_case(&row.domain)
    {
        return Ok(None);
    }
    Ok(Some(VerifiedWorkspaceSender {
        domain: addr_domain.to_owned(),
        from_address,
    }))
}

/// Handle self-service Resend sending domain setup for authorized workspace admins/owners.
///
/// Supported actions:
/// - `sender_status`: returns `{domain, from_address, status, records, configured}` or nulls
///   with `configured: false`.
/// - `sender_save_domain`: validates `{from_address}`, saves a local draft if unconfigured, or
///   reserves and registers the exact unique domain for this workspace when configured.
/// - `sender_verify_domain`: submits/checks verification via `https://api.resend.com/domains`.
pub(crate) async fn manage(
    db: &PgPool,
    a: &crate::Actor,
    action: &str,
    input: &Value,
) -> Result<Value> {
    ensure!(input.is_object(), "Arguments must be an object");
    let (runtime, constraints) = resolve_runtime_and_constraints(a.workspace_id);
    match action {
        "sender_status" => sender_status(db, a, &runtime).await,
        "sender_save_domain" => sender_save_domain(db, a, input, &runtime, &constraints).await,
        "sender_verify_domain" => sender_verify_domain(db, a, &runtime, &constraints).await,
        _ => bail!("Unknown sender setup action"),
    }
}

// ---------------------------------------------------------------------------
// Configuration, secret redaction & endpoint pinning
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, Eq)]
struct DomainsApiKey(String);

impl DomainsApiKey {
    fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for DomainsApiKey {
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

#[derive(Clone)]
struct DomainsConfig {
    endpoint: Url,
    endpoint_mode: EndpointMode,
    api_key: DomainsApiKey,
    connect_timeout: Duration,
    request_timeout: Duration,
}

impl fmt::Debug for DomainsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DomainsConfig")
            .field("endpoint", &self.endpoint.as_str())
            .field("endpoint_mode", &self.endpoint_mode)
            .field("api_key", &self.api_key)
            .field("connect_timeout", &self.connect_timeout)
            .field("request_timeout", &self.request_timeout)
            .finish()
    }
}

impl DomainsConfig {
    #[cfg(test)]
    fn loopback_for_testing(base_url: &str, api_key: &str) -> Result<Self> {
        let endpoint = validate_loopback_endpoint(base_url)?;
        let api_key = validate_domains_api_key(api_key)?;
        Ok(Self {
            endpoint,
            endpoint_mode: EndpointMode::LoopbackHttpOnly,
            api_key,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
        })
    }

    fn verify_pinned_url(&self, url: &Url, expected_path: &str) -> Result<()> {
        if url.path() != expected_path || url.query().is_some() || url.fragment().is_some() {
            bail!("Resend domains endpoint path validation failed");
        }
        match self.endpoint_mode {
            EndpointMode::ProductionHttpsOnly => {
                let expected_full = format!("{RESEND_API_ORIGIN}{expected_path}");
                if url.scheme() != "https"
                    || url.host_str() != Some(RESEND_API_HOST)
                    || url.port().is_some()
                    || !url.username().is_empty()
                    || url.password().is_some()
                    || url.as_str() != expected_full
                {
                    bail!("Resend domains endpoint failed host pinning check");
                }
            }
            #[cfg(test)]
            EndpointMode::LoopbackHttpOnly => {
                if url.scheme() != "http" || !is_loopback_host(url) {
                    bail!("Resend domains test endpoint must remain on loopback HTTP");
                }
            }
        }
        Ok(())
    }

    fn create_domain_url(&self) -> Result<Url> {
        let url = self
            .endpoint
            .join(RESEND_DOMAINS_PATH)
            .map_err(|_| anyhow!("Failed to construct Resend domains URL"))?;
        self.verify_pinned_url(&url, RESEND_DOMAINS_PATH)?;
        if self.endpoint_mode == EndpointMode::ProductionHttpsOnly
            && url.as_str() != RESEND_DOMAINS_URL
        {
            bail!("Resend domains URL failed exact pin check");
        }
        Ok(url)
    }

    fn domain_url(&self, domain_id: &str) -> Result<Url> {
        let canonical = parse_canonical_uuid(domain_id)
            .ok_or_else(|| anyhow!("Invalid Resend domain identifier"))?;
        let path = format!("{RESEND_DOMAINS_PATH}/{canonical}");
        let url = self
            .endpoint
            .join(&path)
            .map_err(|_| anyhow!("Failed to construct Resend domain status URL"))?;
        self.verify_pinned_url(&url, &path)?;
        Ok(url)
    }

    fn verify_domain_url(&self, domain_id: &str) -> Result<Url> {
        let canonical = parse_canonical_uuid(domain_id)
            .ok_or_else(|| anyhow!("Invalid Resend domain identifier"))?;
        let path = format!("{RESEND_DOMAINS_PATH}/{canonical}/verify");
        let url = self
            .endpoint
            .join(&path)
            .map_err(|_| anyhow!("Failed to construct Resend domain verify URL"))?;
        self.verify_pinned_url(&url, &path)?;
        Ok(url)
    }
}

#[derive(Clone, Debug)]
enum ConfigState {
    Unconfigured,
    Invalid(&'static str),
    Configured(DomainsConfig),
}

#[derive(Clone, Debug)]
struct RuntimeConfig {
    provider: ConfigState,
    platform_domain: Option<String>,
}

impl RuntimeConfig {
    #[cfg(test)]
    fn from_lookup<F>(lookup: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let platform_domain = lookup(PLATFORM_FROM_ENV).and_then(|raw| {
            let email = crate::resend::validate_bare_email("platform_from", raw.trim()).ok()?;
            email.split_once('@').map(|(_, domain)| domain.to_owned())
        });

        let provider = match lookup(DOMAINS_KEY_ENV) {
            None => ConfigState::Unconfigured,
            Some(raw) if raw.is_empty() => ConfigState::Unconfigured,
            Some(raw) => match (pinned_production_endpoint(), validate_domains_api_key(&raw)) {
                (Ok(endpoint), Ok(api_key)) => ConfigState::Configured(DomainsConfig {
                    endpoint,
                    endpoint_mode: EndpointMode::ProductionHttpsOnly,
                    api_key,
                    connect_timeout: DEFAULT_CONNECT_TIMEOUT,
                    request_timeout: DEFAULT_REQUEST_TIMEOUT,
                }),
                _ => ConfigState::Invalid("COMET_RESEND_DOMAINS_KEY is invalid"),
            },
        };

        Self {
            provider,
            platform_domain,
        }
    }

    fn is_configured(&self) -> bool {
        matches!(self.provider, ConfigState::Configured(_))
    }
}

#[derive(Clone, Debug, Default)]
struct RouteConstraints {
    invalid: bool,
    pinned_domain: Option<String>,
    pinned_from: Option<String>,
    claimed_by_other_domains: Vec<String>,
}

fn resolve_domains_endpoint(workspace_id: Uuid) -> Result<(Url, EndpointMode)> {
    #[cfg(test)]
    if let Some(raw_loopback) = crate::resend::test_endpoint_for_workspace(workspace_id) {
        let endpoint = validate_loopback_endpoint(&raw_loopback)?;
        return Ok((endpoint, EndpointMode::LoopbackHttpOnly));
    }
    let _ = workspace_id;
    Ok((
        pinned_production_endpoint()?,
        EndpointMode::ProductionHttpsOnly,
    ))
}

#[cfg(test)]
tokio::task_local! {
    static TEST_RUNTIME_OVERRIDE: Option<RuntimeConfig>;
}

#[cfg(test)]
async fn with_test_runtime<F, T>(config: RuntimeConfig, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    TEST_RUNTIME_OVERRIDE.scope(Some(config), fut).await
}

fn resolve_runtime_and_constraints(workspace_id: Uuid) -> (RuntimeConfig, RouteConstraints) {
    #[cfg(test)]
    if let Ok(Some(override_cfg)) = TEST_RUNTIME_OVERRIDE.try_with(Clone::clone) {
        return (override_cfg, RouteConstraints::default());
    }

    let registry = crate::resend::ResolvedTenantRegistry::from_env();
    let routing_map = registry.to_routing_map();
    let platform_domain = registry.platform_domain.clone();

    let constraints = if routing_map.invalid {
        RouteConstraints {
            invalid: true,
            ..RouteConstraints::default()
        }
    } else {
        let own = routing_map.route(workspace_id);
        let claimed_by_other_domains = routing_map
            .workspace_ids()
            .into_iter()
            .filter(|&ws| ws != workspace_id)
            .filter_map(|ws| {
                routing_map
                    .route(ws)
                    .and_then(|r| r.pinned_domain().map(str::to_owned))
            })
            .collect();
        RouteConstraints {
            invalid: false,
            pinned_domain: own.and_then(|r| r.pinned_domain().map(str::to_owned)),
            pinned_from: own.and_then(|r| r.from.clone()),
            claimed_by_other_domains,
        }
    };

    let provider = match registry.domains_key_for_workspace(workspace_id) {
        crate::resend::DomainsKeyResolution::WorkspaceKey(raw_key) => {
            match (
                resolve_domains_endpoint(workspace_id),
                validate_domains_api_key(&raw_key),
            ) {
                (Ok((endpoint, endpoint_mode)), Ok(api_key)) => {
                    ConfigState::Configured(DomainsConfig {
                        endpoint,
                        endpoint_mode,
                        api_key,
                        connect_timeout: DEFAULT_CONNECT_TIMEOUT,
                        request_timeout: DEFAULT_REQUEST_TIMEOUT,
                    })
                }
                _ => ConfigState::Invalid(
                    "Configured workspace Resend domains key reference is invalid",
                ),
            }
        }
        crate::resend::DomainsKeyResolution::Invalid(msg) => ConfigState::Invalid(msg),
        crate::resend::DomainsKeyResolution::UseGlobal => {
            match crate::resend::env_lookup(DOMAINS_KEY_ENV) {
                None => ConfigState::Unconfigured,
                Some(raw) if raw.is_empty() => ConfigState::Unconfigured,
                Some(raw) => match (
                    resolve_domains_endpoint(workspace_id),
                    validate_domains_api_key(&raw),
                ) {
                    (Ok((endpoint, endpoint_mode)), Ok(api_key)) => {
                        ConfigState::Configured(DomainsConfig {
                            endpoint,
                            endpoint_mode,
                            api_key,
                            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
                            request_timeout: DEFAULT_REQUEST_TIMEOUT,
                        })
                    }
                    _ => ConfigState::Invalid("COMET_RESEND_DOMAINS_KEY is invalid"),
                },
            }
        }
    };

    (
        RuntimeConfig {
            provider,
            platform_domain,
        },
        constraints,
    )
}

fn validate_against_route(
    from_address: &str,
    domain: &str,
    constraints: &RouteConstraints,
) -> Result<()> {
    ensure!(
        !constraints.invalid,
        "Multi-tenant Resend routing configuration is invalid"
    );
    ensure!(
        !constraints
            .claimed_by_other_domains
            .iter()
            .any(|claimed| claimed.eq_ignore_ascii_case(domain)),
        "Sending domain is reserved by another workspace route"
    );
    if let Some(ref pinned_domain) = constraints.pinned_domain {
        ensure!(
            domain.eq_ignore_ascii_case(pinned_domain),
            "Sending domain does not match workspace Resend route configuration"
        );
    }
    if let Some(ref pinned_from) = constraints.pinned_from {
        ensure!(
            from_address.eq_ignore_ascii_case(pinned_from),
            "Sending address does not match workspace Resend route configuration"
        );
    }
    Ok(())
}

fn pinned_production_endpoint() -> Result<Url> {
    let url = Url::parse(RESEND_API_ORIGIN)
        .map_err(|_| anyhow!("Failed to parse pinned Resend HTTPS endpoint"))?;
    if url.scheme() != "https"
        || url.host_str() != Some(RESEND_API_HOST)
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        bail!("Failed to pin HTTPS Resend endpoint");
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
fn validate_loopback_endpoint(raw: &str) -> Result<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed != raw {
        bail!("Loopback Resend test endpoint must not be empty or padded");
    }
    let url = Url::parse(trimmed)
        .map_err(|_| anyhow!("Loopback Resend test endpoint must be a valid URL"))?;
    if url.scheme() != "http"
        || !is_loopback_host(&url)
        || url.port().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        bail!(
            "Loopback Resend test endpoint must be http://<loopback>:<port> without path or credentials"
        );
    }
    Ok(url)
}

fn is_printable_non_whitespace_ascii(s: &str) -> bool {
    s.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

fn validate_domains_api_key(raw: &str) -> Result<DomainsApiKey> {
    if raw.len() < MIN_API_KEY_BYTES
        || raw.len() > MAX_API_KEY_BYTES
        || raw != raw.trim()
        || !is_printable_non_whitespace_ascii(raw)
        || !raw.starts_with("re_")
    {
        bail!("{DOMAINS_KEY_ENV} is invalid");
    }
    if HeaderValue::from_str(&format!("Bearer {raw}")).is_err() {
        bail!("{DOMAINS_KEY_ENV} is invalid");
    }
    Ok(DomainsApiKey(raw.to_owned()))
}

fn parse_canonical_uuid(raw: &str) -> Option<String> {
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

fn validate_sender_address(raw: &str, platform_domain: Option<&str>) -> Result<(String, String)> {
    let from_address =
        crate::resend::validate_bare_email("from_address", raw).map_err(anyhow::Error::msg)?;
    let (_, domain) = from_address
        .split_once('@')
        .ok_or_else(|| anyhow!("from_address must contain a valid domain"))?;
    if domain == "localhost" || domain.ends_with(".localhost") {
        bail!("from_address domain is invalid");
    }
    if platform_domain.is_some_and(|reserved| reserved.eq_ignore_ascii_case(domain)) {
        bail!("Sending domain is reserved by the platform");
    }
    let domain = domain.to_owned();
    Ok((from_address, domain))
}

// ---------------------------------------------------------------------------
// Authorization & audit helpers
// ---------------------------------------------------------------------------

struct AuthorizedContext {
    workspace_id: Uuid,
    organization_id: Option<Uuid>,
    actor_id: Uuid,
}

#[derive(sqlx::FromRow)]
struct AuthRow {
    organization_id: Option<Uuid>,
    role: Option<String>,
    has_members: bool,
}

#[derive(sqlx::FromRow)]
struct SenderDomainRow {
    domain: String,
    from_address: String,
    status: String,
    provider_domain_id: Option<String>,
    records: Value,
}

async fn authorize(conn: &mut PgConnection, a: &crate::Actor) -> Result<AuthorizedContext> {
    ensure!(a.human, "Owner or admin access required");
    let row = sqlx::query_as::<_, AuthRow>(
        r#"SELECT
            w.organization_id,
            wm.role,
            EXISTS(
                SELECT 1
                FROM workspace_members m
                WHERE m.workspace_id = a.workspace_id
            ) AS has_members
        FROM actors a
        JOIN workspaces w ON w.id = a.workspace_id
        LEFT JOIN workspace_members wm
            ON wm.workspace_id = a.workspace_id
           AND wm.actor_id = a.id
        WHERE a.id = $1
          AND a.workspace_id = $2
          AND a.human
          AND a.enabled"#,
    )
    .bind(a.id)
    .bind(a.workspace_id)
    .fetch_optional(conn)
    .await?;

    let Some(row) = row else {
        bail!("Owner or admin access required");
    };
    let allowed = match row.role.as_deref() {
        Some("owner" | "admin") => true,
        Some(_) => false,
        None => !row.has_members,
    };
    ensure!(allowed, "Owner or admin access required");

    Ok(AuthorizedContext {
        workspace_id: a.workspace_id,
        organization_id: row.organization_id,
        actor_id: a.id,
    })
}

async fn record_audit(
    conn: &mut PgConnection,
    ctx: &AuthorizedContext,
    action: &str,
    detail: Value,
) -> Result<()> {
    sqlx::query(
        r#"INSERT INTO tenant_audit(organization_id, workspace_id, actor_id, action, detail)
        VALUES ($1, $2, $3, $4, $5)"#,
    )
    .bind(ctx.organization_id)
    .bind(ctx.workspace_id)
    .bind(ctx.actor_id)
    .bind(action)
    .bind(detail)
    .execute(conn)
    .await?;
    Ok(())
}

async fn record_audit_best_effort(
    db: &PgPool,
    ctx: &AuthorizedContext,
    action: &str,
    detail: Value,
) {
    if let Ok(mut conn) = db.acquire().await {
        let _ = record_audit(&mut conn, ctx, action, detail).await;
    }
}

async fn release_claim(db: &PgPool, domain: &str, claim_token: Uuid) {
    let _ = sqlx::query("DELETE FROM sender_domain_claims WHERE domain = $1 AND claim_token = $2")
        .bind(domain)
        .bind(claim_token)
        .execute(db)
        .await;
}

fn is_unique_violation(err: &sqlx::Error) -> bool {
    matches!(err, sqlx::Error::Database(db_err) if db_err.is_unique_violation())
}

// ---------------------------------------------------------------------------
// DNS record normalization & Resend Domains API client
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct DnsRecord {
    #[serde(rename = "type")]
    record_type: String,
    name: String,
    value: String,
    priority: Option<u16>,
}

#[derive(Deserialize)]
struct ResendRecordRaw {
    #[serde(rename = "type")]
    record_type: Option<String>,
    name: Option<String>,
    value: Option<String>,
    priority: Option<Value>,
}

#[derive(Deserialize)]
struct ResendDomainResponse {
    id: Option<String>,
    name: Option<String>,
    status: Option<String>,
    records: Option<Vec<ResendRecordRaw>>,
}

#[derive(Deserialize)]
struct ResendVerifyResponse {
    id: Option<String>,
}

#[derive(Deserialize)]
struct ResendErrorBody {
    name: Option<String>,
    message: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RemoteDomain {
    id: String,
    status: String,
    records: Vec<DnsRecord>,
}

fn validate_remote_status(raw: &str) -> Result<String> {
    let normalized = raw.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "not_started" | "pending" | "verified" | "partially_verified" | "partially_failed"
        | "failed" | "temporary_failure" => Ok(normalized),
        _ => bail!("Resend returned an unrecognized domain status"),
    }
}

fn parse_record_priority(raw: Option<Value>) -> Result<Option<u16>> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(num)) => {
            let n = num
                .as_u64()
                .ok_or_else(|| anyhow!("Resend returned an invalid DNS record priority"))?;
            let prio = u16::try_from(n)
                .map_err(|_| anyhow!("Resend returned an out-of-range DNS record priority"))?;
            Ok(Some(prio))
        }
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            let prio = trimmed
                .parse::<u16>()
                .map_err(|_| anyhow!("Resend returned an invalid DNS record priority"))?;
            Ok(Some(prio))
        }
        Some(_) => bail!("Resend returned an invalid DNS record priority"),
    }
}

fn normalize_records(raw: Vec<ResendRecordRaw>) -> Result<Vec<DnsRecord>> {
    ensure!(
        raw.len() <= MAX_DNS_RECORDS,
        "Resend returned too many DNS records"
    );
    let mut out = Vec::with_capacity(raw.len());
    for item in raw {
        let record_type = item
            .record_type
            .as_deref()
            .map(str::trim)
            .filter(|s| {
                !s.is_empty()
                    && s.len() <= MAX_RECORD_TYPE_BYTES
                    && s.bytes().all(|b| b.is_ascii_alphanumeric())
            })
            .ok_or_else(|| anyhow!("Resend returned an invalid DNS record type"))?
            .to_ascii_uppercase();

        let name = item
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| {
                !s.is_empty()
                    && s.len() <= MAX_RECORD_NAME_BYTES
                    && !s.chars().any(char::is_control)
            })
            .ok_or_else(|| anyhow!("Resend returned an invalid DNS record name"))?
            .to_owned();

        let value = item
            .value
            .as_deref()
            .map(str::trim)
            .filter(|s| {
                !s.is_empty()
                    && s.len() <= MAX_RECORD_VALUE_BYTES
                    && !s.chars().any(char::is_control)
            })
            .ok_or_else(|| anyhow!("Resend returned an invalid DNS record value"))?
            .to_owned();

        let priority = parse_record_priority(item.priority)?;
        out.push(DnsRecord {
            record_type,
            name,
            value,
            priority,
        });
    }
    Ok(out)
}

fn parse_remote_domain(
    body: &[u8],
    expected_domain: &str,
    expected_id: Option<&str>,
) -> Result<RemoteDomain> {
    let parsed: ResendDomainResponse = serde_json::from_slice(body)
        .map_err(|_| anyhow!("Resend returned a malformed domain response"))?;
    let id = parsed
        .id
        .as_deref()
        .and_then(parse_canonical_uuid)
        .ok_or_else(|| anyhow!("Resend returned an invalid domain identifier"))?;
    if let Some(expected) = expected_id
        && id != expected
    {
        bail!("Resend domain identifier mismatch");
    }
    let returned_name = parsed
        .name
        .as_deref()
        .map(str::trim)
        .ok_or_else(|| anyhow!("Resend response omitted domain name"))?;
    if !returned_name.eq_ignore_ascii_case(expected_domain) {
        bail!("Resend returned a mismatched sending domain");
    }
    let status = parsed
        .status
        .as_deref()
        .ok_or_else(|| anyhow!("Resend response omitted domain status"))?;
    let status = validate_remote_status(status)?;
    let records = normalize_records(parsed.records.unwrap_or_default())?;
    Ok(RemoteDomain {
        id,
        status,
        records,
    })
}

fn classify_provider_error(status: StatusCode, body: &[u8]) -> anyhow::Error {
    if status.is_redirection() {
        return anyhow!("Resend domains request rejected redirect response");
    }
    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        return anyhow!("Resend domain management authentication or authorization failed");
    }
    if status == StatusCode::NOT_FOUND {
        return anyhow!("Resend sending domain was not found");
    }
    if status == StatusCode::CONFLICT {
        return anyhow!("Sending domain already exists in Resend and cannot be adopted");
    }
    if status == StatusCode::TOO_MANY_REQUESTS {
        return anyhow!("Resend domain API rate limit exceeded; retry later");
    }
    if matches!(
        status,
        StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
    ) {
        if let Ok(parsed) = serde_json::from_slice::<ResendErrorBody>(body) {
            let name_lower = parsed
                .name
                .as_deref()
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            let msg_lower = parsed
                .message
                .as_deref()
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            if name_lower.contains("already")
                || msg_lower.contains("already")
                || msg_lower.contains("exists")
                || msg_lower.contains("registered")
            {
                return anyhow!("Sending domain already exists in Resend and cannot be adopted");
            }
        }
        return anyhow!("Resend rejected sending domain request");
    }
    anyhow!("Resend domain service request failed")
}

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
        .map_err(|_| anyhow!("Failed to initialize Resend domains HTTP client"))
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
        .map_err(|e| anyhow!("{e}"))
}

fn resolve_http_client(config: &DomainsConfig) -> Result<Client> {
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

fn auth_headers(config: &DomainsConfig, json_body: bool) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    if json_body {
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    }
    let mut auth_val = HeaderValue::from_str(&format!("Bearer {}", config.api_key.as_str()))
        .map_err(|_| anyhow!("Invalid Authorization header value"))?;
    auth_val.set_sensitive(true);
    headers.insert(AUTHORIZATION, auth_val);
    Ok(headers)
}

async fn read_bounded_body(mut response: reqwest::Response) -> Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|len| len > MAX_RESPONSE_BODY_BYTES as u64)
    {
        bail!("Resend domain response exceeded size limit");
    }
    let mut buf = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow!("Resend domain service request failed"))?
    {
        if buf.len().saturating_add(chunk.len()) > MAX_RESPONSE_BODY_BYTES {
            bail!("Resend domain response exceeded size limit");
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

async fn resend_create_domain(config: &DomainsConfig, domain: &str) -> Result<RemoteDomain> {
    let url = config.create_domain_url()?;
    let headers = auth_headers(config, true)?;
    let client = resolve_http_client(config)?;
    let payload = serde_json::to_vec(&json!({"name": domain}))
        .map_err(|_| anyhow!("Failed to serialize Resend domain payload"))?;

    let response = client
        .post(url)
        .headers(headers)
        .body(payload)
        .send()
        .await
        .map_err(|_| anyhow!("Resend domain service request failed"))?;

    let status = response.status();
    let body = read_bounded_body(response).await?;
    if !status.is_success() {
        return Err(classify_provider_error(status, &body));
    }
    parse_remote_domain(&body, domain, None)
}

async fn resend_trigger_verify(config: &DomainsConfig, domain_id: &str) -> Result<()> {
    let url = config.verify_domain_url(domain_id)?;
    let headers = auth_headers(config, false)?;
    let client = resolve_http_client(config)?;

    let response = client
        .post(url)
        .headers(headers)
        .send()
        .await
        .map_err(|_| anyhow!("Resend domain service request failed"))?;

    let status = response.status();
    let body = read_bounded_body(response).await?;
    if !status.is_success() {
        return Err(classify_provider_error(status, &body));
    }
    let parsed: ResendVerifyResponse = serde_json::from_slice(&body)
        .map_err(|_| anyhow!("Resend returned a malformed verify response"))?;
    let returned_id = parsed
        .id
        .as_deref()
        .and_then(parse_canonical_uuid)
        .ok_or_else(|| anyhow!("Resend verify response omitted valid domain identifier"))?;
    ensure!(
        returned_id == domain_id,
        "Resend domain identifier mismatch"
    );
    Ok(())
}

async fn resend_get_domain(
    config: &DomainsConfig,
    domain_id: &str,
    expected_domain: &str,
) -> Result<RemoteDomain> {
    let url = config.domain_url(domain_id)?;
    let headers = auth_headers(config, false)?;
    let client = resolve_http_client(config)?;

    let response = client
        .get(url)
        .headers(headers)
        .send()
        .await
        .map_err(|_| anyhow!("Resend domain service request failed"))?;

    let status = response.status();
    let body = read_bounded_body(response).await?;
    if !status.is_success() {
        return Err(classify_provider_error(status, &body));
    }
    parse_remote_domain(&body, expected_domain, Some(domain_id))
}

// ---------------------------------------------------------------------------
// Response formatting & actions
// ---------------------------------------------------------------------------

fn status_payload(
    domain: Option<&str>,
    from_address: Option<&str>,
    status: Option<&str>,
    records: &[DnsRecord],
    configured: bool,
) -> Value {
    json!({
        "domain": domain,
        "from_address": from_address,
        "status": status,
        "records": records,
        "configured": configured,
    })
}

fn decode_stored_records(raw: Value) -> Result<Vec<DnsRecord>> {
    serde_json::from_value(raw).map_err(|_| anyhow!("Stored sending domain records are corrupted"))
}

async fn sender_status(db: &PgPool, a: &crate::Actor, runtime: &RuntimeConfig) -> Result<Value> {
    let mut conn = db.acquire().await?;
    let ctx = authorize(&mut conn, a).await?;
    let row = sqlx::query_as::<_, SenderDomainRow>(
        r#"SELECT domain, from_address, status, provider_domain_id, records
        FROM workspace_sender_domains
        WHERE workspace_id = $1"#,
    )
    .bind(ctx.workspace_id)
    .fetch_optional(&mut *conn)
    .await?;

    let Some(row) = row else {
        return Ok(status_payload(None, None, None, &[], false));
    };
    let records = decode_stored_records(row.records)?;
    Ok(status_payload(
        Some(&row.domain),
        Some(&row.from_address),
        Some(&row.status),
        &records,
        runtime.is_configured(),
    ))
}

async fn acquire_registration_claim(
    tx: &mut PgConnection,
    workspace_id: Uuid,
    domain: &str,
) -> Result<Uuid> {
    let reserved_elsewhere: bool = sqlx::query_scalar(
        r#"SELECT EXISTS(
            SELECT 1
            FROM workspace_sender_domains
            WHERE domain = $1
              AND reserved
              AND workspace_id <> $2
        )"#,
    )
    .bind(domain)
    .bind(workspace_id)
    .fetch_one(&mut *tx)
    .await?;
    ensure!(
        !reserved_elsewhere,
        "Sending domain is already reserved by another workspace"
    );

    sqlx::query("DELETE FROM sender_domain_claims WHERE (domain = $1 OR workspace_id = $2) AND expires_at <= now()")
        .bind(domain).bind(workspace_id)
        .execute(&mut *tx)
        .await?;

    let claim_token = Uuid::new_v4();
    let inserted: Option<Uuid> = sqlx::query_scalar(
        r#"INSERT INTO sender_domain_claims(domain, workspace_id, claim_token, expires_at)
        VALUES ($1, $2, $3, now() + interval '60 seconds')
        ON CONFLICT DO NOTHING
        RETURNING claim_token"#,
    )
    .bind(domain)
    .bind(workspace_id)
    .bind(claim_token)
    .fetch_optional(&mut *tx)
    .await?;

    inserted.ok_or_else(|| anyhow!("Sending domain registration is already in progress"))
}

async fn sender_save_domain(
    db: &PgPool,
    a: &crate::Actor,
    input: &Value,
    runtime: &RuntimeConfig,
    constraints: &RouteConstraints,
) -> Result<Value> {
    let raw_from = input
        .get("from_address")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Missing string: from_address"))?;

    match &runtime.provider {
        ConfigState::Invalid(msg) => {
            let mut conn = db.acquire().await?;
            let _ = authorize(&mut conn, a).await?;
            bail!("{msg}");
        }
        ConfigState::Unconfigured => {
            let mut tx = db.begin().await?;
            let ctx = authorize(&mut tx, a).await?;
            let (from_address, domain) =
                validate_sender_address(raw_from, runtime.platform_domain.as_deref())?;
            validate_against_route(&from_address, &domain, constraints)?;

            let existing = sqlx::query_as::<_, SenderDomainRow>(
                r#"SELECT domain, from_address, status, provider_domain_id, records
                FROM workspace_sender_domains
                WHERE workspace_id = $1
                FOR UPDATE"#,
            )
            .bind(ctx.workspace_id)
            .fetch_optional(&mut *tx)
            .await?;

            if let Some(existing) = existing
                && existing.provider_domain_id.is_some()
            {
                if existing.domain == domain {
                    sqlx::query(
                        r#"UPDATE workspace_sender_domains
                        SET from_address = $2,
                            updated_by = $3,
                            updated_at = now()
                        WHERE workspace_id = $1"#,
                    )
                    .bind(ctx.workspace_id)
                    .bind(&from_address)
                    .bind(ctx.actor_id)
                    .execute(&mut *tx)
                    .await?;
                    record_audit(
                        &mut tx,
                        &ctx,
                        "sender_save_domain",
                        json!({
                            "domain": domain,
                            "from_address": from_address,
                            "status": existing.status,
                            "provider_domain_id": existing.provider_domain_id,
                            "reserved": true,
                            "configured": false,
                        }),
                    )
                    .await?;
                    tx.commit().await?;
                    let records = decode_stored_records(existing.records.clone())?;
                    return Ok(status_payload(
                        Some(&domain),
                        Some(&from_address),
                        Some(&existing.status),
                        &records,
                        false,
                    ));
                }
                bail!(
                    "Cannot replace an existing registered sending domain while Resend domain management is unconfigured"
                );
            }

            let reserved_elsewhere: bool = sqlx::query_scalar(
                r#"SELECT EXISTS(
                    SELECT 1
                    FROM workspace_sender_domains
                    WHERE domain = $1
                      AND reserved
                      AND workspace_id <> $2
                )"#,
            )
            .bind(&domain)
            .bind(ctx.workspace_id)
            .fetch_one(&mut *tx)
            .await?;
            ensure!(
                !reserved_elsewhere,
                "Sending domain is already reserved by another workspace"
            );

            sqlx::query(
                r#"INSERT INTO workspace_sender_domains(
                    workspace_id,
                    domain,
                    from_address,
                    status,
                    provider_domain_id,
                    records,
                    reserved,
                    updated_by,
                    verified_at,
                    last_checked_at
                )
                VALUES ($1, $2, $3, 'draft', NULL, '[]'::jsonb, false, $4, NULL, NULL)
                ON CONFLICT (workspace_id) DO UPDATE SET
                    domain = EXCLUDED.domain,
                    from_address = EXCLUDED.from_address,
                    status = 'draft',
                    provider_domain_id = NULL,
                    records = '[]'::jsonb,
                    reserved = false,
                    updated_by = EXCLUDED.updated_by,
                    updated_at = now(),
                    verified_at = NULL,
                    last_checked_at = NULL"#,
            )
            .bind(ctx.workspace_id)
            .bind(&domain)
            .bind(&from_address)
            .bind(ctx.actor_id)
            .execute(&mut *tx)
            .await?;

            record_audit(
                &mut tx,
                &ctx,
                "sender_save_domain",
                json!({
                    "domain": domain,
                    "from_address": from_address,
                    "status": "draft",
                    "reserved": false,
                    "configured": false,
                }),
            )
            .await?;
            tx.commit().await?;

            Ok(status_payload(
                Some(&domain),
                Some(&from_address),
                Some("draft"),
                &[],
                false,
            ))
        }
        ConfigState::Configured(cfg) => {
            let mut tx = db.begin().await?;
            let ctx = authorize(&mut tx, a).await?;
            let (from_address, domain) =
                validate_sender_address(raw_from, runtime.platform_domain.as_deref())?;
            validate_against_route(&from_address, &domain, constraints)?;

            let existing = sqlx::query_as::<_, SenderDomainRow>(
                r#"SELECT domain, from_address, status, provider_domain_id, records
                FROM workspace_sender_domains
                WHERE workspace_id = $1
                FOR UPDATE"#,
            )
            .bind(ctx.workspace_id)
            .fetch_optional(&mut *tx)
            .await?;

            if let Some(ref existing) = existing
                && existing.domain == domain
                && existing.provider_domain_id.is_some()
            {
                sqlx::query(
                    r#"UPDATE workspace_sender_domains
                    SET from_address = $2,
                        updated_by = $3,
                        updated_at = now()
                    WHERE workspace_id = $1"#,
                )
                .bind(ctx.workspace_id)
                .bind(&from_address)
                .bind(ctx.actor_id)
                .execute(&mut *tx)
                .await?;
                record_audit(
                    &mut tx,
                    &ctx,
                    "sender_save_domain",
                    json!({
                        "domain": domain,
                        "from_address": from_address,
                        "status": existing.status,
                        "provider_domain_id": existing.provider_domain_id,
                        "reserved": true,
                        "configured": true,
                    }),
                )
                .await?;
                tx.commit().await?;
                let records = decode_stored_records(existing.records.clone())?;
                return Ok(status_payload(
                    Some(&domain),
                    Some(&from_address),
                    Some(&existing.status),
                    &records,
                    true,
                ));
            }

            ensure!(
                existing.is_none_or(|r| r.provider_domain_id.is_none()),
                "A registered domain must be released before changing domains"
            );
            let claim_token =
                acquire_registration_claim(&mut tx, ctx.workspace_id, &domain).await?;
            // A previous claimant may have committed while we acquired the
            // unique workspace claim. Never replace its provider object.
            let registered:bool=sqlx::query_scalar("SELECT EXISTS(SELECT FROM workspace_sender_domains WHERE workspace_id=$1 AND provider_domain_id IS NOT NULL)")
                .bind(ctx.workspace_id).fetch_one(&mut *tx).await?;
            ensure!(!registered, "Sending domain changed. Refresh sender setup.");
            tx.commit().await?;

            let remote = match resend_create_domain(cfg, &domain).await {
                Ok(remote) => remote,
                Err(err) => {
                    release_claim(db, &domain, claim_token).await;
                    record_audit_best_effort(
                        db,
                        &ctx,
                        "sender_save_domain_failed",
                        json!({
                            "domain": domain,
                            "reason": err.to_string(),
                        }),
                    )
                    .await;
                    return Err(err);
                }
            };

            let committed = commit_registered_domain(
                db,
                a,
                &domain,
                &from_address,
                claim_token,
                &remote,
                "sender_save_domain",
                false,
            )
            .await;

            if committed.is_err() {
                release_claim(db, &domain, claim_token).await;
            }
            committed
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn commit_registered_domain(
    db: &PgPool,
    a: &crate::Actor,
    domain: &str,
    from_address: &str,
    claim_token: Uuid,
    remote: &RemoteDomain,
    audit_action: &str,
    require_unregistered_draft: bool,
) -> Result<Value> {
    let records_json = serde_json::to_value(&remote.records)
        .map_err(|_| anyhow!("Failed to serialize DNS records"))?;
    let mut tx = db.begin().await?;
    let ctx = authorize(&mut tx, a).await?;

    let write_result = if require_unregistered_draft {
        let updated = sqlx::query(
            r#"UPDATE workspace_sender_domains
            SET status = $3,
                provider_domain_id = $4,
                records = $5,
                reserved = true,
                updated_by = $6,
                updated_at = now(),
                last_checked_at = now(),
                verified_at = CASE WHEN $3 = 'verified' THEN now() ELSE NULL END
            WHERE workspace_id = $1
              AND domain = $2
              AND provider_domain_id IS NULL"#,
        )
        .bind(ctx.workspace_id)
        .bind(domain)
        .bind(&remote.status)
        .bind(&remote.id)
        .bind(&records_json)
        .bind(ctx.actor_id)
        .execute(&mut *tx)
        .await;

        match updated {
            Ok(done) => {
                ensure!(
                    done.rows_affected() == 1,
                    "Sending domain changed during registration; refresh and retry"
                );
                Ok(())
            }
            Err(err) => Err(err),
        }
    } else {
        sqlx::query(
            r#"INSERT INTO workspace_sender_domains(
                workspace_id,
                domain,
                from_address,
                status,
                provider_domain_id,
                records,
                reserved,
                updated_by,
                verified_at,
                last_checked_at
            )
            VALUES (
                $1,
                $2,
                $3,
                $4,
                $5,
                $6,
                true,
                $7,
                CASE WHEN $4 = 'verified' THEN now() ELSE NULL END,
                now()
            )
            ON CONFLICT (workspace_id) DO UPDATE SET
                domain = EXCLUDED.domain,
                from_address = EXCLUDED.from_address,
                status = EXCLUDED.status,
                provider_domain_id = EXCLUDED.provider_domain_id,
                records = EXCLUDED.records,
                reserved = true,
                updated_by = EXCLUDED.updated_by,
                updated_at = now(),
                verified_at = EXCLUDED.verified_at,
                last_checked_at = now()"#,
        )
        .bind(ctx.workspace_id)
        .bind(domain)
        .bind(from_address)
        .bind(&remote.status)
        .bind(&remote.id)
        .bind(&records_json)
        .bind(ctx.actor_id)
        .execute(&mut *tx)
        .await
        .map(|_| ())
    };

    if let Err(err) = write_result {
        if is_unique_violation(&err) {
            bail!("Sending domain is already reserved by another workspace");
        }
        return Err(err.into());
    }

    sqlx::query("DELETE FROM sender_domain_claims WHERE domain = $1 AND claim_token = $2")
        .bind(domain)
        .bind(claim_token)
        .execute(&mut *tx)
        .await?;

    record_audit(
        &mut tx,
        &ctx,
        audit_action,
        json!({
            "domain": domain,
            "from_address": from_address,
            "status": remote.status,
            "provider_domain_id": remote.id,
            "reserved": true,
            "record_count": remote.records.len(),
            "configured": true,
        }),
    )
    .await?;

    tx.commit().await?;
    Ok(status_payload(
        Some(domain),
        Some(from_address),
        Some(&remote.status),
        &remote.records,
        true,
    ))
}

async fn sender_verify_domain(
    db: &PgPool,
    a: &crate::Actor,
    runtime: &RuntimeConfig,
    constraints: &RouteConstraints,
) -> Result<Value> {
    let mut tx = db.begin().await?;
    let ctx = authorize(&mut tx, a).await?;

    let cfg = match &runtime.provider {
        ConfigState::Unconfigured => {
            bail!("Resend domain management is not configured on the server");
        }
        ConfigState::Invalid(msg) => bail!("{msg}"),
        ConfigState::Configured(cfg) => cfg,
    };

    let row = sqlx::query_as::<_, SenderDomainRow>(
        r#"SELECT domain, from_address, status, provider_domain_id, records
        FROM workspace_sender_domains
        WHERE workspace_id = $1
        FOR UPDATE"#,
    )
    .bind(ctx.workspace_id)
    .fetch_optional(&mut *tx)
    .await?;

    let Some(row) = row else {
        bail!("Save a sending address before verifying a domain");
    };

    if runtime
        .platform_domain
        .as_deref()
        .is_some_and(|reserved| reserved.eq_ignore_ascii_case(&row.domain))
    {
        bail!("Sending domain is reserved by the platform");
    }
    validate_against_route(&row.from_address, &row.domain, constraints)?;

    let Some(provider_id) = row.provider_domain_id else {
        let claim_token =
            acquire_registration_claim(&mut tx, ctx.workspace_id, &row.domain).await?;
        tx.commit().await?;

        let remote = match resend_create_domain(cfg, &row.domain).await {
            Ok(remote) => remote,
            Err(err) => {
                release_claim(db, &row.domain, claim_token).await;
                record_audit_best_effort(
                    db,
                    &ctx,
                    "sender_verify_domain_failed",
                    json!({
                        "domain": row.domain,
                        "reason": err.to_string(),
                    }),
                )
                .await;
                return Err(err);
            }
        };

        let committed = commit_registered_domain(
            db,
            a,
            &row.domain,
            &row.from_address,
            claim_token,
            &remote,
            "sender_verify_domain",
            true,
        )
        .await;

        if committed.is_err() {
            release_claim(db, &row.domain, claim_token).await;
        }
        return committed;
    };

    let canonical_id = parse_canonical_uuid(&provider_id)
        .ok_or_else(|| anyhow!("Stored Resend domain identifier is invalid"))?;
    tx.commit().await?;

    if row.status != "verified"
        && let Err(err) = resend_trigger_verify(cfg, &canonical_id).await
    {
        record_audit_best_effort(
            db,
            &ctx,
            "sender_verify_domain_failed",
            json!({
                "domain": row.domain,
                "provider_domain_id": canonical_id,
                "reason": err.to_string(),
            }),
        )
        .await;
        return Err(err);
    }

    let remote = match resend_get_domain(cfg, &canonical_id, &row.domain).await {
        Ok(remote) => remote,
        Err(err) => {
            record_audit_best_effort(
                db,
                &ctx,
                "sender_verify_domain_failed",
                json!({
                    "domain": row.domain,
                    "provider_domain_id": canonical_id,
                    "reason": err.to_string(),
                }),
            )
            .await;
            return Err(err);
        }
    };

    let records_json = serde_json::to_value(&remote.records)
        .map_err(|_| anyhow!("Failed to serialize DNS records"))?;

    let mut tx = db.begin().await?;
    let ctx = authorize(&mut tx, a).await?;
    let updated_from: Option<String> = sqlx::query_scalar(
        r#"UPDATE workspace_sender_domains
        SET status = $3,
            records = $4,
            updated_by = $5,
            updated_at = now(),
            last_checked_at = now(),
            verified_at = CASE
                WHEN $3 = 'verified' THEN coalesce(verified_at, now())
                ELSE NULL
            END
        WHERE workspace_id = $1
          AND provider_domain_id = $2
          AND domain = $6
        RETURNING from_address"#,
    )
    .bind(ctx.workspace_id)
    .bind(&canonical_id)
    .bind(&remote.status)
    .bind(&records_json)
    .bind(ctx.actor_id)
    .bind(&row.domain)
    .fetch_optional(&mut *tx)
    .await?;

    let Some(current_from) = updated_from else {
        bail!("Sending domain changed during verification; refresh and retry");
    };

    record_audit(
        &mut tx,
        &ctx,
        "sender_verify_domain",
        json!({
            "domain": row.domain,
            "from_address": current_from,
            "status": remote.status,
            "provider_domain_id": canonical_id,
            "record_count": remote.records.len(),
            "configured": true,
        }),
    )
    .await?;
    tx.commit().await?;

    Ok(status_payload(
        Some(&row.domain),
        Some(&current_from),
        Some(&remote.status),
        &remote.records,
        true,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        body::Bytes,
        extract::{Path, State},
        http::{HeaderMap, HeaderValue, StatusCode, header::LOCATION},
        response::{IntoResponse, Response},
        routing::{get, post},
    };
    use std::collections::{BTreeMap, HashMap};
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    const FICTIONAL_DOMAINS_KEY: &str = "re_fictional_domains_key_0123456789abcdef";
    const FICTIONAL_DOMAIN_UUID: &str = "4dd369bc-aa82-4ff3-97de-514ae3000ee0";
    const FICTIONAL_DOMAIN_UUID_2: &str = "d91cd9bd-1176-4bb3-b81e-7e6d5dcd39ed";

    fn random_key_hash() -> Vec<u8> {
        let mut bytes = Vec::with_capacity(32);
        bytes.extend_from_slice(Uuid::new_v4().as_bytes());
        bytes.extend_from_slice(Uuid::new_v4().as_bytes());
        bytes
    }

    struct TenantFixture {
        org_id: Uuid,
        workspace_id: Uuid,
        owner: crate::Actor,
    }

    async fn create_tenant(db: &PgPool, name: &str, owner_email: &str) -> TenantFixture {
        let org_id: Uuid = sqlx::query_scalar(
            "INSERT INTO organizations(name, kind, owner_email) VALUES($1, 'direct', $2) RETURNING id",
        )
        .bind(name)
        .bind(owner_email)
        .fetch_one(db)
        .await
        .unwrap();
        let workspace_id: Uuid = sqlx::query_scalar(
            "INSERT INTO workspaces(name, organization_id) VALUES($1, $2) RETURNING id",
        )
        .bind(name)
        .bind(org_id)
        .fetch_one(db)
        .await
        .unwrap();
        let owner = add_member(db, workspace_id, "Owner", owner_email, "owner", true).await;
        TenantFixture {
            org_id,
            workspace_id,
            owner,
        }
    }

    async fn add_member(
        db: &PgPool,
        workspace_id: Uuid,
        name: &str,
        email: &str,
        role: &str,
        enabled: bool,
    ) -> crate::Actor {
        let actor: crate::Actor = sqlx::query_as(
            "INSERT INTO actors(workspace_id, name, key_hash, human, enabled, can_write, send_mode) VALUES($1, $2, $3, true, $4, true, 'deny') RETURNING *",
        )
        .bind(workspace_id)
        .bind(name)
        .bind(random_key_hash())
        .bind(enabled)
        .fetch_one(db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO workspace_members(workspace_id, actor_id, email, role) VALUES($1, $2, $3, $4)",
        )
        .bind(workspace_id)
        .bind(actor.id)
        .bind(email)
        .bind(role)
        .execute(db)
        .await
        .unwrap();
        actor
    }

    async fn add_human_without_membership(
        db: &PgPool,
        workspace_id: Uuid,
        name: &str,
        enabled: bool,
    ) -> crate::Actor {
        sqlx::query_as(
            "INSERT INTO actors(workspace_id, name, key_hash, human, enabled, can_write, send_mode) VALUES($1, $2, $3, true, $4, true, 'deny') RETURNING *",
        )
        .bind(workspace_id)
        .bind(name)
        .bind(random_key_hash())
        .bind(enabled)
        .fetch_one(db)
        .await
        .unwrap()
    }

    async fn add_agent(db: &PgPool, workspace_id: Uuid, name: &str) -> crate::Actor {
        sqlx::query_as(
            "INSERT INTO actors(workspace_id, name, key_hash, human, enabled, can_write, send_mode) VALUES($1, $2, $3, false, true, true, 'review') RETURNING *",
        )
        .bind(workspace_id)
        .bind(name)
        .bind(random_key_hash())
        .fetch_one(db)
        .await
        .unwrap()
    }

    fn sample_resend_records() -> Value {
        json!([
            {
                "record": "SPF",
                "name": "send",
                "type": "MX",
                "ttl": "Auto",
                "status": "not_started",
                "value": "feedback-smtp.us-east-1.amazonses.com",
                "priority": 10
            },
            {
                "record": "SPF",
                "name": "send",
                "type": "TXT",
                "ttl": "Auto",
                "status": "not_started",
                "value": "v=spf1 include:amazonses.com ~all"
            },
            {
                "record": "DKIM",
                "name": "resend._domainkey",
                "type": "TXT",
                "ttl": "Auto",
                "status": "not_started",
                "value": "p=MIGfMA0GCSqGSIb3DQEBAQUAA4GNADCBiQKBgQCfictional"
            }
        ])
    }

    #[derive(Clone)]
    struct StoredMockDomain {
        id: String,
        name: String,
        status: String,
        records: Value,
    }

    #[derive(Clone)]
    enum MockBehavior {
        Normal {
            next_ids: Vec<String>,
            verify_transitions: Vec<String>,
            existing_domains: Vec<String>,
        },
        Redirect {
            status: StatusCode,
            location: String,
        },
        MismatchedName {
            id: String,
            wrong_name: String,
        },
    }

    #[derive(Clone)]
    struct RecordedHttp {
        method: String,
        path: String,
        auth_ok: bool,
        body: Value,
    }

    struct MockDomainsState {
        expected_key: String,
        behavior: MockBehavior,
        domains: BTreeMap<String, StoredMockDomain>,
        requests: Vec<RecordedHttp>,
        list_hits: Arc<AtomicUsize>,
        delete_hits: Arc<AtomicUsize>,
        redirect_hits: Arc<AtomicUsize>,
    }

    struct MockDomainsServer {
        base_url: String,
        state: Arc<Mutex<MockDomainsState>>,
        list_hits: Arc<AtomicUsize>,
        delete_hits: Arc<AtomicUsize>,
        redirect_hits: Arc<AtomicUsize>,
        handle: tokio::task::JoinHandle<()>,
    }

    impl Drop for MockDomainsServer {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    impl MockDomainsServer {
        async fn start(behavior: MockBehavior) -> Self {
            Self::start_with_key(FICTIONAL_DOMAINS_KEY, behavior).await
        }

        async fn start_with_key(expected_key: &str, behavior: MockBehavior) -> Self {
            let list_hits = Arc::new(AtomicUsize::new(0));
            let delete_hits = Arc::new(AtomicUsize::new(0));
            let redirect_hits = Arc::new(AtomicUsize::new(0));
            let state = Arc::new(Mutex::new(MockDomainsState {
                expected_key: expected_key.to_owned(),
                behavior,
                domains: BTreeMap::new(),
                requests: Vec::new(),
                list_hits: list_hits.clone(),
                delete_hits: delete_hits.clone(),
                redirect_hits: redirect_hits.clone(),
            }));

            let app = Router::new()
                .route("/domains", post(mock_create_domain).get(mock_list_domains))
                .route(
                    "/domains/{id}",
                    get(mock_get_domain).delete(mock_delete_domain),
                )
                .route("/domains/{id}/verify", post(mock_verify_domain))
                .route(
                    "/redirected-target",
                    post(mock_redirect_target).get(mock_redirect_target),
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
                list_hits,
                delete_hits,
                redirect_hits,
                handle,
            }
        }

        fn runtime(&self, platform_domain: Option<&str>) -> RuntimeConfig {
            let cfg =
                DomainsConfig::loopback_for_testing(&self.base_url, FICTIONAL_DOMAINS_KEY).unwrap();
            RuntimeConfig {
                provider: ConfigState::Configured(cfg),
                platform_domain: platform_domain.map(str::to_owned),
            }
        }

        fn requests(&self) -> Vec<RecordedHttp> {
            self.state.lock().unwrap().requests.clone()
        }

        fn list_hits(&self) -> usize {
            self.list_hits.load(Ordering::SeqCst)
        }

        fn delete_hits(&self) -> usize {
            self.delete_hits.load(Ordering::SeqCst)
        }

        fn redirect_hits(&self) -> usize {
            self.redirect_hits.load(Ordering::SeqCst)
        }
    }

    fn auth_matches(headers: &HeaderMap, expected_key: &str) -> bool {
        let expected = format!("Bearer {expected_key}");
        headers.get("authorization").and_then(|v| v.to_str().ok()) == Some(expected.as_str())
    }

    async fn mock_create_domain(
        State(state): State<Arc<Mutex<MockDomainsState>>>,
        headers: HeaderMap,
        body: Bytes,
    ) -> Response {
        let mut guard = state.lock().unwrap();
        let s = &mut *guard;
        let auth_ok = auth_matches(&headers, &s.expected_key);
        let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        s.requests.push(RecordedHttp {
            method: "POST".to_owned(),
            path: "/domains".to_owned(),
            auth_ok,
            body: parsed.clone(),
        });
        if !auth_ok {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"name": "invalid_api_key", "message": "API key is invalid"})),
            )
                .into_response();
        }
        match &mut s.behavior {
            MockBehavior::Redirect { status, location } => {
                let mut resp = (*status).into_response();
                resp.headers_mut()
                    .insert(LOCATION, HeaderValue::from_str(location).unwrap());
                resp
            }
            MockBehavior::MismatchedName { id, wrong_name } => (
                StatusCode::CREATED,
                Json(json!({
                    "id": id,
                    "name": wrong_name,
                    "status": "not_started",
                    "records": sample_resend_records(),
                })),
            )
                .into_response(),
            MockBehavior::Normal {
                next_ids,
                existing_domains,
                ..
            } => {
                let name = parsed["name"].as_str().unwrap_or("").to_ascii_lowercase();
                if existing_domains
                    .iter()
                    .any(|d| d.eq_ignore_ascii_case(&name))
                    || s.domains
                        .values()
                        .any(|d| d.name.eq_ignore_ascii_case(&name))
                {
                    return (
                        StatusCode::UNPROCESSABLE_ENTITY,
                        Json(json!({
                            "name": "validation_error",
                            "message": format!("The domain {name} has been registered already")
                        })),
                    )
                        .into_response();
                }
                let id = if next_ids.is_empty() {
                    Uuid::new_v4().hyphenated().to_string()
                } else {
                    next_ids.remove(0)
                };
                let stored = StoredMockDomain {
                    id: id.clone(),
                    name: name.clone(),
                    status: "not_started".to_owned(),
                    records: sample_resend_records(),
                };
                s.domains.insert(id.clone(), stored.clone());
                (
                    StatusCode::CREATED,
                    Json(json!({
                        "id": stored.id,
                        "name": stored.name,
                        "status": stored.status,
                        "records": stored.records,
                    })),
                )
                    .into_response()
            }
        }
    }

    async fn mock_verify_domain(
        State(state): State<Arc<Mutex<MockDomainsState>>>,
        Path(id): Path<String>,
        headers: HeaderMap,
    ) -> Response {
        let mut s = state.lock().unwrap();
        let auth_ok = auth_matches(&headers, &s.expected_key);
        s.requests.push(RecordedHttp {
            method: "POST".to_owned(),
            path: format!("/domains/{id}/verify"),
            auth_ok,
            body: Value::Null,
        });
        if !auth_ok {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"name": "invalid_api_key", "message": "API key is invalid"})),
            )
                .into_response();
        }
        let next_status = match &mut s.behavior {
            MockBehavior::Normal {
                verify_transitions, ..
            } => {
                if verify_transitions.is_empty() {
                    Some("verified".to_owned())
                } else {
                    Some(verify_transitions.remove(0))
                }
            }
            MockBehavior::Redirect { status, location } => {
                let mut resp = (*status).into_response();
                resp.headers_mut()
                    .insert(LOCATION, HeaderValue::from_str(location).unwrap());
                return resp;
            }
            MockBehavior::MismatchedName { .. } => None,
        };
        let Some(domain) = s.domains.get_mut(&id) else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"name": "not_found", "message": "Domain not found"})),
            )
                .into_response();
        };
        if let Some(status) = next_status {
            domain.status = status;
        }
        (StatusCode::OK, Json(json!({"object": "domain", "id": id}))).into_response()
    }

    async fn mock_get_domain(
        State(state): State<Arc<Mutex<MockDomainsState>>>,
        Path(id): Path<String>,
        headers: HeaderMap,
    ) -> Response {
        let mut s = state.lock().unwrap();
        let auth_ok = auth_matches(&headers, &s.expected_key);
        s.requests.push(RecordedHttp {
            method: "GET".to_owned(),
            path: format!("/domains/{id}"),
            auth_ok,
            body: Value::Null,
        });
        if !auth_ok {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"name": "invalid_api_key", "message": "API key is invalid"})),
            )
                .into_response();
        }
        let Some(domain) = s.domains.get(&id).cloned() else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"name": "not_found", "message": "Domain not found"})),
            )
                .into_response();
        };
        (
            StatusCode::OK,
            Json(json!({
                "object": "domain",
                "id": domain.id,
                "name": domain.name,
                "status": domain.status,
                "records": domain.records,
            })),
        )
            .into_response()
    }

    async fn mock_list_domains(State(state): State<Arc<Mutex<MockDomainsState>>>) -> Response {
        state
            .lock()
            .unwrap()
            .list_hits
            .fetch_add(1, Ordering::SeqCst);
        (StatusCode::OK, Json(json!({"data": []}))).into_response()
    }

    async fn mock_delete_domain(State(state): State<Arc<Mutex<MockDomainsState>>>) -> Response {
        state
            .lock()
            .unwrap()
            .delete_hits
            .fetch_add(1, Ordering::SeqCst);
        (StatusCode::OK, Json(json!({"deleted": true}))).into_response()
    }

    async fn mock_redirect_target(State(state): State<Arc<Mutex<MockDomainsState>>>) -> Response {
        state
            .lock()
            .unwrap()
            .redirect_hits
            .fetch_add(1, Ordering::SeqCst);
        (StatusCode::OK, Json(json!({"id": FICTIONAL_DOMAIN_UUID}))).into_response()
    }

    #[test]
    fn config_uses_only_domains_key_never_sending_key_and_pins_urls() {
        // Having COMET_RESEND_API_KEY and COMET_RESEND_DELIVERY=enabled MUST NOT configure sender setup.
        let sending_only = HashMap::from([
            ("COMET_RESEND_DELIVERY".to_owned(), "enabled".to_owned()),
            (
                "COMET_RESEND_API_KEY".to_owned(),
                "re_sending_key_must_never_be_used".to_owned(),
            ),
            (
                "COMET_RESEND_FROM".to_owned(),
                "login@platform.example.invalid".to_owned(),
            ),
        ]);
        let cfg = RuntimeConfig::from_lookup(|k| sending_only.get(k).cloned());
        assert!(!cfg.is_configured());
        assert!(matches!(cfg.provider, ConfigState::Unconfigured));
        assert_eq!(
            cfg.platform_domain.as_deref(),
            Some("platform.example.invalid")
        );

        // Valid COMET_RESEND_DOMAINS_KEY configures pinned production URLs and redacts Debug.
        let valid = HashMap::from([(DOMAINS_KEY_ENV.to_owned(), FICTIONAL_DOMAINS_KEY.to_owned())]);
        let cfg = RuntimeConfig::from_lookup(|k| valid.get(k).cloned());
        assert!(cfg.is_configured());
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains(FICTIONAL_DOMAINS_KEY));
        assert!(dbg.contains("[REDACTED]"));

        let ConfigState::Configured(domains_cfg) = cfg.provider else {
            panic!("expected configured provider");
        };
        assert_eq!(
            domains_cfg.create_domain_url().unwrap().as_str(),
            "https://api.resend.com/domains"
        );
        assert_eq!(
            domains_cfg
                .domain_url(FICTIONAL_DOMAIN_UUID)
                .unwrap()
                .as_str(),
            format!("https://api.resend.com/domains/{FICTIONAL_DOMAIN_UUID}")
        );
        assert_eq!(
            domains_cfg
                .verify_domain_url(FICTIONAL_DOMAIN_UUID)
                .unwrap()
                .as_str(),
            format!("https://api.resend.com/domains/{FICTIONAL_DOMAIN_UUID}/verify")
        );

        for bad_id in [
            "",
            "00000000-0000-0000-0000-000000000000",
            "../emails",
            "4dd369bc-aa82-4ff3-97de-514ae3000ee0?extra=1",
            "not-a-uuid",
        ] {
            assert!(domains_cfg.domain_url(bad_id).is_err());
            assert!(domains_cfg.verify_domain_url(bad_id).is_err());
        }

        // Invalid non-empty COMET_RESEND_DOMAINS_KEY fails closed without echoing key.
        let overlong = "re_".to_owned() + &"a".repeat(MAX_API_KEY_BYTES);
        for bad_key in [
            "re_",
            "not_re_key_1234",
            " re_padded_key",
            "re_key\r\nX-Evil: 1",
            overlong.as_str(),
        ] {
            let env = HashMap::from([(DOMAINS_KEY_ENV.to_owned(), bad_key.to_owned())]);
            let bad = RuntimeConfig::from_lookup(|k| env.get(k).cloned());
            assert!(!bad.is_configured());
            match bad.provider {
                ConfigState::Invalid(msg) => assert!(!msg.contains(bad_key)),
                _ => panic!("expected Invalid for bad key"),
            }
        }

        for bad_endpoint in [
            "https://api.resend.com",
            "http://api.resend.com:80",
            "http://127.0.0.1",
            "http://127.0.0.1:8080/domains",
            "http://user:pass@127.0.0.1:8080",
        ] {
            assert!(
                DomainsConfig::loopback_for_testing(bad_endpoint, FICTIONAL_DOMAINS_KEY).is_err()
            );
        }
    }

    #[test]
    fn validates_sender_addresses_and_protects_platform_domain() {
        let (addr, dom) = validate_sender_address(
            "Hello@Mail.TenantA.Example.Invalid",
            Some("platform.example.invalid"),
        )
        .unwrap();
        assert_eq!(addr, "hello@mail.tenanta.example.invalid");
        assert_eq!(dom, "mail.tenanta.example.invalid");

        // Exact platform domain is rejected.
        assert!(
            validate_sender_address(
                "spoof@platform.example.invalid",
                Some("platform.example.invalid")
            )
            .is_err()
        );

        for bad in [
            "",
            "plain.example.invalid",
            "Name <hello@acme.example.invalid>",
            " hello@acme.example.invalid ",
            "a@acme.example.invalid,b@acme.example.invalid",
            "hello@127.0.0.1",
            "hello@localhost",
            "hello@mail.localhost",
            "hello@acme.example.invalid.",
            "hello@acme.example.invalid\r\nBcc: x@y.invalid",
        ] {
            assert!(
                validate_sender_address(bad, None).is_err(),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[sqlx::test]
    async fn enforces_admin_owner_authorization_and_rejects_disabled_and_agents(db: PgPool) {
        let tenant = create_tenant(&db, "Auth Tenant", "owner@auth.example.invalid").await;
        let admin = add_member(
            &db,
            tenant.workspace_id,
            "Admin",
            "admin@auth.example.invalid",
            "admin",
            true,
        )
        .await;
        let operator = add_member(
            &db,
            tenant.workspace_id,
            "Operator",
            "operator@auth.example.invalid",
            "operator",
            true,
        )
        .await;
        let approver = add_member(
            &db,
            tenant.workspace_id,
            "Approver",
            "approver@auth.example.invalid",
            "approver",
            true,
        )
        .await;
        let viewer = add_member(
            &db,
            tenant.workspace_id,
            "Viewer",
            "viewer@auth.example.invalid",
            "viewer",
            true,
        )
        .await;
        let disabled_admin = add_member(
            &db,
            tenant.workspace_id,
            "Disabled Admin",
            "disabled@auth.example.invalid",
            "admin",
            false,
        )
        .await;
        let unlisted_human =
            add_human_without_membership(&db, tenant.workspace_id, "Unlisted", true).await;
        let agent = add_agent(&db, tenant.workspace_id, "Codex").await;

        let unconfigured = RuntimeConfig {
            provider: ConfigState::Unconfigured,
            platform_domain: None,
        };

        with_test_runtime(unconfigured, async {
            let owner_status = manage(&db, &tenant.owner, "sender_status", &json!({}))
                .await
                .unwrap();
            assert_eq!(owner_status["configured"], false);
            assert!(owner_status["domain"].is_null());

            let admin_saved = manage(
                &db,
                &admin,
                "sender_save_domain",
                &json!({"from_address": "team@auth.example.invalid"}),
            )
            .await
            .unwrap();
            assert_eq!(admin_saved["status"], "draft");

            for denied in [
                &operator,
                &approver,
                &viewer,
                &disabled_admin,
                &unlisted_human,
                &agent,
            ] {
                assert!(
                    manage(&db, denied, "sender_status", &json!({}))
                        .await
                        .is_err()
                );
                assert!(
                    manage(
                        &db,
                        denied,
                        "sender_save_domain",
                        &json!({"from_address": "nope@auth.example.invalid"}),
                    )
                    .await
                    .is_err()
                );
                assert!(
                    manage(&db, denied, "sender_verify_domain", &json!({}))
                        .await
                        .is_err()
                );
            }

            // Unknown action and non-object inputs fail closed.
            assert!(
                manage(&db, &tenant.owner, "sender_delete", &json!({}))
                    .await
                    .is_err()
            );
            assert!(
                manage(&db, &tenant.owner, "sender_status", &json!([]))
                    .await
                    .is_err()
            );
        })
        .await;

        // Legacy workspace with zero workspace_members rows still permits its enabled human owner.
        let legacy_ws: Uuid =
            sqlx::query_scalar("INSERT INTO workspaces(name) VALUES('Legacy WS') RETURNING id")
                .fetch_one(&db)
                .await
                .unwrap();
        let legacy_owner = add_human_without_membership(&db, legacy_ws, "Legacy Owner", true).await;
        let legacy_disabled =
            add_human_without_membership(&db, legacy_ws, "Disabled Owner", false).await;
        let legacy_agent = add_agent(&db, legacy_ws, "Legacy Agent").await;

        let unconfigured = RuntimeConfig {
            provider: ConfigState::Unconfigured,
            platform_domain: None,
        };
        with_test_runtime(unconfigured, async {
            let st = manage(&db, &legacy_owner, "sender_status", &json!({}))
                .await
                .unwrap();
            assert_eq!(st["configured"], false);
            assert!(
                manage(&db, &legacy_disabled, "sender_status", &json!({}))
                    .await
                    .is_err()
            );
            assert!(
                manage(&db, &legacy_agent, "sender_status", &json!({}))
                    .await
                    .is_err()
            );
        })
        .await;
    }

    #[sqlx::test]
    async fn unconfigured_mode_allows_local_drafts_without_global_reservation_or_delivery(
        db: PgPool,
    ) {
        let tenant_a = create_tenant(&db, "Tenant A", "owner@a.example.invalid").await;
        let tenant_b = create_tenant(&db, "Tenant B", "owner@b.example.invalid").await;

        let unconfigured = RuntimeConfig {
            provider: ConfigState::Unconfigured,
            platform_domain: Some("platform.example.invalid".to_owned()),
        };

        with_test_runtime(unconfigured, async {
            let empty = manage(&db, &tenant_a.owner, "sender_status", &json!({}))
                .await
                .unwrap();
            assert_eq!(
                empty,
                json!({
                    "domain": null,
                    "from_address": null,
                    "status": null,
                    "records": [],
                    "configured": false,
                })
            );

            // Both tenants can save local drafts for the same domain while unconfigured.
            let draft_a = manage(
                &db,
                &tenant_a.owner,
                "sender_save_domain",
                &json!({"from_address": "hello@shared.example.invalid"}),
            )
            .await
            .unwrap();
            assert_eq!(
                draft_a,
                json!({
                    "domain": "shared.example.invalid",
                    "from_address": "hello@shared.example.invalid",
                    "status": "draft",
                    "records": [],
                    "configured": false,
                })
            );

            let draft_b = manage(
                &db,
                &tenant_b.owner,
                "sender_save_domain",
                &json!({"from_address": "news@shared.example.invalid"}),
            )
            .await
            .unwrap();
            assert_eq!(draft_b["status"], "draft");
            assert_eq!(draft_b["from_address"], "news@shared.example.invalid");
            assert_eq!(draft_b["configured"], false);

            // Verify fails closed with no external calls when unconfigured.
            assert!(
                manage(&db, &tenant_a.owner, "sender_verify_domain", &json!({}))
                    .await
                    .is_err()
            );

            // Platform domain is rejected even in local draft mode.
            assert!(
                manage(
                    &db,
                    &tenant_a.owner,
                    "sender_save_domain",
                    &json!({"from_address": "bad@platform.example.invalid"}),
                )
                .await
                .is_err()
            );
        })
        .await;

        let reserved_count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM workspace_sender_domains WHERE reserved")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(reserved_count, 0);

        let sender_accounts_count: i64 = sqlx::query_scalar("SELECT count(*) FROM sender_accounts")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(sender_accounts_count, 0);

        type AuditRow = (Option<Uuid>, Option<Uuid>, Option<Uuid>, String, Value);
        let audit_rows: Vec<AuditRow> =
            sqlx::query_as(
                "SELECT organization_id, workspace_id, actor_id, action, detail FROM tenant_audit WHERE workspace_id = $1",
            )
            .bind(tenant_a.workspace_id)
            .fetch_all(&db)
            .await
            .unwrap();
        assert_eq!(audit_rows.len(), 1);
        assert_eq!(audit_rows[0].0, Some(tenant_a.org_id));
        assert_eq!(audit_rows[0].1, Some(tenant_a.workspace_id));
        assert_eq!(audit_rows[0].2, Some(tenant_a.owner.id));
        assert_eq!(audit_rows[0].3, "sender_save_domain");
        assert_eq!(audit_rows[0].4["status"], "draft");
        assert_eq!(audit_rows[0].4["reserved"], false);
    }

    #[sqlx::test]
    async fn configured_lifecycle_reserves_verifies_audits_and_keeps_delivery_off(db: PgPool) {
        let tenant_a = create_tenant(&db, "Acme A", "owner@acme-a.example.invalid").await;
        let tenant_b = create_tenant(&db, "Acme B", "owner@acme-b.example.invalid").await;

        let server = MockDomainsServer::start(MockBehavior::Normal {
            next_ids: vec![
                FICTIONAL_DOMAIN_UUID.to_owned(),
                FICTIONAL_DOMAIN_UUID_2.to_owned(),
            ],
            verify_transitions: vec!["pending".to_owned(), "verified".to_owned()],
            existing_domains: vec!["preexisting.example.invalid".to_owned()],
        })
        .await;

        let runtime = server.runtime(Some("platform.example.invalid"));

        with_test_runtime(runtime, async {
            // Empty workspace returns nulls and configured=false even when key is present.
            let empty = manage(&db, &tenant_a.owner, "sender_status", &json!({}))
                .await
                .unwrap();
            assert_eq!(
                empty,
                json!({
                    "domain": null,
                    "from_address": null,
                    "status": null,
                    "records": [],
                    "configured": false,
                })
            );

            // Save domain registers with Resend, reserves uniquely, and returns normalized DNS records.
            let saved = manage(
                &db,
                &tenant_a.owner,
                "sender_save_domain",
                &json!({"from_address": "Hello@Mail.AcmeA.Example.Invalid"}),
            )
            .await
            .unwrap();
            assert_eq!(saved["domain"], "mail.acmea.example.invalid");
            assert_eq!(saved["from_address"], "hello@mail.acmea.example.invalid");
            assert_eq!(saved["status"], "not_started");
            assert_eq!(saved["configured"], true);
            let records = saved["records"].as_array().unwrap();
            assert_eq!(records.len(), 3);
            assert_eq!(
                records[0],
                json!({
                    "type": "MX",
                    "name": "send",
                    "value": "feedback-smtp.us-east-1.amazonses.com",
                    "priority": 10,
                })
            );
            assert_eq!(records[1]["type"], "TXT");
            assert!(records[1]["priority"].is_null());

            // Updating local-part on same domain keeps existing registration with no extra POST /domains.
            let updated_local = manage(
                &db,
                &tenant_a.owner,
                "sender_save_domain",
                &json!({"from_address": "updates@mail.acmea.example.invalid"}),
            )
            .await
            .unwrap();
            assert_eq!(
                updated_local["from_address"],
                "updates@mail.acmea.example.invalid"
            );
            assert_eq!(updated_local["status"], "not_started");
            assert_eq!(server.requests().len(), 1);

            // Tenant B cannot reserve Tenant A's domain; blocked locally with zero Resend calls.
            let err_b = manage(
                &db,
                &tenant_b.owner,
                "sender_save_domain",
                &json!({"from_address": "steal@mail.acmea.example.invalid"}),
            )
            .await
            .unwrap_err();
            assert!(err_b.to_string().contains("reserved by another workspace"));
            assert_eq!(server.requests().len(), 1);

            // First verify triggers POST /verify + GET /domains/{id} -> pending.
            let pending = manage(&db, &tenant_a.owner, "sender_verify_domain", &json!({}))
                .await
                .unwrap();
            assert_eq!(pending["status"], "pending");
            assert_eq!(pending["configured"], true);

            // Second verify triggers POST /verify + GET /domains/{id} -> verified.
            let verified = manage(&db, &tenant_a.owner, "sender_verify_domain", &json!({}))
                .await
                .unwrap();
            assert_eq!(verified["status"], "verified");
            assert_eq!(
                verified["from_address"],
                "updates@mail.acmea.example.invalid"
            );
            assert_eq!(verified["configured"], true);

            // Third verify when already verified checks GET /domains/{id} without redundant POST /verify.
            let reqs_before = server.requests().len();
            let rechecked = manage(&db, &tenant_a.owner, "sender_verify_domain", &json!({}))
                .await
                .unwrap();
            assert_eq!(rechecked["status"], "verified");
            let reqs_after = server.requests();
            assert_eq!(reqs_after.len(), reqs_before + 1);
            assert_eq!(reqs_after.last().unwrap().method, "GET");

            let count = server.requests().len();
            let blocked = manage(
                &db,
                &tenant_a.owner,
                "sender_save_domain",
                &json!({"from_address":"alt@new.example.invalid"}),
            )
            .await
            .unwrap_err();
            assert!(blocked.to_string().contains("must be released"));
            assert_eq!(server.requests().len(), count);
            // An unconfigured workspace cannot adopt a pre-existing domain.
            let conflict = manage(
                &db,
                &tenant_b.owner,
                "sender_save_domain",
                &json!({"from_address": "hi@preexisting.example.invalid"}),
            )
            .await
            .unwrap_err();
            assert!(conflict.to_string().contains("already exists in Resend"));
            assert!(!conflict.to_string().contains(FICTIONAL_DOMAINS_KEY));

            let still_intact = manage(&db, &tenant_a.owner, "sender_status", &json!({}))
                .await
                .unwrap();
            assert_eq!(still_intact["domain"], "mail.acmea.example.invalid");
            assert_eq!(still_intact["status"], "verified");

            // Tenant B sees only nulls, never Tenant A's verified from_address.
            let b_status = manage(&db, &tenant_b.owner, "sender_status", &json!({}))
                .await
                .unwrap();
            assert!(b_status["from_address"].is_null());
            assert_eq!(b_status["configured"], false);
        })
        .await;

        assert_eq!(server.list_hits(), 0);
        assert_eq!(server.delete_hits(), 0);
        for req in server.requests() {
            assert!(req.path.starts_with("/domains"));
            if req.path == "/domains" && req.method == "POST" {
                assert!(req.body["name"].is_string());
            }
            assert!(req.auth_ok, "expected Bearer COMET_RESEND_DOMAINS_KEY");
        }

        // Delivery tables remain untouched.
        let sender_accounts_count: i64 = sqlx::query_scalar("SELECT count(*) FROM sender_accounts")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(sender_accounts_count, 0);

        // No secrets leaked into tenant_audit.
        let audit_details: Vec<Value> =
            sqlx::query_scalar("SELECT detail FROM tenant_audit WHERE workspace_id = $1")
                .bind(tenant_a.workspace_id)
                .fetch_all(&db)
                .await
                .unwrap();
        assert!(audit_details.len() >= 5);
        for detail in audit_details {
            assert!(!detail.to_string().contains(FICTIONAL_DOMAINS_KEY));
        }
    }

    #[sqlx::test]
    async fn draft_registers_on_verify_once_configured_and_blocks_second_tenant(db: PgPool) {
        let tenant_a = create_tenant(&db, "Draft A", "owner@draft-a.example.invalid").await;
        let tenant_b = create_tenant(&db, "Draft B", "owner@draft-b.example.invalid").await;

        let unconfigured = RuntimeConfig {
            provider: ConfigState::Unconfigured,
            platform_domain: None,
        };
        with_test_runtime(unconfigured, async {
            manage(
                &db,
                &tenant_a.owner,
                "sender_save_domain",
                &json!({"from_address": "a@race.example.invalid"}),
            )
            .await
            .unwrap();
            manage(
                &db,
                &tenant_b.owner,
                "sender_save_domain",
                &json!({"from_address": "b@race.example.invalid"}),
            )
            .await
            .unwrap();
        })
        .await;

        let server = MockDomainsServer::start(MockBehavior::Normal {
            next_ids: vec![FICTIONAL_DOMAIN_UUID.to_owned()],
            verify_transitions: vec!["verified".to_owned()],
            existing_domains: Vec::new(),
        })
        .await;

        with_test_runtime(server.runtime(None), async {
            // Tenant A submits its draft on verify and claims the global reservation.
            let registered = manage(&db, &tenant_a.owner, "sender_verify_domain", &json!({}))
                .await
                .unwrap();
            assert_eq!(registered["domain"], "race.example.invalid");
            assert_eq!(registered["status"], "not_started");
            assert_eq!(registered["configured"], true);
            assert_eq!(registered["records"].as_array().unwrap().len(), 3);

            // Tenant B's draft now fails closed on verify without calling Resend.
            let reqs_before = server.requests().len();
            let err = manage(&db, &tenant_b.owner, "sender_verify_domain", &json!({}))
                .await
                .unwrap_err();
            assert!(err.to_string().contains("reserved by another workspace"));
            assert_eq!(server.requests().len(), reqs_before);
        })
        .await;
    }

    #[sqlx::test]
    async fn rejects_redirects_mismatched_domain_names_and_invalid_key(db: PgPool) {
        let tenant = create_tenant(&db, "FailClosed", "owner@fc.example.invalid").await;

        // 1. Redirects are never followed.
        let redirect_server = MockDomainsServer::start(MockBehavior::Redirect {
            status: StatusCode::FOUND,
            location: "/redirected-target".to_owned(),
        })
        .await;
        with_test_runtime(redirect_server.runtime(None), async {
            let err = manage(
                &db,
                &tenant.owner,
                "sender_save_domain",
                &json!({"from_address": "hi@redir.example.invalid"}),
            )
            .await
            .unwrap_err();
            assert!(err.to_string().contains("redirect"));
        })
        .await;
        assert_eq!(redirect_server.redirect_hits(), 0);

        // 2. Mismatched domain name returned by upstream fails closed with no reservation persisted.
        let mismatch_server = MockDomainsServer::start(MockBehavior::MismatchedName {
            id: FICTIONAL_DOMAIN_UUID.to_owned(),
            wrong_name: "other.example.invalid".to_owned(),
        })
        .await;
        with_test_runtime(mismatch_server.runtime(None), async {
            let err = manage(
                &db,
                &tenant.owner,
                "sender_save_domain",
                &json!({"from_address": "hi@expected.example.invalid"}),
            )
            .await
            .unwrap_err();
            assert!(err.to_string().contains("mismatched sending domain"));
        })
        .await;

        // No rows or dangling claims left behind.
        let saved_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM workspace_sender_domains")
            .fetch_one(&db)
            .await
            .unwrap();
        let claim_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM sender_domain_claims")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(saved_rows, 0);
        assert_eq!(claim_rows, 0);

        // 3. Invalid non-empty key fails closed on save and verify.
        let invalid_runtime = RuntimeConfig {
            provider: ConfigState::Invalid("COMET_RESEND_DOMAINS_KEY is invalid"),
            platform_domain: None,
        };
        with_test_runtime(invalid_runtime, async {
            assert!(
                manage(
                    &db,
                    &tenant.owner,
                    "sender_save_domain",
                    &json!({"from_address": "hi@invalid.example.invalid"}),
                )
                .await
                .is_err()
            );
            assert!(
                manage(&db, &tenant.owner, "sender_verify_domain", &json!({}))
                    .await
                    .is_err()
            );
            let status = manage(&db, &tenant.owner, "sender_status", &json!({}))
                .await
                .unwrap();
            assert_eq!(status["configured"], false);
        })
        .await;
    }

    #[sqlx::test]
    async fn multi_tenant_domains_key_refs_route_pins_and_tenant_rls_verified_lookup(db: PgPool) {
        let tenant_a = create_tenant(&db, "Tenant Alpha", "owner@alpha.example.invalid").await;
        let tenant_b = create_tenant(&db, "Tenant Beta", "owner@beta.example.invalid").await;
        let tenant_bad = create_tenant(&db, "Tenant Broken", "owner@broken.example.invalid").await;

        let key_a = "re_fictional_domains_alpha_0001";
        let key_b = "re_fictional_domains_beta_0002";
        let server_a = MockDomainsServer::start_with_key(
            key_a,
            MockBehavior::Normal {
                next_ids: vec![FICTIONAL_DOMAIN_UUID.to_owned()],
                verify_transitions: vec!["verified".to_owned()],
                existing_domains: Vec::new(),
            },
        )
        .await;
        let server_b = MockDomainsServer::start_with_key(
            key_b,
            MockBehavior::Normal {
                next_ids: vec![FICTIONAL_DOMAIN_UUID_2.to_owned()],
                verify_transitions: vec!["verified".to_owned()],
                existing_domains: Vec::new(),
            },
        )
        .await;

        let tenants_json = json!({
            tenant_a.workspace_id.to_string(): {
                "enabled": true,
                "api_key_ref": "env:COMET_RESEND_KEY_A",
                "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_A",
                "domains_key_ref": "env:COMET_RESEND_DOMAINS_A",
                "domain": "mail.alpha.example.invalid"
            },
            tenant_b.workspace_id.to_string(): {
                "enabled": true,
                "api_key_ref": "env:COMET_RESEND_KEY_B",
                "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_B",
                "domains_key_ref": "env:COMET_RESEND_DOMAINS_B",
                "from": "digest@mail.beta.example.invalid"
            },
            tenant_bad.workspace_id.to_string(): {
                "enabled": true,
                "api_key_ref": "env:COMET_RESEND_KEY_BAD",
                "webhook_secret_ref": "env:COMET_RESEND_WEBHOOK_A",
                "domains_key_ref": "env:COMET_RESEND_DOMAINS_MISSING"
            }
        })
        .to_string();

        let runtime = crate::resend::TestResendRuntime::from_env(&[
            ("COMET_RESEND_FROM", "login@platform.example.invalid"),
            ("COMET_RESEND_DOMAINS_KEY", FICTIONAL_DOMAINS_KEY),
            ("COMET_RESEND_TENANTS", &tenants_json),
            ("COMET_RESEND_KEY_A", "re_fictional_send_alpha_0001"),
            ("COMET_RESEND_KEY_B", "re_fictional_send_beta_0002"),
            ("COMET_RESEND_KEY_BAD", "re_fictional_send_bad_0003"),
            (
                "COMET_RESEND_WEBHOOK_A",
                "whsec_n0wqjht9A2X0qcHoLWswdKXhydL4tAdj",
            ),
            (
                "COMET_RESEND_WEBHOOK_B",
                "whsec_PI8abpLUC3XhWow/YLkk134qQci1A59tSnwukfCzhlQ=",
            ),
            ("COMET_RESEND_DOMAINS_A", key_a),
            ("COMET_RESEND_DOMAINS_B", key_b),
        ])
        .with_endpoint(tenant_a.workspace_id, &server_a.base_url)
        .with_endpoint(tenant_b.workspace_id, &server_b.base_url);

        crate::resend::with_test_runtime(runtime, async {
            // Tenant A cannot save a domain assigned to Tenant B or outside its own pinned domain.
            let err_wrong_dom = manage(
                &db,
                &tenant_a.owner,
                "sender_save_domain",
                &json!({"from_address": "hi@mail.beta.example.invalid"}),
            )
            .await
            .unwrap_err();
            assert!(
                err_wrong_dom
                    .to_string()
                    .contains("reserved by another workspace route")
            );

            let err_unpinned = manage(
                &db,
                &tenant_a.owner,
                "sender_save_domain",
                &json!({"from_address": "hi@other.example.invalid"}),
            )
            .await
            .unwrap_err();
            assert!(
                err_unpinned
                    .to_string()
                    .contains("does not match workspace Resend route")
            );

            // Tenant B has pinned `from`, so a different local-part on its domain is rejected.
            let err_wrong_from = manage(
                &db,
                &tenant_b.owner,
                "sender_save_domain",
                &json!({"from_address": "other@mail.beta.example.invalid"}),
            )
            .await
            .unwrap_err();
            assert!(
                err_wrong_from
                    .to_string()
                    .contains("does not match workspace Resend route")
            );

            // Tenant with missing domains_key_ref fails closed (never falls back to global key).
            let err_missing_ref = manage(
                &db,
                &tenant_bad.owner,
                "sender_save_domain",
                &json!({"from_address": "news@broken.example.invalid"}),
            )
            .await
            .unwrap_err();
            assert!(
                err_missing_ref
                    .to_string()
                    .contains("domains key reference")
            );
            assert!(!err_missing_ref.to_string().contains(FICTIONAL_DOMAINS_KEY));

            // Tenant A saves and verifies using its own domains_key_ref against Server A.
            let saved_a = manage(
                &db,
                &tenant_a.owner,
                "sender_save_domain",
                &json!({"from_address": "news@mail.alpha.example.invalid"}),
            )
            .await
            .unwrap();
            assert_eq!(saved_a["status"], "not_started");
            let mut conn = db.acquire().await.unwrap();
            assert!(
                verified_workspace_sender(&mut conn, tenant_a.workspace_id)
                    .await
                    .unwrap()
                    .is_none(),
                "unverified domain must not be eligible"
            );
            drop(conn);

            let verified_a = manage(&db, &tenant_a.owner, "sender_verify_domain", &json!({}))
                .await
                .unwrap();
            assert_eq!(verified_a["status"], "verified");

            // Tenant B saves and verifies using its own domains_key_ref against Server B.
            manage(
                &db,
                &tenant_b.owner,
                "sender_save_domain",
                &json!({"from_address": "digest@mail.beta.example.invalid"}),
            )
            .await
            .unwrap();
            let verified_b = manage(&db, &tenant_b.owner, "sender_verify_domain", &json!({}))
                .await
                .unwrap();
            assert_eq!(verified_b["status"], "verified");
        })
        .await;

        assert!(server_a.requests().iter().all(|r| r.auth_ok));
        assert!(server_b.requests().iter().all(|r| r.auth_ok));
        assert_eq!(server_a.requests().len(), 3);
        assert_eq!(server_b.requests().len(), 3);

        // Verify migration 0035 tenant RLS SELECT grant isolates workspace_sender_domains
        // while denying writes and blocking sender_domain_claims.
        let mut tx = db.begin().await.unwrap();
        crate::tenant_scope::enter(&mut tx, tenant_a.workspace_id)
            .await
            .unwrap();
        let own = verified_workspace_sender(&mut tx, tenant_a.workspace_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(own.domain, "mail.alpha.example.invalid");
        assert_eq!(own.from_address, "news@mail.alpha.example.invalid");
        assert!(
            verified_workspace_sender(&mut tx, tenant_b.workspace_id)
                .await
                .unwrap()
                .is_none(),
            "RLS must hide Tenant B's sending domain from Tenant A"
        );
        assert!(
            sqlx::query("UPDATE workspace_sender_domains SET status = 'draft'")
                .execute(&mut *tx)
                .await
                .is_err(),
            "tenant role must only have SELECT on workspace_sender_domains"
        );
        assert!(
            sqlx::query("SELECT count(*) FROM sender_domain_claims")
                .execute(&mut *tx)
                .await
                .is_err(),
            "tenant role must have zero grants on sender_domain_claims"
        );
        tx.rollback().await.unwrap();
    }
}
