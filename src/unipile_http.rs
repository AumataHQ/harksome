//! Low-level Unipile v1/v2 HTTP client, server-only credential resolution, RFC 7807 error
//! classification, rate-limit header parsing and webhook signature verification.

#[path = "unipile_v2_http.rs"]
pub mod v2;
#[path = "unipile_v2_send.rs"]
mod v2_send;

#[cfg(test)]
#[path = "unipile_v2_http_test.rs"]
mod v2_tests;

use anyhow::{Result, anyhow, bail, ensure};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use hmac::{Hmac, Mac};
use reqwest::header::{ACCEPT, HeaderMap, HeaderName, HeaderValue, RETRY_AFTER};
use reqwest::{Client, StatusCode, multipart, redirect};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::IpAddr;
use std::time::Duration;
use url::Url;
use uuid::Uuid;

use super::AccountStatus;

/// Server environment variable holding the explicit per-workspace allowlist of dedicated Unipile
/// credential aliases (JSON object mapping workspace UUID -> array of `env:UNIPILE_*` aliases).
pub const WORKSPACE_ALLOWLIST_ENV: &str = "COMET_UNIPILE_WORKSPACE_ALLOWLIST";
/// Dedicated prefix required for every Unipile credential alias.
pub const UNIPILE_ALIAS_PREFIX: &str = "UNIPILE_";
/// Reserved `sender_accounts.credential_ref` selecting opt-in tenant self-service Unipile V2
/// mailbox onboarding instead of a per-workspace `COMET_UNIPILE_WORKSPACE_ALLOWLIST` alias.
pub const SELF_SERVICE_CREDENTIAL_REF: &str = "env:UNIPILE_SELF_SERVICE";
/// Dedicated Unipile V2 scoped Account API Key for self-service tenant mailbox onboarding.
/// Must never be a Service Key and must never reuse any workspace allowlist alias key.
pub const SELF_SERVICE_API_KEY_ENV: &str = "COMET_UNIPILE_SELF_SERVICE_API_KEY";
/// Mandatory dedicated Unipile V2 Account Scope ID (`scope_...`) isolating self-service tenant
/// mailboxes from existing/internal scopes.
pub const SELF_SERVICE_ACCOUNT_SCOPE_ID_ENV: &str = "COMET_UNIPILE_SELF_SERVICE_ACCOUNT_SCOPE_ID";
/// Optional Unipile V2 DSN for self-service onboarding (defaults to and must be
/// `https://api.unipile.com` in production; required loopback `http://` in loopback test mode).
pub const SELF_SERVICE_DSN_ENV: &str = "COMET_UNIPILE_SELF_SERVICE_DSN";
/// Server environment variable opting into Unipile API v2 (`COMET_UNIPILE_V2=1`).
pub const UNIPILE_V2_ENV: &str = "COMET_UNIPILE_V2";
/// Official production Unipile API v2 origin (the only production host permitted in V2 mode).
pub const UNIPILE_V2_PRODUCTION_DSN: &str = "https://api.unipile.com";

const FORBIDDEN_ALIAS_SUFFIXES: [&str; 5] = [
    "_API_KEY",
    "_DSN",
    "_WEBHOOK_SECRET",
    "_NOTIFY_URL",
    "_ACCOUNT_SCOPE_ID",
];

#[allow(dead_code)]
type HmacSha256 = Hmac<Sha256>;

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const DEFAULT_THROTTLE_BACKOFF_SECS: i64 = 60;
const MAX_RETRY_AFTER_SECS: i64 = 86_400;
const MAX_ERROR_DETAIL_BYTES: usize = 512;

/// Controls which DSN targets a Unipile client may contact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DsnPolicy {
    /// Production default: requires HTTPS against an official `*.unipile.com` host
    /// with no embedded credentials, query string or fragment.
    ProductionHttpsOnly,
    /// Simulated/sandbox testing only: permits ONLY loopback HTTP (`127.0.0.1`, `::1`, `localhost`)
    /// so tests can never dial a real Unipile or external host.
    LoopbackHttpOnly,
}

/// Explicit server-configured allowlist mapping each authorized workspace UUID to its dedicated
/// `env:UNIPILE_*` credential aliases.
///
/// Security invariants:
/// - Fails closed when unconfigured, empty, or malformed.
/// - Rejects wildcard keys, non-UUID workspace keys, and non-Unipile env variable names.
/// - Enforces that each `env:UNIPILE_*` alias belongs to at most one workspace.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkspaceCredentialAllowlist {
    by_workspace: BTreeMap<Uuid, BTreeSet<String>>,
}

impl WorkspaceCredentialAllowlist {
    /// Load and validate the allowlist from `COMET_UNIPILE_WORKSPACE_ALLOWLIST`.
    /// Fails closed if the variable is missing, blank, or invalid.
    pub fn from_env() -> Result<Self> {
        let raw = std::env::var(WORKSPACE_ALLOWLIST_ENV).map_err(|_| {
            anyhow!(
                "Unipile credential allowlist ({WORKSPACE_ALLOWLIST_ENV}) is not configured on the server"
            )
        })?;
        ensure!(
            !raw.trim().is_empty(),
            "Unipile credential allowlist ({WORKSPACE_ALLOWLIST_ENV}) is empty on the server"
        );
        Self::from_json(&raw)
    }

    /// Parse and validate an explicit allowlist JSON object:
    /// `{"<workspace_uuid>": ["env:UNIPILE_<ALIAS>", ...]}`.
    pub fn from_json(raw: &str) -> Result<Self> {
        let parsed: BTreeMap<String, Vec<String>> = serde_json::from_str(raw.trim())
            .map_err(|_| anyhow!("Invalid {WORKSPACE_ALLOWLIST_ENV} JSON configuration"))?;
        let mut by_workspace: BTreeMap<Uuid, BTreeSet<String>> = BTreeMap::new();
        let mut owner_by_alias: BTreeMap<String, Uuid> = BTreeMap::new();

        for (workspace_key, aliases) in parsed {
            let workspace_id = Uuid::parse_str(workspace_key.trim()).map_err(|_| {
                anyhow!("{WORKSPACE_ALLOWLIST_ENV} keys must be exact workspace UUIDs")
            })?;
            let entry = by_workspace.entry(workspace_id).or_default();
            for raw_ref in aliases {
                let normalized_ref = raw_ref.trim();
                ensure!(
                    normalized_ref != SELF_SERVICE_CREDENTIAL_REF,
                    "{SELF_SERVICE_CREDENTIAL_REF} is reserved for opt-in self-service mailbox onboarding and cannot appear in {WORKSPACE_ALLOWLIST_ENV}"
                );
                let alias = parse_unipile_credential_alias(normalized_ref)?;
                if let Some(prev_ws) = owner_by_alias.get(alias) {
                    ensure!(
                        *prev_ws == workspace_id,
                        "Unipile credential alias cannot be shared across multiple workspaces"
                    );
                } else {
                    owner_by_alias.insert(alias.to_owned(), workspace_id);
                }
                entry.insert(normalized_ref.to_owned());
            }
        }
        Ok(Self { by_workspace })
    }

    /// Check whether `credential_ref` is a valid dedicated Unipile alias authorized for `workspace_id`.
    pub fn is_allowed(&self, workspace_id: Uuid, credential_ref: &str) -> bool {
        let trimmed = credential_ref.trim();
        parse_unipile_credential_alias(trimmed).is_ok()
            && self
                .by_workspace
                .get(&workspace_id)
                .is_some_and(|allowed| allowed.contains(trimmed))
    }

    /// Authorize `(workspace_id, credential_ref)` and return the bare `UNIPILE_<ALIAS>` prefix.
    /// Rejects non-Unipile names and cross-workspace aliases before any environment lookup.
    pub fn authorize<'a>(&self, workspace_id: Uuid, credential_ref: &'a str) -> Result<&'a str> {
        let trimmed = credential_ref.trim();
        let alias = parse_unipile_credential_alias(trimmed)?;
        let Some(allowed) = self.by_workspace.get(&workspace_id) else {
            bail!("Workspace has no server-authorized Unipile credentials configured");
        };
        ensure!(
            allowed.contains(trimmed),
            "Credential alias is not authorized for this workspace"
        );
        Ok(alias)
    }

    /// Return distinct bare `UNIPILE_<ALIAS>` prefixes configured across all workspaces
    /// strictly for server-side collision checks; never exposed to callers or logs.
    pub(crate) fn aliases(&self) -> Vec<String> {
        let mut out = BTreeSet::new();
        for refs in self.by_workspace.values() {
            for r in refs {
                if let Ok(alias) = parse_unipile_credential_alias(r) {
                    out.insert(alias.to_owned());
                }
            }
        }
        out.into_iter().collect()
    }
}

/// Returns `true` when `credential_ref` selects the reserved self-service mailbox setup track.
pub fn is_self_service_credential_ref(credential_ref: Option<&str>) -> bool {
    credential_ref
        .map(str::trim)
        .is_some_and(|raw| raw == SELF_SERVICE_CREDENTIAL_REF)
}

/// Dedicated, fail-closed server configuration for opt-in tenant self-service Unipile V2
/// email mailbox onboarding.
///
/// Security invariants:
/// - Disabled by default (`COMET_UNIPILE_SELF_SERVICE_MAILBOXES=enabled` + `COMET_UNIPILE_V2=1`).
/// - Requires a dedicated scoped Account API Key (`COMET_UNIPILE_SELF_SERVICE_API_KEY`) and
///   mandatory Account Scope ID (`COMET_UNIPILE_SELF_SERVICE_ACCOUNT_SCOPE_ID`).
/// - Never falls back to any `COMET_UNIPILE_WORKSPACE_ALLOWLIST` alias and fails closed if the
///   self-service API key or scope collides with any allowlisted workspace alias.
/// - Pins `https://api.unipile.com` in production and loopback `http://` only in test mode.
#[derive(Clone)]
pub struct SelfServiceUnipileConfig {
    config: UnipileConfig,
}

impl fmt::Debug for SelfServiceUnipileConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SelfServiceUnipileConfig")
            .field("dsn", &self.config.dsn_base())
            .field("api_key", &"[REDACTED]")
            .field(
                "webhook_secret",
                &self.config.webhook_secret().map(|_| "[REDACTED]"),
            )
            .field("account_scope_id", &self.config.account_scope_id())
            .field("policy", &self.config.policy())
            .finish()
    }
}

impl SelfServiceUnipileConfig {
    /// Load and validate dedicated self-service configuration from the process environment.
    /// Returns `Ok(None)` when opt-in self-service is disabled.
    pub fn from_env(policy: DsnPolicy) -> Result<Option<Self>> {
        Self::parse_with_v2(crate::live::v2(), policy, |k| std::env::var(k).ok())
    }

    /// Deterministic loader accepting a custom environment lookup without mutating process env.
    #[cfg(test)]
    pub fn from_lookup<F>(policy: DsnPolicy, lookup: F) -> Result<Option<Self>>
    where
        F: Fn(&str) -> Option<String>,
    {
        let v2_enabled = parse_unipile_v2_flag(lookup(UNIPILE_V2_ENV).as_deref());
        Self::parse_with_v2(v2_enabled, policy, lookup)
    }

    /// Deterministic parser with explicit V2 flag and custom environment lookup.
    pub fn parse_with_v2<F>(v2_enabled: bool, policy: DsnPolicy, lookup: F) -> Result<Option<Self>>
    where
        F: Fn(&str) -> Option<String>,
    {
        let enabled = crate::live::parse_self_service_mailboxes_flag(
            lookup(crate::live::SELF_SERVICE_MAILBOXES_ENV).as_deref(),
        )?;
        if !enabled {
            return Ok(None);
        }
        ensure!(
            v2_enabled,
            "{}=enabled requires {UNIPILE_V2_ENV}=1",
            crate::live::SELF_SERVICE_MAILBOXES_ENV
        );

        let api_key = non_empty(lookup(SELF_SERVICE_API_KEY_ENV)).ok_or_else(|| {
            anyhow!(
                "{SELF_SERVICE_API_KEY_ENV} must be configured when {}=enabled",
                crate::live::SELF_SERVICE_MAILBOXES_ENV
            )
        })?;
        let scope_raw = non_empty(lookup(SELF_SERVICE_ACCOUNT_SCOPE_ID_ENV)).ok_or_else(|| {
            anyhow!(
                "{SELF_SERVICE_ACCOUNT_SCOPE_ID_ENV} must be configured when {}=enabled",
                crate::live::SELF_SERVICE_MAILBOXES_ENV
            )
        })?;
        let scope_id = validate_account_scope_id(&scope_raw)?;
        let dsn_raw = non_empty(lookup(SELF_SERVICE_DSN_ENV));
        let webhook_secret = non_empty(lookup("COMET_UNIPILE_HOSTED_AUTH_SECRET"));
        if let Some(ref secret) = webhook_secret {
            ensure!(
                secret.len() >= 16 && !secret.bytes().any(|b| b == 0 || b == b'\r' || b == b'\n'),
                "COMET_UNIPILE_HOSTED_AUTH_SECRET must be at least 16 bytes and contain no control newlines or NUL"
            );
        }

        // Prevent broadening access to any existing per-workspace allowlist credential or scope.
        if let Some(raw_allowlist) = non_empty(lookup(WORKSPACE_ALLOWLIST_ENV)) {
            let allowlist = WorkspaceCredentialAllowlist::from_json(&raw_allowlist)?;
            for alias in allowlist.aliases() {
                if let Some(alias_key) = non_empty(lookup(&format!("{alias}_API_KEY"))) {
                    ensure!(
                        verify_custom_auth_header(&alias_key, &api_key).is_err(),
                        "{SELF_SERVICE_API_KEY_ENV} must be a dedicated scoped key and must not reuse any {WORKSPACE_ALLOWLIST_ENV} alias key"
                    );
                }
                if let Some(alias_scope) = non_empty(lookup(&format!("{alias}_ACCOUNT_SCOPE_ID"))) {
                    ensure!(
                        alias_scope != scope_id,
                        "{SELF_SERVICE_ACCOUNT_SCOPE_ID_ENV} must be a dedicated scope and must not reuse any {WORKSPACE_ALLOWLIST_ENV} alias scope"
                    );
                }
            }
        }

        let config = UnipileConfig::new_v2(
            dsn_raw.as_deref(),
            api_key,
            webhook_secret,
            None,
            Some(&scope_id),
            policy,
        )?;
        Ok(Some(Self { config }))
    }

    #[cfg(test)]
    pub fn loopback_for_testing(
        base_url: &str,
        api_key: impl Into<String>,
        account_scope_id: &str,
        webhook_secret: Option<String>,
    ) -> Result<Self> {
        let scope = validate_account_scope_id(account_scope_id)?;
        let config = UnipileConfig::new_v2(
            Some(base_url),
            api_key.into(),
            webhook_secret,
            None,
            Some(&scope),
            DsnPolicy::LoopbackHttpOnly,
        )?;
        Ok(Self { config })
    }

    pub fn account_scope_id(&self) -> &str {
        self.config
            .account_scope_id()
            .expect("SelfServiceUnipileConfig always carries a validated account_scope_id")
    }

    pub fn unipile_config(&self) -> &UnipileConfig {
        &self.config
    }

    pub fn into_unipile_config(self) -> UnipileConfig {
        self.config
    }

    #[allow(dead_code)]
    pub fn with_timeouts(mut self, connect: Duration, request: Duration) -> Self {
        self.config = self.config.with_timeouts(connect, request);
        self
    }
}

/// Safe server-only Unipile configuration. Secrets are redacted in Debug output.
#[derive(Clone)]
pub struct UnipileConfig {
    dsn: Url,
    api_key: String,
    webhook_secret: Option<String>,
    notify_url: Option<Url>,
    account_scope_id: Option<String>,
    policy: DsnPolicy,
    use_v2: bool,
    connect_timeout: Duration,
    request_timeout: Duration,
}

impl fmt::Debug for UnipileConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UnipileConfig")
            .field("dsn", &self.dsn.as_str())
            .field("api_key", &"[REDACTED]")
            .field(
                "webhook_secret",
                &self.webhook_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("notify_url", &self.notify_url.as_ref().map(|u| u.as_str()))
            .field("account_scope_id", &self.account_scope_id)
            .field("policy", &self.policy)
            .field("use_v2", &self.use_v2)
            .field("connect_timeout", &self.connect_timeout)
            .field("request_timeout", &self.request_timeout)
            .finish()
    }
}

impl UnipileConfig {
    /// Build a validated server-side Unipile configuration.
    /// Opts into V2 automatically when `COMET_UNIPILE_V2=1` is set in the process environment.
    #[cfg(test)]
    pub fn new(
        dsn: &str,
        api_key: String,
        webhook_secret: Option<String>,
        notify_url: Option<&str>,
        policy: DsnPolicy,
    ) -> Result<Self> {
        Self::new_with_version(
            dsn,
            api_key,
            webhook_secret,
            notify_url,
            None,
            policy,
            unipile_v2_enabled_from_env(),
        )
    }

    /// Build a validated Unipile V2 configuration. When `dsn` is omitted under
    /// `DsnPolicy::ProductionHttpsOnly`, defaults to `https://api.unipile.com`.
    #[allow(dead_code)]
    pub fn new_v2(
        dsn: Option<&str>,
        api_key: String,
        webhook_secret: Option<String>,
        notify_url: Option<&str>,
        account_scope_id: Option<&str>,
        policy: DsnPolicy,
    ) -> Result<Self> {
        let resolved_dsn = match dsn.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => raw,
            None if policy == DsnPolicy::ProductionHttpsOnly => UNIPILE_V2_PRODUCTION_DSN,
            None => {
                bail!("Loopback Unipile V2 configuration requires an explicit loopback base URL")
            }
        };
        Self::new_with_version(
            resolved_dsn,
            api_key,
            webhook_secret,
            notify_url,
            account_scope_id,
            policy,
            true,
        )
    }

    fn new_with_version(
        dsn: &str,
        api_key: String,
        webhook_secret: Option<String>,
        notify_url: Option<&str>,
        account_scope_id: Option<&str>,
        policy: DsnPolicy,
        use_v2: bool,
    ) -> Result<Self> {
        let dsn = if use_v2 {
            validate_dsn_v2(dsn, policy)?
        } else {
            validate_dsn(dsn, policy)?
        };
        let api_key = validate_secret("API key", api_key)?;
        let webhook_secret = webhook_secret
            .map(|s| validate_secret("webhook secret", s))
            .transpose()?;
        let notify_url = notify_url
            .map(|u| validate_callback_url("notify_url", u, policy))
            .transpose()?;
        let account_scope_id = account_scope_id
            .map(validate_account_scope_id)
            .transpose()?;
        Ok(Self {
            dsn,
            api_key,
            webhook_secret,
            notify_url,
            account_scope_id,
            policy,
            use_v2,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
        })
    }

    /// Construct a loopback-only V1 configuration for simulated provider contract tests.
    /// Rejects any non-loopback URL so tests cannot reach external services.
    #[allow(dead_code)]
    pub fn loopback_for_testing(
        base_url: &str,
        api_key: impl Into<String>,
        webhook_secret: Option<String>,
    ) -> Result<Self> {
        Self::new_with_version(
            base_url,
            api_key.into(),
            webhook_secret,
            None,
            None,
            DsnPolicy::LoopbackHttpOnly,
            false,
        )
    }

    /// Construct a loopback-only V2 configuration for simulated provider contract tests.
    /// Rejects any non-loopback URL so tests cannot reach external services.
    #[allow(dead_code)]
    pub fn loopback_for_testing_v2(
        base_url: &str,
        api_key: impl Into<String>,
        webhook_secret: Option<String>,
    ) -> Result<Self> {
        Self::new_with_version(
            base_url,
            api_key.into(),
            webhook_secret,
            None,
            None,
            DsnPolicy::LoopbackHttpOnly,
            true,
        )
    }

    /// Explicitly toggle V2 mode while re-validating the DSN against V2 production host pinning.
    #[allow(dead_code)]
    pub fn with_v2(mut self, enabled: bool) -> Result<Self> {
        if enabled {
            self.dsn = validate_dsn_v2(self.dsn.as_str(), self.policy)?;
        } else {
            self.dsn = validate_dsn(self.dsn.as_str(), self.policy)?;
        }
        self.use_v2 = enabled;
        Ok(self)
    }

    #[allow(dead_code)]
    pub fn with_account_scope_id(mut self, scope_id: &str) -> Result<Self> {
        self.account_scope_id = Some(validate_account_scope_id(scope_id)?);
        Ok(self)
    }

    #[allow(dead_code)]
    pub fn with_timeouts(mut self, connect: Duration, request: Duration) -> Self {
        self.connect_timeout = connect;
        self.request_timeout = request;
        self
    }

    #[allow(dead_code)]
    pub fn with_notify_url(mut self, notify_url: &str) -> Result<Self> {
        self.notify_url = Some(validate_callback_url(
            "notify_url",
            notify_url,
            self.policy,
        )?);
        Ok(self)
    }

    /// Resolve a sender's `credential_ref` (`env:UNIPILE_<ALIAS>`) strictly through the server's
    /// explicit per-workspace allowlist, with NO arbitrary env lookup and NO raw or global fallback.
    ///
    /// Dedicated variables read ONLY after `(workspace_id, credential_ref)` is authorized:
    /// - API version opt-in (optional): `COMET_UNIPILE_V2=1`
    /// - API key (required): `<ALIAS>_API_KEY`
    /// - DSN: `<ALIAS>_DSN` (required in V1 and loopback mode; optional in production V2 where it
    ///   defaults to `https://api.unipile.com` and rejects any other production host)
    /// - Webhook secret (optional; required for signed callbacks): `<ALIAS>_WEBHOOK_SECRET`
    /// - Notify URL (optional): `<ALIAS>_NOTIFY_URL`
    /// - V2 Account Scope ID (optional, V2 only): `<ALIAS>_ACCOUNT_SCOPE_ID`
    #[allow(dead_code)]
    pub fn from_workspace_credential_ref(
        workspace_id: Uuid,
        credential_ref: &str,
        allowlist: &WorkspaceCredentialAllowlist,
        policy: DsnPolicy,
    ) -> Result<Self> {
        Self::from_workspace_credential_ref_with_lookup(
            workspace_id,
            credential_ref,
            allowlist,
            policy,
            |k| std::env::var(k).ok(),
        )
    }

    /// Deterministic resolver accepting a custom environment lookup (useful for unit tests without
    /// mutating process-wide environment variables).
    pub fn from_workspace_credential_ref_with_lookup<F>(
        workspace_id: Uuid,
        credential_ref: &str,
        allowlist: &WorkspaceCredentialAllowlist,
        policy: DsnPolicy,
        lookup: F,
    ) -> Result<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        let alias = allowlist.authorize(workspace_id, credential_ref)?;
        let use_v2 = parse_unipile_v2_flag(lookup(UNIPILE_V2_ENV).as_deref());
        let api_key = non_empty(lookup(&format!("{alias}_API_KEY"))).ok_or_else(|| {
            anyhow!("Unipile API key is not configured on the server for this workspace alias")
        })?;
        let dsn = match non_empty(lookup(&format!("{alias}_DSN"))) {
            Some(configured) => configured,
            None if use_v2 && policy == DsnPolicy::ProductionHttpsOnly => {
                UNIPILE_V2_PRODUCTION_DSN.to_owned()
            }
            None => {
                bail!("Unipile DSN is not configured on the server for this workspace alias")
            }
        };
        let webhook_secret = non_empty(lookup(&format!("{alias}_WEBHOOK_SECRET")));
        let notify_url = non_empty(lookup(&format!("{alias}_NOTIFY_URL")));
        let account_scope_id = if use_v2 {
            non_empty(lookup(&format!("{alias}_ACCOUNT_SCOPE_ID")))
        } else {
            None
        };
        Self::new_with_version(
            &dsn,
            api_key,
            webhook_secret,
            notify_url.as_deref(),
            account_scope_id.as_deref(),
            policy,
            use_v2,
        )
    }

    pub fn dsn_base(&self) -> String {
        self.dsn.as_str().trim_end_matches('/').to_owned()
    }

    pub fn notify_url(&self) -> Option<&str> {
        self.notify_url.as_ref().map(Url::as_str)
    }

    #[allow(dead_code)]
    pub fn webhook_secret(&self) -> Option<&str> {
        self.webhook_secret.as_deref()
    }

    #[allow(dead_code)]
    pub fn account_scope_id(&self) -> Option<&str> {
        self.account_scope_id.as_deref()
    }

    pub fn policy(&self) -> DsnPolicy {
        self.policy
    }

    #[allow(dead_code)]
    pub fn is_v2(&self) -> bool {
        self.use_v2
    }

    pub fn is_loopback(&self) -> bool {
        is_loopback_url(&self.dsn)
    }
}

pub fn parse_unipile_v2_flag(raw: Option<&str>) -> bool {
    raw.is_some_and(|v| v.trim() == "1")
}

#[cfg(test)]
pub fn unipile_v2_enabled_from_env() -> bool {
    parse_unipile_v2_flag(std::env::var(UNIPILE_V2_ENV).ok().as_deref())
}

fn validate_account_scope_id(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(
        trimmed.starts_with("scope_")
            && trimmed.len() > "scope_".len()
            && trimmed.len() <= 128
            && trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')),
        "Configured Unipile V2 account_scope_id must match ^scope_[A-Za-z0-9_-]{{1,122}}$"
    );
    Ok(trimmed.to_owned())
}

pub fn parse_credential_ref(credential_ref: &str) -> Result<&str> {
    let Some(name) = credential_ref.strip_prefix("env:") else {
        bail!("credential_ref must use env:<SERVER_VAR> syntax. Never store raw secrets.");
    };
    ensure!(
        !name.is_empty()
            && name.len() <= 100
            && name.starts_with(|c: char| c.is_ascii_uppercase())
            && name
                .bytes()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_'),
        "credential_ref must name a server environment variable matching ^env:[A-Z][A-Z0-9_]{{0,99}}$"
    );
    Ok(name)
}

/// Validate that `credential_ref` names a dedicated Unipile credential alias (`env:UNIPILE_<ALIAS>`)
/// rather than an arbitrary server environment variable or concrete secret suffix.
pub fn parse_unipile_credential_alias(credential_ref: &str) -> Result<&str> {
    let name = parse_credential_ref(credential_ref)?;
    let Some(suffix) = name.strip_prefix(UNIPILE_ALIAS_PREFIX) else {
        bail!(
            "Unipile credential_ref must use a dedicated env:UNIPILE_<ALIAS> alias; arbitrary environment variables are not permitted"
        );
    };
    ensure!(
        !suffix.is_empty()
            && suffix.len() <= 80
            && suffix.starts_with(|c: char| c.is_ascii_uppercase() || c.is_ascii_digit())
            && !FORBIDDEN_ALIAS_SUFFIXES.iter().any(|s| name.ends_with(s)),
        "Invalid Unipile credential alias; use env:UNIPILE_<ALIAS> without _API_KEY/_DSN/_WEBHOOK_SECRET/_NOTIFY_URL suffixes"
    );
    Ok(name)
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    })
}

fn validate_secret(label: &str, value: String) -> Result<String> {
    let trimmed = value.trim();
    ensure!(
        !trimmed.is_empty()
            && trimmed.len() <= 2048
            && !trimmed.bytes().any(|b| b < 0x20 || b == 0x7f),
        "Configured Unipile {label} is empty or contains control characters"
    );
    Ok(trimmed.to_owned())
}

fn is_loopback_url(url: &Url) -> bool {
    match url.host_str() {
        Some("localhost") | Some("127.0.0.1") | Some("::1") | Some("[::1]") => true,
        Some(host) => host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback()),
        None => false,
    }
}

pub fn validate_dsn(raw: &str, policy: DsnPolicy) -> Result<Url> {
    let url = Url::parse(raw.trim()).map_err(|_| anyhow!("Invalid Unipile DSN URL"))?;
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "Unipile DSN must not embed credentials"
    );
    ensure!(
        url.query().is_none() && url.fragment().is_none(),
        "Unipile DSN must not contain a query string or fragment"
    );
    ensure!(
        matches!(url.path(), "" | "/"),
        "Unipile DSN must be an origin URL without a path"
    );
    let host = url
        .host_str()
        .ok_or_else(|| anyhow!("Unipile DSN requires a hostname"))?;
    match policy {
        DsnPolicy::ProductionHttpsOnly => {
            ensure!(
                url.scheme() == "https",
                "Production Unipile DSN must use https://"
            );
            ensure!(
                !is_loopback_url(&url),
                "Production Unipile DSN must not target loopback"
            );
            let lower = host.to_ascii_lowercase();
            ensure!(
                lower == "api.unipile.com" || lower.ends_with(".unipile.com"),
                "Production Unipile DSN host must be an official *.unipile.com endpoint"
            );
        }
        DsnPolicy::LoopbackHttpOnly => {
            ensure!(
                url.scheme() == "http" && is_loopback_url(&url),
                "Simulated Unipile client permits loopback http:// URLs only"
            );
        }
    }
    Ok(url)
}

/// Strict DSN validation for Unipile V2: in production, refuses any host or port other than
/// `https://api.unipile.com` so API credentials can never be forwarded to another endpoint.
pub fn validate_dsn_v2(raw: &str, policy: DsnPolicy) -> Result<Url> {
    let url = validate_dsn(raw, policy)?;
    if policy == DsnPolicy::ProductionHttpsOnly {
        let host = url
            .host_str()
            .ok_or_else(|| anyhow!("Unipile V2 DSN requires a hostname"))?;
        ensure!(
            host.eq_ignore_ascii_case("api.unipile.com") && url.port().is_none(),
            "Production Unipile V2 DSN must be https://api.unipile.com"
        );
    }
    Ok(url)
}

pub fn validate_callback_url(label: &str, raw: &str, policy: DsnPolicy) -> Result<Url> {
    let url = Url::parse(raw.trim()).map_err(|_| anyhow!("Invalid {label} URL"))?;
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "{label} must not embed credentials"
    );
    ensure!(
        url.fragment().is_none(),
        "{label} must not contain a fragment"
    );
    match policy {
        DsnPolicy::ProductionHttpsOnly => {
            ensure!(
                url.scheme() == "https" && !is_loopback_url(&url),
                "{label} must be a non-loopback https:// URL"
            );
        }
        DsnPolicy::LoopbackHttpOnly => {
            ensure!(
                matches!(url.scheme(), "http" | "https"),
                "{label} must use http:// or https://"
            );
        }
    }
    Ok(url)
}

/// Rate limit metadata parsed from Unipile response headers.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RateLimitInfo {
    pub retry_after_at: Option<DateTime<Utc>>,
    pub limit: Option<u64>,
    pub remaining: Option<u64>,
    pub reset_at: Option<DateTime<Utc>>,
}

/// Classification of whether an HTTP operation mutates external provider state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpOpKind {
    Read,
    Write,
}

/// Classified Unipile HTTP error. Distinguishes pre-dispatch failures from ambiguous/uncertain
/// write outcomes so callers never perform blind resends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderCallError {
    Throttled {
        retry_after_at: DateTime<Utc>,
        http_status: u16,
        code: String,
        detail: String,
        req_id: Option<String>,
        rate_limit: RateLimitInfo,
    },
    Disconnected {
        account_status: AccountStatus,
        http_status: u16,
        code: String,
        detail: String,
        req_id: Option<String>,
    },
    Transient {
        http_status: Option<u16>,
        code: String,
        detail: String,
        req_id: Option<String>,
        retry_after_at: Option<DateTime<Utc>>,
    },
    Uncertain {
        http_status: Option<u16>,
        code: String,
        detail: String,
        req_id: Option<String>,
    },
    Permanent {
        http_status: u16,
        code: String,
        detail: String,
        req_id: Option<String>,
    },
}

impl fmt::Display for ProviderCallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Throttled {
                code,
                detail,
                retry_after_at,
                ..
            } => write!(
                f,
                "Unipile throttled ({code}) until {retry_after_at}: {detail}"
            ),
            Self::Disconnected {
                account_status,
                code,
                detail,
                ..
            } => write!(
                f,
                "Unipile account {} ({code}): {detail}",
                account_status.as_str()
            ),
            Self::Transient { code, detail, .. } => {
                write!(f, "Unipile transient error ({code}): {detail}")
            }
            Self::Uncertain { code, detail, .. } => {
                write!(f, "Unipile uncertain outcome ({code}): {detail}")
            }
            Self::Permanent { code, detail, .. } => {
                write!(f, "Unipile rejected request ({code}): {detail}")
            }
        }
    }
}

impl std::error::Error for ProviderCallError {}

#[derive(Debug, Deserialize)]
struct Rfc7807Error {
    #[serde(rename = "type")]
    error_type: Option<String>,
    title: Option<String>,
    detail: Option<String>,
    req_id: Option<String>,
    message: Option<String>,
}

/// Request payload for `POST /api/v1/hosted/accounts/link`.
#[derive(Clone, Debug, Serialize)]
pub struct HostedAuthLinkRequest {
    #[serde(rename = "type")]
    pub flow_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub providers: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reconnect_account: Option<String>,
    pub api_url: String,
    #[serde(rename = "expiresOn")]
    pub expires_on: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notify_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub success_redirect_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_redirect_url: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct HostedAuthLinkResponse {
    pub url: Option<String>,
    pub link: Option<String>,
}

impl HostedAuthLinkResponse {
    pub fn resolved_url(&self) -> Option<&str> {
        self.url
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| self.link.as_deref().filter(|s| !s.is_empty()))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RemoteAccountSource {
    pub id: Option<String>,
    pub status: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RemoteAccount {
    pub id: String,
    #[serde(rename = "type")]
    pub account_type: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub sources: Vec<RemoteAccountSource>,
    #[serde(default)]
    pub connection_params: Value,
}

#[allow(dead_code)]
#[derive(Clone, Debug, Deserialize)]
pub struct RemoteAccountList {
    #[serde(default)]
    pub items: Vec<RemoteAccount>,
    #[serde(default)]
    pub cursor: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeleteAccountOutcome {
    Deleted,
    AlreadyAbsent,
}

#[derive(Clone, Debug)]
pub struct SendEmailPayload {
    pub account_id: String,
    pub to_email: String,
    pub to_name: Option<String>,
    pub subject: String,
    pub body: String,
    pub reply_to: Option<String>,
    pub from_alias: Option<String>,
    pub custom_headers: Vec<(String, String)>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct EmailSentResponse {
    pub tracking_id: Option<String>,
    pub provider_id: Option<String>,
    pub provider_immutable_id: Option<String>,
    pub message_id: Option<String>,
    pub id: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct RemoteEmailHeader {
    pub name: String,
    pub value: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct RemoteEmailRecipient {
    pub identifier: Option<String>,
    pub email: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct RemoteEmailItem {
    pub id: Option<String>,
    pub provider_id: Option<String>,
    pub provider_immutable_id: Option<String>,
    pub tracking_id: Option<String>,
    #[serde(default)]
    pub to_attendees: Vec<RemoteEmailRecipient>,
    #[serde(default)]
    pub to: Vec<RemoteEmailRecipient>,
    #[serde(default)]
    pub headers: Vec<RemoteEmailHeader>,
}

#[derive(Clone, Debug, Deserialize)]
struct RemoteEmailList {
    #[serde(default)]
    items: Vec<RemoteEmailItem>,
}

#[allow(dead_code)]
#[derive(Clone, Debug, Deserialize)]
pub struct RemoteUserProfile {
    pub provider_id: String,
    #[serde(default)]
    pub public_identifier: Option<String>,
    #[serde(default)]
    pub sales_profile_id: Option<String>,
}

/// LinkedIn InMail credit balance returned by Unipile V2
/// `GET /v2/{account_id}/linkedin/inmail-credits`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkedinInmailCredits {
    pub classic: Option<u64>,
    pub sales_navigator: Option<u64>,
    pub recruiter: Option<u64>,
}

impl LinkedinInmailCredits {
    pub fn has_sales_navigator(&self) -> bool {
        self.sales_navigator.is_some_and(|n| n > 0)
    }

    pub fn has_classic(&self) -> bool {
        self.classic.is_some_and(|n| n > 0)
    }

    #[allow(dead_code)]
    pub fn has_recruiter(&self) -> bool {
        self.recruiter.is_some_and(|n| n > 0)
    }
}

/// Verified metadata for a single chat fetched via `GET /v2/{account_id}/chats/{chat_id}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteChatDetail {
    pub id: String,
    pub is_1to1: bool,
    pub read_only: bool,
    pub attendee_provider_id: Option<String>,
    pub attendee_public_identifier: Option<String>,
    pub inbox_id: Option<String>,
}

#[derive(Clone, Debug)]
pub struct StartChatPayload {
    pub account_id: String,
    pub attendee_provider_id: String,
    pub text: String,
    pub subject: Option<String>,
    pub inmail: bool,
    pub linkedin_api: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ChatStartedResponse {
    pub chat_id: Option<String>,
    pub message_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct MessageSentResponse {
    pub message_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct RemoteChatItem {
    pub id: String,
    #[serde(default)]
    pub attendee_provider_id: Option<String>,
    #[serde(default)]
    pub attendees: Vec<RemoteChatAttendee>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct RemoteChatAttendee {
    #[serde(default)]
    pub provider_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
struct RemoteChatList {
    #[serde(default)]
    items: Vec<RemoteChatItem>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct RemoteChatMessage {
    pub id: String,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub is_sender: Value,
    #[serde(default)]
    pub timestamp: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, Deserialize)]
struct RemoteChatMessageList {
    #[serde(default)]
    items: Vec<RemoteChatMessage>,
}

/// Typed async HTTP client for Unipile API v1 and opt-in v2 (`COMET_UNIPILE_V2=1`).
#[derive(Clone, Debug)]
pub struct UnipileClient {
    config: UnipileConfig,
    http: Client,
}

impl UnipileClient {
    pub fn new(config: UnipileConfig) -> Result<Self> {
        if config.use_v2 {
            validate_dsn_v2(config.dsn.as_str(), config.policy)?;
        }
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        headers.insert(
            HeaderName::from_static("x-api-key"),
            HeaderValue::from_str(&config.api_key)
                .map_err(|_| anyhow!("Configured Unipile API key contains invalid header bytes"))?,
        );
        let mut builder = Client::builder()
            .default_headers(headers)
            .redirect(redirect::Policy::none())
            .connect_timeout(config.connect_timeout)
            .timeout(config.request_timeout);
        if config.policy == DsnPolicy::LoopbackHttpOnly {
            builder = builder.no_proxy();
        }
        let http = builder
            .build()
            .map_err(|e| anyhow!("Failed to initialize Unipile HTTP client: {e}"))?;
        Ok(Self { config, http })
    }

    pub fn config(&self) -> &UnipileConfig {
        &self.config
    }

    /// Returns `true` when this client targets Unipile API v2 (`COMET_UNIPILE_V2=1` or explicit
    /// loopback V2 test config), or `false` for Unipile API v1.
    pub fn is_v2(&self) -> bool {
        self.config.use_v2
    }

    pub(crate) fn http(&self) -> &Client {
        &self.http
    }

    pub(crate) fn endpoint(&self, path: &str) -> String {
        debug_assert!(path.starts_with('/'), "endpoint path must start with '/'");
        format!("{}{}", self.config.dsn_base(), path)
    }

    pub async fn create_hosted_auth_link(
        &self,
        req: &HostedAuthLinkRequest,
    ) -> Result<HostedAuthLinkResponse, ProviderCallError> {
        if self.is_v2() {
            return v2::create_hosted_auth_link(self, req).await;
        }
        let resp = self
            .http
            .post(self.endpoint("/api/v1/hosted/accounts/link"))
            .json(req)
            .send()
            .await
            .map_err(|e| classify_transport_error(e, HttpOpKind::Write))?;
        parse_json_response(resp, HttpOpKind::Write).await
    }

    pub async fn get_account(
        &self,
        provider_account_id: &str,
    ) -> Result<RemoteAccount, ProviderCallError> {
        if self.is_v2() {
            return v2::get_account(self, provider_account_id).await;
        }
        let encoded = encode_path_segment(provider_account_id);
        let resp = self
            .http
            .get(self.endpoint(&format!("/api/v1/accounts/{encoded}")))
            .send()
            .await
            .map_err(|e| classify_transport_error(e, HttpOpKind::Read))?;
        parse_json_response(resp, HttpOpKind::Read).await
    }

    #[allow(dead_code)]
    pub async fn list_accounts(
        &self,
        limit: u32,
        cursor: Option<&str>,
    ) -> Result<RemoteAccountList, ProviderCallError> {
        if self.is_v2() {
            return v2::list_accounts(self, limit, cursor).await;
        }
        let mut req = self
            .http
            .get(self.endpoint("/api/v1/accounts"))
            .query(&[("limit", limit.clamp(1, 250).to_string())]);
        if let Some(c) = cursor {
            req = req.query(&[("cursor", c)]);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| classify_transport_error(e, HttpOpKind::Read))?;
        parse_json_response(resp, HttpOpKind::Read).await
    }

    pub async fn delete_account(
        &self,
        provider_account_id: &str,
        revoke_provider_session: bool,
    ) -> Result<DeleteAccountOutcome, ProviderCallError> {
        if self.is_v2() {
            return v2::delete_account(self, provider_account_id).await;
        }
        let encoded = encode_path_segment(provider_account_id);
        let resp = self
            .http
            .delete(self.endpoint(&format!("/api/v1/accounts/{encoded}")))
            .query(&[(
                "provider_session_revoke",
                if revoke_provider_session {
                    "true"
                } else {
                    "false"
                },
            )])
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
        if status.is_success() {
            return Ok(DeleteAccountOutcome::Deleted);
        }
        Err(classify_http_error(resp, HttpOpKind::Write).await)
    }

    pub async fn send_email(
        &self,
        payload: &SendEmailPayload,
    ) -> Result<EmailSentResponse, ProviderCallError> {
        if self.is_v2() {
            return self.v2_send_email(payload).await;
        }
        let mut to_entry = BTreeMap::new();
        to_entry.insert("identifier", payload.to_email.as_str());
        if let Some(name) = payload.to_name.as_deref().filter(|s| !s.is_empty()) {
            to_entry.insert("display_name", name);
        }
        let to_json =
            serde_json::to_string(&[to_entry]).map_err(|e| ProviderCallError::Permanent {
                http_status: 400,
                code: "invalid_payload".into(),
                detail: truncate_detail(&e.to_string()),
                req_id: None,
            })?;
        let headers_json = serde_json::to_string(
            &payload
                .custom_headers
                .iter()
                .map(|(name, value)| json!({"name": name, "value": value}))
                .collect::<Vec<_>>(),
        )
        .map_err(|e| ProviderCallError::Permanent {
            http_status: 400,
            code: "invalid_headers".into(),
            detail: truncate_detail(&e.to_string()),
            req_id: None,
        })?;

        let mut form = multipart::Form::new()
            .text("account_id", payload.account_id.clone())
            .text("to", to_json)
            .text("subject", payload.subject.clone())
            .text("body", payload.body.clone())
            .text("custom_headers", headers_json);
        if let Some(reply_to) = &payload.reply_to {
            form = form.text("reply_to", reply_to.clone());
        }
        if let Some(alias) = &payload.from_alias {
            let from_json = json!({"identifier": alias}).to_string();
            form = form.text("from", from_json);
        }
        let resp = self
            .http
            .post(self.endpoint("/api/v1/emails"))
            .multipart(form)
            .send()
            .await
            .map_err(|e| classify_transport_error(e, HttpOpKind::Write))?;
        parse_json_response(resp, HttpOpKind::Write).await
    }

    pub async fn list_sent_emails(
        &self,
        provider_account_id: &str,
        limit: u32,
    ) -> Result<Vec<RemoteEmailItem>, ProviderCallError> {
        if self.is_v2() {
            return self.v2_list_sent_emails(provider_account_id, limit).await;
        }
        let resp = self
            .http
            .get(self.endpoint("/api/v1/emails"))
            .query(&[
                ("account_id", provider_account_id),
                ("folder", "SENT"),
                ("include_headers", "true"),
                ("limit", &limit.clamp(1, 100).to_string()),
            ])
            .send()
            .await
            .map_err(|e| classify_transport_error(e, HttpOpKind::Read))?;
        let list: RemoteEmailList = parse_json_response(resp, HttpOpKind::Read).await?;
        Ok(list.items)
    }

    pub async fn resolve_linkedin_user(
        &self,
        provider_account_id: &str,
        identifier: &str,
    ) -> Result<RemoteUserProfile, ProviderCallError> {
        if self.is_v2() {
            return self
                .v2_resolve_linkedin_user(provider_account_id, identifier)
                .await;
        }
        let encoded = encode_path_segment(identifier);
        let resp = self
            .http
            .get(self.endpoint(&format!("/api/v1/users/{encoded}")))
            .query(&[("account_id", provider_account_id)])
            .send()
            .await
            .map_err(|e| classify_transport_error(e, HttpOpKind::Read))?;
        parse_json_response(resp, HttpOpKind::Read).await
    }

    pub async fn start_chat(
        &self,
        payload: &StartChatPayload,
    ) -> Result<ChatStartedResponse, ProviderCallError> {
        if self.is_v2() {
            return self.v2_start_chat(payload).await;
        }
        let mut form = multipart::Form::new()
            .text("account_id", payload.account_id.clone())
            .text("attendees_ids", payload.attendee_provider_id.clone())
            .text("text", payload.text.clone());
        if let Some(subject) = &payload.subject {
            form = form.text("subject", subject.clone());
        }
        if payload.inmail {
            form = form.text("linkedin[inmail]", "true".to_owned());
        }
        if let Some(api) = &payload.linkedin_api {
            form = form.text("linkedin[api]", api.clone());
        }
        let resp = self
            .http
            .post(self.endpoint("/api/v1/chats"))
            .multipart(form)
            .send()
            .await
            .map_err(|e| classify_transport_error(e, HttpOpKind::Write))?;
        parse_json_response(resp, HttpOpKind::Write).await
    }

    pub async fn send_chat_message(
        &self,
        chat_id: &str,
        provider_account_id: &str,
        text: &str,
    ) -> Result<MessageSentResponse, ProviderCallError> {
        if self.is_v2() {
            return self
                .v2_send_chat_message(chat_id, provider_account_id, text)
                .await;
        }
        let encoded = encode_path_segment(chat_id);
        let form = multipart::Form::new()
            .text("account_id", provider_account_id.to_owned())
            .text("text", text.to_owned());
        let resp = self
            .http
            .post(self.endpoint(&format!("/api/v1/chats/{encoded}/messages")))
            .multipart(form)
            .send()
            .await
            .map_err(|e| classify_transport_error(e, HttpOpKind::Write))?;
        parse_json_response(resp, HttpOpKind::Write).await
    }

    pub async fn list_chats(
        &self,
        provider_account_id: &str,
        limit: u32,
    ) -> Result<Vec<RemoteChatItem>, ProviderCallError> {
        if self.is_v2() {
            return self.v2_list_chats(provider_account_id, limit).await;
        }
        let resp = self
            .http
            .get(self.endpoint("/api/v1/chats"))
            .query(&[
                ("account_id", provider_account_id),
                ("limit", &limit.clamp(1, 100).to_string()),
            ])
            .send()
            .await
            .map_err(|e| classify_transport_error(e, HttpOpKind::Read))?;
        let list: RemoteChatList = parse_json_response(resp, HttpOpKind::Read).await?;
        Ok(list.items)
    }

    pub async fn linkedin_inmail_credits(
        &self,
        provider_account_id: &str,
    ) -> Result<LinkedinInmailCredits, ProviderCallError> {
        if self.is_v2() {
            return self.v2_linkedin_inmail_credits(provider_account_id).await;
        }
        Err(ProviderCallError::Permanent {
            http_status: 501,
            code: "api/not_implemented".into(),
            detail: "LinkedIn InMail credit lookup requires Unipile API v2".into(),
            req_id: None,
        })
    }

    pub async fn get_chat(
        &self,
        provider_account_id: &str,
        chat_id: &str,
    ) -> Result<RemoteChatDetail, ProviderCallError> {
        if self.is_v2() {
            return self.v2_get_chat(provider_account_id, chat_id).await;
        }
        Err(ProviderCallError::Permanent {
            http_status: 501,
            code: "api/not_implemented".into(),
            detail: "Single-chat peer lookup requires Unipile API v2".into(),
            req_id: None,
        })
    }

    pub async fn list_chat_messages(
        &self,
        chat_id: &str,
        limit: u32,
    ) -> Result<Vec<RemoteChatMessage>, ProviderCallError> {
        if self.is_v2() {
            return self.v2_list_chat_messages(chat_id, limit).await;
        }
        let encoded = encode_path_segment(chat_id);
        let resp = self
            .http
            .get(self.endpoint(&format!("/api/v1/chats/{encoded}/messages")))
            .query(&[("limit", &limit.clamp(1, 100).to_string())])
            .send()
            .await
            .map_err(|e| classify_transport_error(e, HttpOpKind::Read))?;
        let list: RemoteChatMessageList = parse_json_response(resp, HttpOpKind::Read).await?;
        Ok(list.items)
    }

    pub async fn list_chat_messages_for_account(
        &self,
        provider_account_id: &str,
        chat_id: &str,
        limit: u32,
    ) -> Result<Vec<RemoteChatMessage>, ProviderCallError> {
        if self.is_v2() {
            return self
                .v2_list_chat_messages_for_account(provider_account_id, chat_id, limit)
                .await;
        }
        self.list_chat_messages(chat_id, limit).await
    }
}

pub(crate) fn encode_path_segment(raw: &str) -> String {
    url::form_urlencoded::byte_serialize(raw.as_bytes()).collect()
}

pub(crate) fn truncate_detail(raw: &str) -> String {
    let cleaned = raw.trim().replace(['\r', '\n'], " ");
    if cleaned.len() <= MAX_ERROR_DETAIL_BYTES {
        cleaned
    } else {
        let mut end = MAX_ERROR_DETAIL_BYTES;
        while !cleaned.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &cleaned[..end])
    }
}

pub(crate) fn classify_transport_error(err: reqwest::Error, op: HttpOpKind) -> ProviderCallError {
    let detail = truncate_detail(&err.to_string());
    if err.is_connect() {
        return ProviderCallError::Transient {
            http_status: None,
            code: "transport/connect_failed".into(),
            detail,
            req_id: None,
            retry_after_at: None,
        };
    }
    if err.is_timeout() {
        return match op {
            HttpOpKind::Write => ProviderCallError::Uncertain {
                http_status: None,
                code: "transport/timeout_after_send".into(),
                detail,
                req_id: None,
            },
            HttpOpKind::Read => ProviderCallError::Transient {
                http_status: None,
                code: "transport/read_timeout".into(),
                detail,
                req_id: None,
                retry_after_at: None,
            },
        };
    }
    match op {
        HttpOpKind::Write => ProviderCallError::Uncertain {
            http_status: None,
            code: "transport/ambiguous_io_error".into(),
            detail,
            req_id: None,
        },
        HttpOpKind::Read => ProviderCallError::Transient {
            http_status: None,
            code: "transport/read_io_error".into(),
            detail,
            req_id: None,
            retry_after_at: None,
        },
    }
}

pub(crate) async fn parse_json_response<T: for<'de> Deserialize<'de>>(
    resp: reqwest::Response,
    op: HttpOpKind,
) -> Result<T, ProviderCallError> {
    let status = resp.status();
    if status.is_redirection() {
        return Err(ProviderCallError::Permanent {
            http_status: status.as_u16(),
            code: "http/unexpected_redirect".into(),
            detail: "Unipile client refuses redirects to protect API credentials".into(),
            req_id: None,
        });
    }
    if !status.is_success() {
        return Err(classify_http_error(resp, op).await);
    }
    let req_id = header_str(resp.headers(), "x-request-id");
    let body = resp
        .bytes()
        .await
        .map_err(|e| classify_transport_error(e, op))?;
    serde_json::from_slice::<T>(&body).map_err(|e| match op {
        HttpOpKind::Write => ProviderCallError::Uncertain {
            http_status: Some(status.as_u16()),
            code: "provider/malformed_success_response".into(),
            detail: truncate_detail(&format!("2xx response could not be parsed: {e}")),
            req_id,
        },
        HttpOpKind::Read => ProviderCallError::Transient {
            http_status: Some(status.as_u16()),
            code: "provider/malformed_read_response".into(),
            detail: truncate_detail(&format!("Read response could not be parsed: {e}")),
            req_id,
            retry_after_at: None,
        },
    })
}

pub(crate) async fn classify_http_error(
    resp: reqwest::Response,
    op: HttpOpKind,
) -> ProviderCallError {
    let now = Utc::now();
    let status = resp.status();
    let code_num = status.as_u16();
    let rate_limit = parse_rate_limit_headers(resp.headers(), now);
    let header_req_id = header_str(resp.headers(), "x-request-id");
    let raw_body = resp.text().await.unwrap_or_default();
    let parsed = serde_json::from_str::<Rfc7807Error>(&raw_body).ok();
    let err_type = parsed
        .as_ref()
        .and_then(|e| e.error_type.clone())
        .unwrap_or_else(|| format!("http/{code_num}"));
    let req_id = parsed
        .as_ref()
        .and_then(|e| e.req_id.clone())
        .or(header_req_id);
    let detail = truncate_detail(
        parsed
            .as_ref()
            .and_then(|e| {
                e.detail
                    .as_deref()
                    .or(e.message.as_deref())
                    .or(e.title.as_deref())
            })
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                if raw_body.trim().is_empty() {
                    status.canonical_reason().unwrap_or("HTTP error")
                } else {
                    raw_body.as_str()
                }
            }),
    );
    let lowered = err_type.to_ascii_lowercase();

    if status == StatusCode::TOO_MANY_REQUESTS
        || lowered.contains("too_many_requests")
        || lowered.contains("rate_limit")
    {
        let retry_after_at = rate_limit
            .retry_after_at
            .or(rate_limit.reset_at)
            .unwrap_or_else(|| now + ChronoDuration::seconds(DEFAULT_THROTTLE_BACKOFF_SECS));
        return ProviderCallError::Throttled {
            retry_after_at,
            http_status: code_num,
            code: err_type,
            detail,
            req_id,
            rate_limit,
        };
    }

    if lowered.contains("disconnected_account")
        || lowered.contains("account_disconnected")
        || lowered.contains("invalid_credentials")
        || lowered.contains("expired_credentials")
        || lowered.contains("checkpoint_required")
        || lowered.contains("invalid_authorization")
        || lowered.contains("unknown_authentication_context")
    {
        return ProviderCallError::Disconnected {
            account_status: AccountStatus::CredentialsRequired,
            http_status: code_num,
            code: err_type,
            detail,
            req_id,
        };
    }

    if lowered.contains("account_restricted")
        || lowered.contains("account_locked")
        || lowered.contains("account_suspended")
        || lowered.contains("inactive_subscription")
    {
        return ProviderCallError::Disconnected {
            account_status: AccountStatus::Restricted,
            http_status: code_num,
            code: err_type,
            detail,
            req_id,
        };
    }

    if status == StatusCode::UNAUTHORIZED {
        if lowered.contains("api_key")
            || lowered.contains("missing_credentials")
            || lowered.contains("invalid_token")
            || lowered.contains("missing_authorization")
            || lowered.contains("expired_authorization")
            || lowered.contains("proxy_auth_error")
            || lowered.contains("invalid_auth_format")
            || lowered.starts_with("api/")
        {
            return ProviderCallError::Permanent {
                http_status: code_num,
                code: err_type,
                detail,
                req_id,
            };
        }
        return ProviderCallError::Disconnected {
            account_status: AccountStatus::CredentialsRequired,
            http_status: code_num,
            code: err_type,
            detail,
            req_id,
        };
    }

    if status == StatusCode::SERVICE_UNAVAILABLE
        && (lowered.starts_with("api/") || lowered.contains("service_unavailable"))
    {
        return ProviderCallError::Transient {
            http_status: Some(code_num),
            code: err_type,
            detail,
            req_id,
            retry_after_at: rate_limit.retry_after_at.or(rate_limit.reset_at),
        };
    }

    if status.is_server_error() {
        return match op {
            HttpOpKind::Write => ProviderCallError::Uncertain {
                http_status: Some(code_num),
                code: err_type,
                detail,
                req_id,
            },
            HttpOpKind::Read => ProviderCallError::Transient {
                http_status: Some(code_num),
                code: err_type,
                detail,
                req_id,
                retry_after_at: rate_limit.retry_after_at.or(rate_limit.reset_at),
            },
        };
    }

    ProviderCallError::Permanent {
        http_status: code_num,
        code: err_type,
        detail,
        req_id,
    }
}

fn header_str(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub fn parse_rate_limit_headers(headers: &HeaderMap, now: DateTime<Utc>) -> RateLimitInfo {
    let retry_after_at = headers
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|raw| parse_retry_after(raw, now));
    let limit = header_str(headers, "x-ratelimit-limit").and_then(|v| v.parse().ok());
    let remaining = header_str(headers, "x-ratelimit-remaining").and_then(|v| v.parse().ok());
    let reset_at = header_str(headers, "x-ratelimit-reset").and_then(|raw| {
        let secs: i64 = raw.parse().ok()?;
        if secs > 1_000_000_000 {
            let max_dt = now + ChronoDuration::seconds(MAX_RETRY_AFTER_SECS);
            DateTime::from_timestamp(secs, 0)
                .map(|dt| dt.clamp(now + ChronoDuration::seconds(1), max_dt))
        } else {
            let clamped = secs.clamp(1, MAX_RETRY_AFTER_SECS);
            Some(now + ChronoDuration::seconds(clamped))
        }
    });
    RateLimitInfo {
        retry_after_at,
        limit,
        remaining,
        reset_at,
    }
}

fn parse_retry_after(raw: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    if let Ok(secs) = trimmed.parse::<i64>() {
        let clamped = secs.clamp(1, MAX_RETRY_AFTER_SECS);
        return Some(now + ChronoDuration::seconds(clamped));
    }
    let dt = DateTime::parse_from_rfc2822(trimmed)
        .ok()?
        .with_timezone(&Utc);
    let max_dt = now + ChronoDuration::seconds(MAX_RETRY_AFTER_SECS);
    Some(dt.clamp(now + ChronoDuration::seconds(1), max_dt))
}

/// Verify Unipile's `unipile-signature: t=<unix_secs>,v0=<hex>` header against the exact raw
/// request body using constant-time HMAC-SHA256 verification and replay-window enforcement.
#[allow(dead_code)]
pub fn verify_unipile_signature(
    secret: &str,
    signature_header: &str,
    raw_body: &[u8],
    now: DateTime<Utc>,
    max_skew_secs: i64,
) -> Result<i64> {
    ensure!(!secret.is_empty(), "Webhook secret is required");
    ensure!(max_skew_secs >= 0, "max_skew_secs must be non-negative");
    let mut timestamp_str: Option<&str> = None;
    let mut sig_hex: Option<&str> = None;
    for part in signature_header.split(',') {
        let part = part.trim();
        if let Some(t) = part.strip_prefix("t=") {
            ensure!(timestamp_str.is_none(), "Duplicate timestamp in signature");
            timestamp_str = Some(t);
        } else if let Some(v0) = part.strip_prefix("v0=") {
            ensure!(sig_hex.is_none(), "Duplicate v0 digest in signature");
            sig_hex = Some(v0);
        }
    }
    let t_str = timestamp_str.ok_or_else(|| anyhow!("Missing t= in unipile-signature"))?;
    let v0_hex = sig_hex.ok_or_else(|| anyhow!("Missing v0= in unipile-signature"))?;
    let timestamp: i64 = t_str
        .parse()
        .map_err(|_| anyhow!("Invalid timestamp in unipile-signature"))?;
    ensure!(
        (now.timestamp() - timestamp).abs() <= max_skew_secs,
        "Webhook signature timestamp is outside the allowed replay window"
    );
    let provided = hex::decode(v0_hex).map_err(|_| anyhow!("Invalid hex digest in signature"))?;
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).map_err(|_| anyhow!("Invalid HMAC key"))?;
    mac.update(t_str.as_bytes());
    mac.update(b".");
    mac.update(raw_body);
    mac.verify_slice(&provided)
        .map_err(|_| anyhow!("Webhook signature verification failed"))?;
    Ok(timestamp)
}

/// Constant-time verification of a custom Unipile webhook auth header (e.g. `Unipile-Auth`).
#[allow(dead_code)]
pub fn verify_custom_auth_header(expected_secret: &str, provided: &str) -> Result<()> {
    ensure!(!expected_secret.is_empty(), "Expected auth secret is empty");
    let mut mac_expected = HmacSha256::new_from_slice(b"comet-unipile-custom-auth")
        .map_err(|_| anyhow!("HMAC init failed"))?;
    mac_expected.update(expected_secret.as_bytes());
    let expected_tag = mac_expected.finalize().into_bytes();

    let mut mac_provided = HmacSha256::new_from_slice(b"comet-unipile-custom-auth")
        .map_err(|_| anyhow!("HMAC init failed"))?;
    mac_provided.update(provided.as_bytes());
    mac_provided
        .verify_slice(&expected_tag)
        .map_err(|_| anyhow!("Webhook authentication header mismatch"))
}
