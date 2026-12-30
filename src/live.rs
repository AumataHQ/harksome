//! Separate restricted owner test routes and production campaign sender grants.
//!
//! Both modes require the V2 and live delivery switches. Restricted tests require:
//! - `COMET_UNIPILE_V2=1`
//! - `COMET_UNIPILE_LIVE_DELIVERY=enabled`
//! - `COMET_UNIPILE_TEST_ROUTES` is a valid, non-empty JSON array of exact
//!   `{workspace_id, sender_id, channel, recipient}` objects with no wildcards,
//!   no unknown fields, and no provider secrets.
//!
//! Any malformed, empty, or partial configuration fails closed.

use anyhow::{Result, anyhow, bail, ensure};
use serde::Deserialize;
use std::collections::BTreeSet;
use std::env;
use url::Url;
use uuid::Uuid;

/// Opt-in flag enabling Unipile V2 API behavior.
pub const V2_ENV: &str = "COMET_UNIPILE_V2";
/// Opt-in flag enabling tenant self-service Unipile V2 mailbox onboarding (`"enabled"` only).
/// Never enables live outbound delivery by itself.
pub const SELF_SERVICE_MAILBOXES_ENV: &str = "COMET_UNIPILE_SELF_SERVICE_MAILBOXES";
/// Server-side opt-in flag required alongside `COMET_UNIPILE_V2=1` and `COMET_UNIPILE_TEST_ROUTES`.
pub const LIVE_DELIVERY_ENV: &str = "COMET_UNIPILE_LIVE_DELIVERY";
/// Explicit JSON array of exact authorized live routes.
pub const TEST_ROUTES_ENV: &str = "COMET_UNIPILE_TEST_ROUTES";
/// Official Unipile V2 production base origin.
pub const PRODUCTION_V2_DSN: &str = "https://api.unipile.com";

const MAX_TEST_ROUTES_BYTES: usize = 262_144;
const MAX_TEST_ROUTES_COUNT: usize = 256;

/// One exact authorized live-delivery route.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct LiveRoute {
    pub workspace_id: Uuid,
    pub sender_id: Uuid,
    pub channel: String,
    pub recipient: String,
}

/// Parsed fail-closed runtime policy for Unipile V2 and authorized live routes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LivePolicy {
    v2: bool,
    live_delivery_enabled: bool,
    self_service_mailboxes: bool,
    routes: BTreeSet<LiveRoute>,
    production: BTreeSet<(Uuid, Uuid, String)>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLiveRoute {
    workspace_id: String,
    sender_id: String,
    channel: String,
    recipient: String,
}

impl LivePolicy {
    /// Read and validate the live policy from process environment variables.
    /// Fails closed if live delivery is requested with missing or malformed routes.
    #[allow(dead_code)]
    pub fn from_env() -> Result<Self> {
        let v2_raw = env::var(V2_ENV).ok();
        let live_raw = env::var(LIVE_DELIVERY_ENV).ok();
        let routes_raw = env::var(TEST_ROUTES_ENV).ok();
        let self_service = parse_self_service_mailboxes_flag(
            env::var(SELF_SERVICE_MAILBOXES_ENV).ok().as_deref(),
        )?;
        parse_runtime_full(
            v2_raw.as_deref(),
            live_raw.as_deref(),
            routes_raw.as_deref(),
            prospects_enabled(),
            env::var("COMET_PROSPECT_SENDERS").ok().as_deref(),
            linkedin_authorized(),
            self_service,
        )
    }

    /// Deterministic parser accepting explicit env values (no process-env mutation needed).
    pub fn parse(
        v2_raw: Option<&str>,
        live_raw: Option<&str>,
        routes_raw: Option<&str>,
    ) -> Result<Self> {
        let v2 = v2_raw == Some("1");
        let live_flag = live_raw == Some("enabled");
        if !v2 || !live_flag {
            return Ok(Self {
                v2,
                live_delivery_enabled: false,
                ..Self::default()
            });
        }
        let raw_routes = routes_raw.filter(|s| !s.trim().is_empty()).ok_or_else(|| {
            anyhow!("{TEST_ROUTES_ENV} must be configured when live delivery is enabled")
        })?;
        let routes = Self::parse_routes_json(raw_routes)?;
        Ok(Self {
            v2: true,
            live_delivery_enabled: !routes.is_empty(),
            routes,
            ..Self::default()
        })
    }

    /// Parse and strictly validate a `COMET_UNIPILE_TEST_ROUTES` JSON array.
    /// Rejects non-arrays, empty arrays, unknown fields (including provider secrets),
    /// non-UUID IDs, unsupported channels, wildcards, and malformed recipients.
    pub fn parse_routes_json(raw: &str) -> Result<BTreeSet<LiveRoute>> {
        ensure!(
            !raw.trim().is_empty() && raw.len() <= MAX_TEST_ROUTES_BYTES,
            "{TEST_ROUTES_ENV} must be a non-empty JSON array within size limits"
        );
        let items: Vec<RawLiveRoute> = serde_json::from_str(raw.trim()).map_err(|_| {
            anyhow!(
                "{TEST_ROUTES_ENV} must be a JSON array of exact {{workspace_id, sender_id, channel, recipient}} objects without extra fields or secrets"
            )
        })?;
        ensure!(
            !items.is_empty() && items.len() <= MAX_TEST_ROUTES_COUNT,
            "{TEST_ROUTES_ENV} must contain between 1 and {MAX_TEST_ROUTES_COUNT} exact routes"
        );
        let mut routes = BTreeSet::new();
        for item in items {
            let workspace_id = parse_exact_uuid("workspace_id", &item.workspace_id)?;
            let sender_id = parse_exact_uuid("sender_id", &item.sender_id)?;
            let channel = parse_exact_channel(&item.channel)?;
            let recipient = normalize_route_recipient(channel, &item.recipient)?;
            routes.insert(LiveRoute {
                workspace_id,
                sender_id,
                channel: channel.to_owned(),
                recipient,
            });
        }
        Ok(routes)
    }

    pub fn is_v2(&self) -> bool {
        self.v2
    }

    pub fn is_self_service_mailboxes(&self) -> bool {
        self.v2 && self.self_service_mailboxes
    }

    #[cfg(test)]
    pub fn with_self_service_mailboxes(mut self, enabled: bool) -> Self {
        self.self_service_mailboxes = enabled;
        self
    }

    pub fn is_enabled(&self) -> bool {
        self.v2
            && self.live_delivery_enabled
            && (!self.routes.is_empty() || !self.production.is_empty())
    }

    pub fn allowed(&self, w: Uuid, sender: Uuid, channel: &str, recipient: &str) -> bool {
        self.test_correspondent(w, sender, channel, recipient)
            || (self.is_enabled()
                && self.production.contains(&(w, sender, channel.to_owned()))
                && normalize_route_recipient(channel, recipient).is_ok())
    }

    // A production sender is not permission to store the whole inbox. Historical
    // recipients are matched to the delivery ledger in inbound::process_event.
    fn test_correspondent(&self, w: Uuid, sender: Uuid, channel: &str, recipient: &str) -> bool {
        if !self.is_enabled() {
            return false;
        }
        let Ok(ch) = parse_exact_channel(channel) else {
            return false;
        };
        let Ok(norm_recipient) = normalize_route_recipient(ch, recipient) else {
            return false;
        };
        self.routes.contains(&LiveRoute {
            workspace_id: w,
            sender_id: sender,
            channel: ch.to_owned(),
            recipient: norm_recipient,
        })
    }

    pub fn sender_allowed(&self, w: Uuid, sender: Uuid) -> bool {
        self.is_enabled()
            && (self
                .production
                .iter()
                .any(|(ws, id, _)| (*ws, *id) == (w, sender))
                || self
                    .routes
                    .iter()
                    .any(|r| r.workspace_id == w && r.sender_id == sender))
    }

    pub fn sender_channel_allowed(&self, w: Uuid, sender: Uuid, channel: &str) -> bool {
        if !self.is_enabled() {
            return false;
        }
        let Ok(ch) = parse_exact_channel(channel) else {
            return false;
        };
        self.production.contains(&(w, sender, ch.to_owned()))
            || self
                .routes
                .iter()
                .any(|r| r.workspace_id == w && r.sender_id == sender && r.channel == ch)
    }

    pub fn workspace_allowed(&self, w: Uuid) -> bool {
        self.is_enabled()
            && (self.production.iter().any(|(ws, _, _)| *ws == w)
                || self.routes.iter().any(|r| r.workspace_id == w))
    }
}

fn parse_exact_uuid(label: &str, raw: &str) -> Result<Uuid> {
    ensure!(
        !raw.is_empty() && raw == raw.trim() && raw.len() == 36,
        "{label} must be an exact UUID"
    );
    Uuid::parse_str(raw).map_err(|_| anyhow!("{label} must be an exact UUID"))
}

fn parse_exact_channel(raw: &str) -> Result<&'static str> {
    match raw {
        "email" => Ok("email"),
        "linkedin" => Ok("linkedin"),
        _ => bail!("channel must be exact 'email' or 'linkedin'"),
    }
}

fn reject_wildcards_or_secrets(raw: &str) -> Result<()> {
    ensure!(
        !raw.is_empty()
            && raw.len() <= 320
            && raw == raw.trim()
            && !raw.chars().any(char::is_whitespace)
            && !raw.bytes().any(|b| b < 0x20 || b == 0x7f),
        "recipient must be a non-empty exact identifier without whitespace or control characters"
    );
    ensure!(
        !raw.chars().any(|c| matches!(
            c,
            '*' | '?'
                | '%'
                | ','
                | ';'
                | '['
                | ']'
                | '{'
                | '}'
                | '<'
                | '>'
                | '"'
                | '\''
                | '\\'
                | '|'
                | '^'
                | '$'
                | '~'
                | '`'
        )),
        "recipient must not contain wildcards or metacharacters"
    );
    let lower = raw.to_ascii_lowercase();
    ensure!(
        !matches!(
            lower.as_str(),
            "any" | "all" | "default" | "everyone" | "anyone" | "none" | "null"
        ),
        "recipient must be an exact target, not a wildcard keyword"
    );
    let secret_prefixes = [
        "env:", "unipile_", "sk_live_", "sk_test_", "sk-", "pk_live_", "pk_test_", "ghp_", "gho_",
        "xoxb-", "xoxp-",
    ];
    ensure!(
        !secret_prefixes.iter().any(|p| lower.starts_with(p)) && !raw.starts_with("eyJ"),
        "recipient must not contain provider secrets or credential references"
    );
    let secret_markers = [
        "li_at=",
        "jsessionid=",
        "api_key=",
        "apikey=",
        "x-api-key",
        "webhook_secret",
        "password=",
        "secret=",
        "token=",
    ];
    ensure!(
        !secret_markers.iter().any(|m| lower.contains(m)),
        "recipient must not contain provider secrets or session cookies"
    );
    Ok(())
}

fn normalize_route_recipient(channel: &str, raw: &str) -> Result<String> {
    reject_wildcards_or_secrets(raw)?;
    match channel {
        "email" => {
            ensure!(
                !raw.contains("://")
                    && !raw.contains('/')
                    && !raw.contains(':')
                    && !raw.contains('='),
                "email recipient must be a single exact email address"
            );
            let mut parts = raw.split('@');
            let (Some(local), Some(domain), None) = (parts.next(), parts.next(), parts.next())
            else {
                bail!("email recipient must be a single exact email address");
            };
            ensure!(
                !local.is_empty()
                    && !local.starts_with('.')
                    && !local.ends_with('.')
                    && !local.contains("..")
                    && local.bytes().all(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-')
                    }),
                "email recipient local part is invalid"
            );
            ensure!(
                domain.contains('.')
                    && !domain.starts_with('.')
                    && !domain.ends_with('.')
                    && !domain.contains("..")
                    && domain.split('.').all(|label| {
                        !label.is_empty()
                            && label.len() <= 63
                            && label
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                            && !label.starts_with('-')
                            && !label.ends_with('-')
                    }),
                "email recipient domain is invalid"
            );
            Ok(raw.to_ascii_lowercase())
        }
        "linkedin" => {
            if raw.contains("://") {
                let url =
                    Url::parse(raw).map_err(|_| anyhow!("linkedin recipient URL is malformed"))?;
                ensure!(
                    url.scheme() == "https"
                        && url.username().is_empty()
                        && url.password().is_none()
                        && url.port().is_none()
                        && url.query().is_none()
                        && url.fragment().is_none(),
                    "linkedin recipient URL must be a plain https:// URL without credentials, query, or fragment"
                );
                let host = url
                    .host_str()
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_default();
                ensure!(
                    host == "linkedin.com" || host == "www.linkedin.com",
                    "linkedin recipient URL host must be linkedin.com or www.linkedin.com"
                );
                let rest = url
                    .path()
                    .strip_prefix("/in/")
                    .ok_or_else(|| anyhow!("linkedin recipient URL path must start with /in/"))?;
                let slug = rest.strip_suffix('/').unwrap_or(rest);
                ensure!(
                    !slug.is_empty()
                        && !slug.contains('/')
                        && !slug.contains("..")
                        && !slug.starts_with('.')
                        && !slug.ends_with('.')
                        && slug.bytes().all(|b| {
                            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')
                        }),
                    "linkedin recipient profile slug is invalid"
                );
                Ok(raw.to_owned())
            } else {
                ensure!(
                    !raw.contains('@')
                        && !raw.contains('/')
                        && !raw.contains(':')
                        && !raw.contains('=')
                        && !raw.contains("..")
                        && !raw.starts_with('.')
                        && !raw.ends_with('.')
                        && raw.bytes().all(|b| {
                            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')
                        }),
                    "linkedin recipient must be an exact profile slug, provider id, or https://www.linkedin.com/in/<slug> URL"
                );
                Ok(raw.to_owned())
            }
        }
        _ => bail!("channel must be exact 'email' or 'linkedin'"),
    }
}

#[cfg(test)]
tokio::task_local! {
    static TEST_POLICY_OVERRIDE: Option<LivePolicy>;
}

/// Scope a deterministic `LivePolicy` to the current async task during tests without mutating
/// process-wide environment variables.
#[cfg(test)]
pub(crate) async fn with_test_policy<F, T>(policy: LivePolicy, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    TEST_POLICY_OVERRIDE.scope(Some(policy), fut).await
}

fn current_policy() -> LivePolicy {
    #[cfg(test)]
    if let Ok(Some(policy)) = TEST_POLICY_OVERRIDE.try_with(Clone::clone) {
        return policy;
    }
    let v2_raw = env::var(V2_ENV).ok();
    let live_raw = env::var(LIVE_DELIVERY_ENV).ok();
    let self_service = env::var(SELF_SERVICE_MAILBOXES_ENV).as_deref() == Ok("enabled");
    let fail_closed = LivePolicy {
        v2: v2_raw.as_deref() == Some("1"),
        ..Default::default()
    };
    parse_runtime_full(
        v2_raw.as_deref(),
        live_raw.as_deref(),
        env::var(TEST_ROUTES_ENV).ok().as_deref(),
        prospects_enabled(),
        env::var("COMET_PROSPECT_SENDERS").ok().as_deref(),
        linkedin_authorized(),
        self_service,
    )
    .unwrap_or(fail_closed)
}

pub(crate) fn parse_self_service_mailboxes_flag(raw: Option<&str>) -> Result<bool> {
    match raw {
        None => Ok(false),
        Some(v) => match v.trim() {
            "" | "0" | "false" | "disabled" => Ok(false),
            "enabled" => Ok(true),
            _ => bail!("{SELF_SERVICE_MAILBOXES_ENV} must be 'enabled' or 'disabled' (or unset)"),
        },
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProductionSender {
    workspace_id: String,
    sender_id: String,
    channel: String,
}

#[cfg(test)]
fn parse_runtime(
    v2: Option<&str>,
    live: Option<&str>,
    tests: Option<&str>,
    prospects: bool,
    senders: Option<&str>,
    linkedin: bool,
) -> Result<LivePolicy> {
    parse_runtime_full(v2, live, tests, prospects, senders, linkedin, false)
}

fn parse_runtime_full(
    v2: Option<&str>,
    live: Option<&str>,
    tests: Option<&str>,
    prospects: bool,
    senders: Option<&str>,
    linkedin: bool,
    self_service: bool,
) -> Result<LivePolicy> {
    if v2 != Some("1") || live != Some("enabled") {
        let mut policy = LivePolicy::parse(v2, live, tests)?;
        policy.self_service_mailboxes = policy.v2 && self_service;
        return Ok(policy);
    }
    let mut policy = LivePolicy {
        v2: true,
        live_delivery_enabled: true,
        self_service_mailboxes: self_service,
        ..Default::default()
    };
    if let Some(raw) = tests {
        policy.routes = LivePolicy::parse_routes_json(raw)?;
        policy
            .routes
            .retain(|r| r.channel != "linkedin" || linkedin);
    }
    if prospects && let Some(raw) = senders {
        ensure!(raw.len() <= MAX_TEST_ROUTES_BYTES, "Sender list too large");
        let rows: Vec<ProductionSender> =
            serde_json::from_str(raw).map_err(|_| anyhow!("Invalid prospect sender list"))?;
        ensure!(
            !rows.is_empty() && rows.len() <= MAX_TEST_ROUTES_COUNT,
            "Invalid sender count"
        );
        for row in rows {
            let channel = parse_exact_channel(&row.channel)?;
            let w = parse_exact_uuid("workspace_id", &row.workspace_id)?;
            let sender = parse_exact_uuid("sender_id", &row.sender_id)?;
            if channel == "email" || linkedin {
                policy.production.insert((w, sender, channel.to_owned()));
            }
        }
    }
    Ok(policy)
}

pub(crate) fn prospects_enabled() -> bool {
    env::var("COMET_PROSPECT_OUTREACH").as_deref() == Ok("enabled")
}
pub(crate) fn autonomy_enabled() -> bool {
    env::var("COMET_AUTONOMOUS_OUTREACH").as_deref() == Ok("enabled")
}
pub(crate) fn linkedin_authorized() -> bool {
    env::var("COMET_LINKEDIN_AUTHORIZED").as_deref() == Ok("enabled")
}
pub(crate) fn production_workspace(w: Uuid) -> bool {
    current_policy()
        .production
        .iter()
        .any(|(ws, _, _)| *ws == w)
}
pub(crate) fn test_correspondent(w: Uuid, sender: Uuid, channel: &str, recipient: &str) -> bool {
    current_policy().test_correspondent(w, sender, channel, recipient)
}

/// Returns `true` only when `COMET_UNIPILE_V2=1` is explicitly enabled.
pub fn v2() -> bool {
    current_policy().is_v2()
}

/// Returns `true` only when `COMET_UNIPILE_V2=1` and
/// `COMET_UNIPILE_SELF_SERVICE_MAILBOXES=enabled` are both explicitly set.
/// Never enables live outbound delivery by itself.
pub fn self_service_mailboxes() -> bool {
    current_policy().is_self_service_mailboxes()
}

/// Returns `true` only when `COMET_UNIPILE_V2=1`, `COMET_UNIPILE_LIVE_DELIVERY=enabled`,
/// and at least one valid test route or approved production sender exists.
pub fn enabled() -> bool {
    current_policy().is_enabled()
}

/// Returns `true` only when runtime live policy is enabled and the exact
/// `(workspace_id, sender_id, channel, recipient)` route is explicitly authorized.
pub fn allowed(w: Uuid, sender: Uuid, channel: &str, recipient: &str) -> bool {
    current_policy().allowed(w, sender, channel, recipient)
}

/// Returns `true` only when runtime live policy is enabled and `(workspace_id, sender_id)`
/// has at least one exact authorized route.
pub fn sender_allowed(w: Uuid, sender: Uuid) -> bool {
    current_policy().sender_allowed(w, sender)
}

/// Returns `true` only when runtime live policy is enabled and `(workspace_id, sender_id, channel)`
/// has at least one exact authorized route.
#[allow(dead_code)]
pub fn sender_channel_allowed(w: Uuid, sender: Uuid, channel: &str) -> bool {
    current_policy().sender_channel_allowed(w, sender, channel)
}

/// Returns `true` only when runtime live policy is enabled and `workspace_id` has at least one
/// exact authorized route.
#[allow(dead_code)]
pub fn workspace_allowed(w: Uuid) -> bool {
    current_policy().workspace_allowed(w)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn default_policy_is_disabled_and_v2_opt_in_is_exact() {
        let off = LivePolicy::parse(None, None, None).unwrap();
        assert!(!off.is_v2());
        assert!(!off.is_enabled());

        for bad_v2 in ["0", "true", "yes", "2", " 1", "1 ", ""] {
            let p = LivePolicy::parse(Some(bad_v2), Some("enabled"), None).unwrap();
            assert!(!p.is_v2(), "bad_v2={bad_v2:?}");
            assert!(!p.is_enabled(), "bad_v2={bad_v2:?}");
        }

        // COMET_UNIPILE_V2=1 alone enables V2 connect/read without enabling live delivery.
        let v2_only = LivePolicy::parse(Some("1"), None, None).unwrap();
        assert!(v2_only.is_v2());
        assert!(!v2_only.is_enabled());

        // COMET_UNIPILE_LIVE_DELIVERY=enabled without V2=1 stays disabled.
        let w = Uuid::new_v4();
        let s = Uuid::new_v4();
        let routes = json!([{
            "workspace_id": w,
            "sender_id": s,
            "channel": "email",
            "recipient": "owner@example.invalid"
        }])
        .to_string();
        let live_without_v2 = LivePolicy::parse(None, Some("enabled"), Some(&routes)).unwrap();
        assert!(!live_without_v2.is_v2());
        assert!(!live_without_v2.is_enabled());
        assert!(!live_without_v2.sender_allowed(w, s));
        assert!(!live_without_v2.allowed(w, s, "email", "owner@example.invalid"));

        // Non-exact live delivery values stay disabled.
        for bad_live in ["1", "true", "ENABLED", "enabled ", ""] {
            let p = LivePolicy::parse(Some("1"), Some(bad_live), Some(&routes)).unwrap();
            assert!(p.is_v2());
            assert!(!p.is_enabled(), "bad_live={bad_live:?}");
        }
    }

    #[test]
    fn valid_exact_routes_authorize_only_exact_combinations() {
        let w1 = Uuid::new_v4();
        let w2 = Uuid::new_v4();
        let s_mail = Uuid::new_v4();
        let s_li = Uuid::new_v4();
        let s_li_url = Uuid::new_v4();
        let routes = json!([
            {
                "workspace_id": w1,
                "sender_id": s_mail,
                "channel": "email",
                "recipient": "Owner.Test+1@Example.Invalid"
            },
            {
                "workspace_id": w1,
                "sender_id": s_li,
                "channel": "linkedin",
                "recipient": "ACoFictionalOwn01"
            },
            {
                "workspace_id": w1,
                "sender_id": s_li_url,
                "channel": "linkedin",
                "recipient": "https://www.linkedin.com/in/fictional-owner"
            }
        ])
        .to_string();

        let p = LivePolicy::parse(Some("1"), Some("enabled"), Some(&routes)).unwrap();
        assert!(p.is_v2());
        assert!(p.is_enabled());
        assert!(p.workspace_allowed(w1));
        assert!(!p.workspace_allowed(w2));

        assert!(p.sender_allowed(w1, s_mail));
        assert!(p.sender_channel_allowed(w1, s_mail, "email"));
        assert!(!p.sender_channel_allowed(w1, s_mail, "linkedin"));
        assert!(!p.sender_allowed(w2, s_mail));

        // Email matches case-insensitively on exact address only.
        assert!(p.allowed(w1, s_mail, "email", "owner.test+1@example.invalid"));
        assert!(p.allowed(w1, s_mail, "email", "OWNER.TEST+1@example.invalid"));
        assert!(!p.allowed(w1, s_mail, "email", "other@example.invalid"));
        assert!(!p.allowed(w2, s_mail, "email", "owner.test+1@example.invalid"));
        assert!(!p.allowed(w1, s_li, "email", "owner.test+1@example.invalid"));

        // LinkedIn matches exact provider id or exact profile URL only.
        assert!(p.allowed(w1, s_li, "linkedin", "ACoFictionalOwn01"));
        assert!(!p.allowed(w1, s_li, "linkedin", "acofictionalown01"));
        assert!(!p.allowed(w1, s_li, "linkedin", "ACoSomeoneElse99"));
        assert!(p.allowed(
            w1,
            s_li_url,
            "linkedin",
            "https://www.linkedin.com/in/fictional-owner"
        ));
        assert!(!p.allowed(w1, s_li_url, "linkedin", "fictional-owner"));
    }

    #[test]
    fn malformed_wildcards_and_provider_secrets_fail_closed() {
        let w = Uuid::new_v4();
        let s = Uuid::new_v4();

        // Missing or empty routes fail closed when V2 + live delivery are set.
        assert!(LivePolicy::parse(Some("1"), Some("enabled"), None).is_err());
        assert!(LivePolicy::parse(Some("1"), Some("enabled"), Some("")).is_err());
        assert!(LivePolicy::parse(Some("1"), Some("enabled"), Some("[]")).is_err());
        assert!(LivePolicy::parse(Some("1"), Some("enabled"), Some("{}")).is_err());

        let bad_cases = [
            // Wildcards in workspace_id, sender_id, channel, recipient.
            json!([{"workspace_id":"*","sender_id":s,"channel":"email","recipient":"a@example.invalid"}]),
            json!([{"workspace_id":w,"sender_id":"*","channel":"email","recipient":"a@example.invalid"}]),
            json!([{"workspace_id":w,"sender_id":s,"channel":"*","recipient":"a@example.invalid"}]),
            json!([{"workspace_id":w,"sender_id":s,"channel":"email","recipient":"*@example.invalid"}]),
            json!([{"workspace_id":w,"sender_id":s,"channel":"email","recipient":"a@*.invalid"}]),
            json!([{"workspace_id":w,"sender_id":s,"channel":"linkedin","recipient":"*"}]),
            json!([{"workspace_id":w,"sender_id":s,"channel":"linkedin","recipient":"all"}]),
            json!([{"workspace_id":w,"sender_id":s,"channel":"linkedin","recipient":"any"}]),
            json!([{"workspace_id":w,"sender_id":s,"channel":"linkedin","recipient":"user?"}]),
            json!([{"workspace_id":w,"sender_id":s,"channel":"linkedin","recipient":"user%"}]),
            // Unsupported channels.
            json!([{"workspace_id":w,"sender_id":s,"channel":"whatsapp","recipient":"+10000000000"}]),
            json!([{"workspace_id":w,"sender_id":s,"channel":"sms","recipient":"+10000000000"}]),
            json!([{"workspace_id":w,"sender_id":s,"channel":"EMAIL","recipient":"a@example.invalid"}]),
            // Provider secrets in unknown fields or recipient values.
            json!([{"workspace_id":w,"sender_id":s,"channel":"email","recipient":"a@example.invalid","api_key":"secret"}]),
            json!([{"workspace_id":w,"sender_id":s,"channel":"email","recipient":"a@example.invalid","webhook_secret":"secret"}]),
            json!([{"workspace_id":w,"sender_id":s,"channel":"email","recipient":"a@example.invalid","dsn":"https://api.unipile.com"}]),
            json!([{"workspace_id":w,"sender_id":s,"channel":"linkedin","recipient":"env:UNIPILE_OWN"}]),
            json!([{"workspace_id":w,"sender_id":s,"channel":"linkedin","recipient":"sk_live_fictional"}]),
            json!([{"workspace_id":w,"sender_id":s,"channel":"linkedin","recipient":"li_at=fictional_cookie"}]),
            json!([{"workspace_id":w,"sender_id":s,"channel":"linkedin","recipient":"eyJhbGciOiJIUzI1NiJ9.payload.sig"}]),
            json!([{"workspace_id":w,"sender_id":s,"channel":"linkedin","recipient":"https://user:pass@www.linkedin.com/in/foo"}]),
            // Non-LinkedIn URL or URL with query/fragment on linkedin channel.
            json!([{"workspace_id":w,"sender_id":s,"channel":"linkedin","recipient":"https://evil.example/in/foo"}]),
            json!([{"workspace_id":w,"sender_id":s,"channel":"linkedin","recipient":"https://www.linkedin.com/in/foo?trk=1"}]),
            json!([{"workspace_id":w,"sender_id":s,"channel":"linkedin","recipient":"http://www.linkedin.com/in/foo"}]),
            // Malformed email or whitespace.
            json!([{"workspace_id":w,"sender_id":s,"channel":"email","recipient":"not-an-email"}]),
            json!([{"workspace_id":w,"sender_id":s,"channel":"email","recipient":" a@example.invalid "}]),
            json!([{"workspace_id":w,"sender_id":s,"channel":"email","recipient":"a@example.invalid,b@example.invalid"}]),
            // One valid route + one malformed route must fail the ENTIRE policy closed.
            json!([
                {"workspace_id":w,"sender_id":s,"channel":"email","recipient":"a@example.invalid"},
                {"workspace_id":w,"sender_id":s,"channel":"email","recipient":"*@example.invalid"}
            ]),
        ];

        for case in bad_cases {
            let raw = case.to_string();
            assert!(
                LivePolicy::parse(Some("1"), Some("enabled"), Some(&raw)).is_err(),
                "expected rejection for {raw}"
            );
        }
    }

    #[tokio::test]
    async fn top_level_functions_respect_task_local_policy_and_default_off() {
        let w = Uuid::new_v4();
        let s = Uuid::new_v4();
        // Default environment has live disabled.
        assert!(!v2());
        assert!(!enabled());
        assert!(!sender_allowed(w, s));
        assert!(!allowed(w, s, "email", "owner@example.invalid"));

        let routes = json!([{
            "workspace_id": w,
            "sender_id": s,
            "channel": "email",
            "recipient": "owner@example.invalid"
        }])
        .to_string();
        let policy = LivePolicy::parse(Some("1"), Some("enabled"), Some(&routes)).unwrap();
        with_test_policy(policy, async {
            assert!(v2());
            assert!(enabled());
            assert!(sender_allowed(w, s));
            assert!(allowed(w, s, "email", "owner@example.invalid"));
            assert!(!allowed(w, s, "email", "other@example.invalid"));
            assert!(!sender_allowed(w, Uuid::new_v4()));
        })
        .await;
    }

    #[tokio::test]
    async fn self_service_mailboxes_defaults_off_requires_v2_and_never_enables_delivery() {
        let w = Uuid::new_v4();
        let s = Uuid::new_v4();
        assert!(!self_service_mailboxes());

        for off in [None, Some(""), Some("0"), Some("false"), Some("disabled")] {
            assert!(!parse_self_service_mailboxes_flag(off).unwrap());
        }
        assert!(parse_self_service_mailboxes_flag(Some("enabled")).unwrap());
        for bad in ["1", "true", "ENABLED", "yes", "on"] {
            assert!(
                parse_self_service_mailboxes_flag(Some(bad)).is_err(),
                "must reject {bad}"
            );
        }

        // Without COMET_UNIPILE_V2=1, self-service stays inactive and delivery stays disabled.
        let v1_pol = parse_runtime_full(None, None, None, false, None, false, true).unwrap();
        assert!(!v1_pol.is_v2());
        assert!(!v1_pol.is_self_service_mailboxes());
        assert!(!v1_pol.is_enabled());
        assert!(!v1_pol.allowed(w, s, "email", "owner@example.invalid"));

        // With COMET_UNIPILE_V2=1 and self-service enabled, onboarding is active while live
        // outbound delivery remains strictly off by default.
        let v2_pol = parse_runtime_full(Some("1"), None, None, false, None, false, true).unwrap();
        assert!(v2_pol.is_v2());
        assert!(v2_pol.is_self_service_mailboxes());
        assert!(!v2_pol.is_enabled());
        assert!(!v2_pol.sender_allowed(w, s));
        assert!(!v2_pol.workspace_allowed(w));
        assert!(!v2_pol.allowed(w, s, "email", "owner@example.invalid"));

        with_test_policy(v2_pol, async {
            assert!(v2());
            assert!(self_service_mailboxes());
            assert!(!enabled());
            assert!(!allowed(w, s, "email", "owner@example.invalid"));
        })
        .await;
    }
}

#[cfg(test)]
mod production_tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn production_requires_two_switches_and_scoped_senders_and_never_opens_inbox() {
        let (w, s) = (Uuid::new_v4(), Uuid::new_v4());
        let senders = json!([{"workspace_id":w,"sender_id":s,"channel":"email"}]).to_string();
        let tests=json!([{"workspace_id":w,"sender_id":s,"channel":"email","recipient":"owner@example.invalid"}]).to_string();
        for (v, l, p) in [
            (None, Some("enabled"), true),
            (Some("1"), None, true),
            (Some("1"), Some("enabled"), false),
        ] {
            let pol = parse_runtime(v, l, Some(&tests), p, Some(&senders), false).unwrap();
            assert!(!pol.allowed(w, s, "email", "person@example.invalid"));
            assert_eq!(pol.allowed(w, s, "email", "owner@example.invalid"), !p);
        }
        let pol = parse_runtime(
            Some("1"),
            Some("enabled"),
            None,
            true,
            Some(&senders),
            false,
        )
        .unwrap();
        assert!(pol.allowed(w, s, "email", "person@example.invalid"));
        assert!(
            pol.sender_allowed(w, s)
                && pol.sender_channel_allowed(w, s, "email")
                && pol.workspace_allowed(w)
        );
        assert!(!pol.test_correspondent(w, s, "email", "person@example.invalid"));
        assert!(!pol.allowed(Uuid::new_v4(), s, "email", "person@example.invalid"));
        assert!(!pol.allowed(w, Uuid::new_v4(), "email", "person@example.invalid"));
        assert!(!pol.allowed(
            w,
            s,
            "email",
            "person@example.invalid,other@example.invalid"
        ));
        assert!(!pol.allowed(w, s, "linkedin", "someone"));
        let li = senders.replace("email", "linkedin");
        assert!(
            !parse_runtime(Some("1"), Some("enabled"), None, true, Some(&li), false)
                .unwrap()
                .is_enabled()
        );
        assert!(
            parse_runtime(Some("1"), Some("enabled"), None, true, Some(&li), true)
                .unwrap()
                .allowed(w, s, "linkedin", "someone")
        );
        assert!(
            parse_runtime(
                Some("1"),
                Some("enabled"),
                Some(&tests),
                true,
                Some("[{}]"),
                true
            )
            .is_err()
        );
    }
}
