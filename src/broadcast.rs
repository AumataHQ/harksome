//! Real opt-in Resend email newsletter broadcast lifecycle.
//!
//! Kept strictly separate from simulated `editions`/`actions` newsletters while sharing
//! `contacts`, `subscriptions`, `events`, `system_actors`, and `dispatch_guards`.
//!
//! Safety posture (fail closed, default OFF):
//! - Scheduling (`newsletter_schedule`) snapshots eligible opted-in, unsuppressed subscribers
//!   with exact contact versions and computes an immutable `content_sha256`. Scheduling never
//!   authorizes or sends mail, regardless of agent `send_mode`.
//! - Human owner authorization (`newsletter_authorize`, owner API only) is required for every
//!   exact edition and is permitted only when `COMET_RESEND_DELIVERY=enabled` and the workspace
//!   has an authorized Resend route (either via server-only `COMET_RESEND_TENANTS` with resolved
//!   key/webhook references and verified `workspace_sender_domains` when required, or legacy
//!   `COMET_NEWSLETTER_WORKSPACE`).
//! - Non-test subscriber sending is additionally blocked unless
//!   `COMET_NEWSLETTER_BROADCASTS=enabled` (and per-tenant `broadcasts_enabled: true` for
//!   multi-tenant routes) at both authorization and dispatch, independent of
//!   `COMET_PROSPECT_OUTREACH`. Otherwise only the workspace's exact test recipient address may
//!   be dispatched.
//! - Background dispatch (`tick`) commits a durable lease before calling
//!   `crate::resend::send_for_workspace`, isolates throttling/pauses per workspace, and never
//!   retries `Outcome::Unknown` or expired in-flight leases automatically.

use super::*;
use anyhow::anyhow;
use rmcp::model::Tool;
use std::collections::BTreeSet;
use std::future::Future;
use tokio::time::Instant;
use url::Url;

pub(crate) const RESEND_DELIVERY_ENV: &str = "COMET_RESEND_DELIVERY";
pub(crate) const NEWSLETTER_WORKSPACE_ENV: &str = "COMET_NEWSLETTER_WORKSPACE";
pub(crate) const NEWSLETTER_BROADCASTS_ENV: &str = "COMET_NEWSLETTER_BROADCASTS";
pub(crate) const TEST_RECIPIENT_ENV: &str = "COMET_NEWSLETTER_TEST_RECIPIENT";
pub(crate) const RESEND_FROM_ENV: &str = "COMET_RESEND_FROM";
pub(crate) const PUBLIC_URL_ENV: &str = "COMET_PUBLIC_URL";

const MAX_RECIPIENTS_CAP: i64 = 10_000;
const MAX_SUBJECT_BYTES: usize = 300;
const MAX_RENDERED_SUBJECT_BYTES: usize = 500;
const MAX_HEADING_BYTES: usize = 200;
const MAX_PREHEADER_BYTES: usize = 200;
const MAX_BODY_BYTES: usize = 20_000;
const MAX_REASON_BYTES: usize = 500;
const TICK_BATCH_LIMIT: i64 = 50;
const LEASE_SECS: f64 = 90.0;
const CLAIM_FRESH: Duration = Duration::from_secs(10);
const DEFAULT_SEND_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_THROTTLE_ATTEMPTS: i32 = 5;
const THROTTLE_BASE_BACKOFF_SECS: i64 = 30;

const EDITION_STATUSES: [&str; 6] = [
    "pending_authorization",
    "authorized",
    "sending",
    "completed",
    "cancelled",
    "rejected",
];

/// Fail-closed runtime policy for real Resend newsletter broadcasts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct BroadcastPolicy {
    pub resend_delivery_enabled: bool,
    pub newsletter_workspace: Option<Uuid>,
    pub newsletter_broadcasts_enabled: bool,
    pub test_recipient: Option<String>,
    pub resend_from: Option<String>,
    pub public_url: Option<String>,
    pub(crate) tenants: crate::resend::TenantRoutingMap,
}

impl BroadcastPolicy {
    /// Read and parse broadcast policy from process environment without mutating globals.
    pub(crate) fn from_env() -> Self {
        Self::from_lookup(crate::resend::env_lookup)
    }

    /// Deterministic lookup-based parser (reads `COMET_NEWSLETTER_BROADCASTS` and
    /// `COMET_RESEND_TENANTS`, never `COMET_PROSPECT_OUTREACH`).
    pub(crate) fn from_lookup<F>(lookup: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let resend_delivery = lookup(RESEND_DELIVERY_ENV);
        let workspace = lookup(NEWSLETTER_WORKSPACE_ENV);
        let newsletter_broadcasts = lookup(NEWSLETTER_BROADCASTS_ENV);
        let test_recipient = lookup(TEST_RECIPIENT_ENV);
        let resend_from = lookup(RESEND_FROM_ENV);
        let public_url = lookup(PUBLIC_URL_ENV);
        let tenants = crate::resend::TenantRoutingMap::from_lookup(&lookup);
        let mut parsed = Self::parse(
            resend_delivery.as_deref(),
            workspace.as_deref(),
            newsletter_broadcasts.as_deref(),
            test_recipient.as_deref(),
            resend_from.as_deref(),
            public_url.as_deref(),
        );
        parsed.tenants = tenants;
        parsed
    }

    /// Deterministic parser for legacy single-workspace broadcast runtime gates (fail closed on
    /// malformed inputs).
    pub(crate) fn parse(
        resend_delivery: Option<&str>,
        workspace: Option<&str>,
        newsletter_broadcasts: Option<&str>,
        test_recipient: Option<&str>,
        resend_from: Option<&str>,
        public_url: Option<&str>,
    ) -> Self {
        Self {
            resend_delivery_enabled: resend_delivery == Some("enabled"),
            newsletter_workspace: workspace.and_then(parse_exact_uuid),
            newsletter_broadcasts_enabled: newsletter_broadcasts == Some("enabled"),
            test_recipient: test_recipient.and_then(parse_strict_email),
            resend_from: resend_from.and_then(parse_strict_email),
            public_url: public_url.and_then(parse_public_url),
            tenants: crate::resend::TenantRoutingMap::default(),
        }
    }

    /// Owner approval and dispatch are allowed only when `COMET_RESEND_DELIVERY=enabled`,
    /// `COMET_RESEND_TENANTS` is not malformed, and `w` is explicitly enabled via either
    /// `COMET_RESEND_TENANTS` or legacy `COMET_NEWSLETTER_WORKSPACE`.
    pub(crate) fn workspace_authorized(&self, w: Uuid) -> bool {
        if !self.resend_delivery_enabled || self.tenants.invalid {
            return false;
        }
        if let Some(route) = self.tenants.route(w) {
            return route.enabled;
        }
        self.newsletter_workspace == Some(w)
    }

    /// Non-test subscriber broadcasts require global `COMET_NEWSLETTER_BROADCASTS=enabled`
    /// and (for multi-tenant routes) per-workspace `broadcasts_enabled: true`.
    pub(crate) fn broadcasts_enabled_for(&self, w: Uuid) -> bool {
        if self.tenants.invalid {
            return false;
        }
        if let Some(route) = self.tenants.route(w) {
            return self.newsletter_broadcasts_enabled && route.broadcasts_enabled;
        }
        self.newsletter_workspace == Some(w) && self.newsletter_broadcasts_enabled
    }

    /// Per-workspace test-only recipient. Multi-tenant routes never inherit the legacy global
    /// `COMET_NEWSLETTER_TEST_RECIPIENT`.
    pub(crate) fn test_recipient_for(&self, w: Uuid) -> Option<&str> {
        if self.tenants.invalid {
            return None;
        }
        if let Some(route) = self.tenants.route(w) {
            return route.test_recipient.as_deref();
        }
        if self.newsletter_workspace == Some(w) {
            return self.test_recipient.as_deref();
        }
        None
    }

    /// Exact case-insensitive match against `w`'s validated test recipient.
    pub(crate) fn is_test_recipient_for(&self, w: Uuid, recipient: &str) -> bool {
        self.test_recipient_for(w)
            .is_some_and(|test| recipient.eq_ignore_ascii_case(test))
    }

    /// Returns `true` only if `recipient` may be dispatched for `w` under both runtime
    /// policy and the edition's authorization-time newsletter broadcast flag.
    pub(crate) fn can_send_recipient(
        &self,
        w: Uuid,
        recipient: &str,
        edition_broadcasts_authorized: bool,
    ) -> bool {
        if !self.workspace_authorized(w) {
            return false;
        }
        if self.is_test_recipient_for(w, recipient) {
            return true;
        }
        self.broadcasts_enabled_for(w) && edition_broadcasts_authorized
    }

    /// Returns `true` when `w` is authorized and can send to either broadcasts or a configured
    /// exact test recipient.
    pub(crate) fn can_authorize_any_recipient(&self, w: Uuid) -> bool {
        self.workspace_authorized(w)
            && (self.broadcasts_enabled_for(w) || self.test_recipient_for(w).is_some())
    }

    /// Returns `true` when `w` has either a static authorized `from` address or ties into
    /// `workspace_sender_domains` verified domain setup.
    pub(crate) fn has_sender_config(&self, w: Uuid) -> bool {
        if self.tenants.invalid {
            return false;
        }
        if let Some(route) = self.tenants.route(w) {
            return route.has_sender_config();
        }
        self.newsletter_workspace == Some(w) && self.resend_from.is_some()
    }

    /// All configured candidate workspaces (multi-tenant map + legacy single workspace).
    pub(crate) fn candidate_workspaces(&self) -> Vec<Uuid> {
        if self.tenants.invalid {
            return Vec::new();
        }
        let mut ids = self.tenants.workspace_ids();
        if let Some(legacy) = self.newsletter_workspace
            && !ids.contains(&legacy)
        {
            ids.push(legacy);
        }
        ids
    }

    fn runtime_summary(&self, w: Uuid, sender_ready: bool) -> Value {
        let verified_domain_required = self
            .tenants
            .route(w)
            .is_some_and(|r| r.require_verified_domain);
        json!({
            "resend_delivery_enabled": self.resend_delivery_enabled,
            "workspace_authorized": self.workspace_authorized(w),
            "newsletter_broadcasts_enabled": self.broadcasts_enabled_for(w),
            "test_recipient_configured": self.test_recipient_for(w).is_some(),
            "resend_from_configured": sender_ready,
            "public_url_configured": self.public_url.is_some(),
            "verified_domain_required": verified_domain_required,
            "verified_domain_ready": !verified_domain_required || sender_ready,
        })
    }
}

async fn resolve_authorized_from(
    t: &mut PgConnection,
    w: Uuid,
    policy: &BroadcastPolicy,
) -> Result<String> {
    ensure!(
        !policy.tenants.invalid,
        "Multi-tenant Resend routing configuration (COMET_RESEND_TENANTS) is invalid"
    );
    if let Some(route) = policy.tenants.route(w) {
        if route.require_verified_domain {
            let Some(verified) = crate::sender_setup::verified_workspace_sender(t, w).await? else {
                bail!("Workspace sending domain must be verified in sender setup before sending");
            };
            ensure!(
                policy
                    .tenants
                    .platform_domain
                    .as_deref()
                    .is_none_or(|reserved| !reserved.eq_ignore_ascii_case(&verified.domain)),
                "Workspace sending domain cannot use the reserved platform domain"
            );
            ensure!(
                !policy.tenants.domain_claimed_by_other(w, &verified.domain),
                "Workspace sending domain is reserved by another workspace route"
            );
            if let Some(ref pinned_domain) = route.domain {
                ensure!(
                    verified.domain.eq_ignore_ascii_case(pinned_domain),
                    "Workspace verified sending domain does not match configured Resend route"
                );
            }
            if let Some(ref pinned_from) = route.from {
                ensure!(
                    verified.from_address.eq_ignore_ascii_case(pinned_from),
                    "Workspace verified sender address does not match configured Resend route"
                );
            }
            return Ok(verified.from_address);
        }
        return route
            .from
            .clone()
            .ok_or_else(|| anyhow!("Workspace Resend sender address is not configured"));
    }

    ensure!(
        policy.newsletter_workspace == Some(w),
        "This workspace is not authorized for Resend newsletter delivery (COMET_NEWSLETTER_WORKSPACE mismatch)"
    );
    policy
        .resend_from
        .clone()
        .ok_or_else(|| anyhow!("COMET_RESEND_FROM is not configured"))
}

pub(crate) async fn sender_domain_ready(t: &mut PgConnection, w: Uuid) -> Result<bool> {
    let policy = current_policy();
    if !policy.workspace_authorized(w) {
        return Ok(false);
    }
    Ok(resolve_authorized_from(t, w, &policy).await.is_ok())
}

#[cfg(test)]
tokio::task_local! {
    static TEST_POLICY_OVERRIDE: Option<BroadcastPolicy>;
}

/// Scope a deterministic `BroadcastPolicy` to the current async task without mutating process env.
#[cfg(test)]
pub(crate) async fn with_test_policy<F, T>(policy: BroadcastPolicy, fut: F) -> T
where
    F: Future<Output = T>,
{
    TEST_POLICY_OVERRIDE.scope(Some(policy), fut).await
}

fn current_policy() -> BroadcastPolicy {
    #[cfg(test)]
    if let Ok(Some(policy)) = TEST_POLICY_OVERRIDE.try_with(Clone::clone) {
        return policy;
    }
    BroadcastPolicy::from_env()
}

fn parse_exact_uuid(raw: &str) -> Option<Uuid> {
    if raw.len() != 36 || raw != raw.trim() {
        return None;
    }
    Uuid::parse_str(raw).ok()
}

fn parse_strict_email(raw: &str) -> Option<String> {
    if raw.is_empty()
        || raw.len() > 320
        || raw != raw.trim()
        || raw.chars().any(char::is_whitespace)
        || raw.bytes().any(|b| b < 0x20 || b == 0x7f)
        || raw.contains("://")
        || raw.contains('/')
        || raw.contains(':')
        || raw.contains('=')
        || raw.chars().any(|c| {
            matches!(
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
            )
        })
    {
        return None;
    }
    let mut parts = raw.split('@');
    let (Some(local), Some(domain), None) = (parts.next(), parts.next(), parts.next()) else {
        return None;
    };
    if local.is_empty()
        || local.starts_with('.')
        || local.ends_with('.')
        || local.contains("..")
        || !local
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
    {
        return None;
    }
    if !domain.contains('.')
        || domain.starts_with('.')
        || domain.ends_with('.')
        || domain.contains("..")
        || !domain.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !label.starts_with('-')
                && !label.ends_with('-')
        })
    {
        return None;
    }
    Some(raw.to_ascii_lowercase())
}

fn parse_public_url(raw: &str) -> Option<String> {
    if raw.is_empty()
        || raw.len() > 512
        || raw != raw.trim()
        || raw.chars().any(char::is_whitespace)
        || raw.bytes().any(|b| b < 0x20 || b == 0x7f)
        || raw
            .chars()
            .any(|c| matches!(c, '<' | '>' | '"' | '\'' | '\\'))
    {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let host = url.host_str()?;
    let allowed_scheme = match url.scheme() {
        "https" => true,
        "http" => matches!(host, "127.0.0.1" | "localhost" | "[::1]" | "::1"),
        _ => false,
    };
    if !allowed_scheme {
        return None;
    }
    Some(raw.trim_end_matches('/').to_owned())
}

/// MCP tools exposed for real opt-in Resend email newsletters.
/// `newsletter_authorize` is intentionally excluded (human owner API only).
pub(crate) fn tools() -> Vec<Tool> {
    let uuid = json!({"type": "string", "format": "uuid"});
    let key = json!({
        "type": "string",
        "description": "New unique key per intended mutation. Reuse only to retry exactly the same request.",
        "minLength": 1,
        "maxLength": 128
    });
    let limit = json!({"type": "integer", "minimum": 1, "maximum": 100, "default": 25});
    [
        (
            "newsletter_schedule",
            "Schedule one real opt-in email newsletter edition for all currently eligible subscribers of a topic. Requires newsletter publish permission. Snapshots exact contact versions and requires human owner authorization before anything can be sent. Supports safe placeholders {{name}}, {{first_name}}, {{company}}, {{email}}, {{topic}} (and {{unsubscribe_url}} in body); HTML is generated with escaping and a visible per-recipient unsubscribe link.",
            json!({
                "request_id": key,
                "topic": {"type": "string", "minLength": 1, "maxLength": 80},
                "subject": {"type": "string", "minLength": 1, "maxLength": MAX_SUBJECT_BYTES},
                "body": {"type": "string", "minLength": 1, "maxLength": MAX_BODY_BYTES},
                "heading": {"type": "string", "maxLength": MAX_HEADING_BYTES},
                "preheader": {"type": "string", "maxLength": MAX_PREHEADER_BYTES},
                "scheduled_at": {"type": "string", "format": "date-time", "description": "RFC 3339 send time. Delivery begins at or after this time only if an owner authorizes the exact edition."},
                "max_recipients": {"type": "integer", "minimum": 1, "maximum": MAX_RECIPIENTS_CAP}
            }),
            vec![
                "request_id",
                "topic",
                "subject",
                "body",
                "scheduled_at",
                "max_recipients",
            ],
        ),
        (
            "newsletter_report",
            "Inspect real email newsletter editions and delivery reports including accepted, delivered, bounced, complained, unsubscribed, opened, clicked, skipped and blocked counts. Pass id for one edition with paged deliveries, or omit id to list editions. Continue with after_id.",
            json!({
                "id": uuid,
                "topic": {"type": "string", "maxLength": 80},
                "status": {"type": "string", "enum": EDITION_STATUSES},
                "after_id": uuid,
                "limit": limit
            }),
            vec![],
        ),
        (
            "newsletter_cancel",
            "Cancel a pending, authorized or in-progress email newsletter edition. Stops all unsent recipients; messages already handed to Resend are unaffected.",
            json!({
                "request_id": key,
                "id": uuid,
                "reason": {"type": "string", "maxLength": MAX_REASON_BYTES}
            }),
            vec!["request_id", "id"],
        ),
    ]
    .into_iter()
    .map(|(name, description, properties, required)| {
        let schema = json!({
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false
        });
        Tool::new(name, description, schema.as_object().unwrap().clone())
    })
    .collect()
}

/// Dispatch broadcast newsletter commands and queries inside an active transaction/connection.
///
/// Supported commands:
/// - `newsletter_schedule` (agent with `can_publish` and `send_mode != "deny"`, or human owner)
/// - `newsletter_report` (read-only; agent with `can_publish`, or human owner)
/// - `newsletter_cancel` (agent with `can_publish` and `send_mode != "deny"`, or human owner)
/// - `newsletter_authorize` (human owner only via `/api/command`)
pub(crate) async fn run(t: &mut PgConnection, a: &Actor, name: &str, v: &Value) -> Result<Value> {
    ensure!(v.is_object(), "Arguments must be an object");
    match name {
        "newsletter_schedule" => schedule(t, a, v).await,
        "newsletter_report" => report(t, a, v).await,
        "newsletter_cancel" => cancel(t, a, v).await,
        "newsletter_authorize" => authorize(t, a, v).await,
        _ => bail!("Unsupported broadcast command"),
    }
}

fn check_allowed_keys(v: &Value, allowed: &[&str]) -> Result<()> {
    let map = v
        .as_object()
        .ok_or_else(|| anyhow!("Arguments must be an object"))?;
    for key in map.keys() {
        ensure!(allowed.contains(&key.as_str()), "Unknown argument: {key}");
    }
    Ok(())
}

fn optional_uuid(v: &Value, key: &str) -> Result<Option<Uuid>> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(_) => Ok(Some(id(v, key)?)),
    }
}

fn single_line_template<'a>(
    v: &'a Value,
    key: &str,
    max: usize,
    required: bool,
) -> Result<Option<&'a str>> {
    let value = if required {
        Some(string(v, key, max)?)
    } else {
        optional(v, key, max)?
    };
    if let Some(text) = value {
        ensure!(
            !text.chars().any(char::is_control),
            "Invalid {key}: control characters and line breaks are not allowed"
        );
        validate_template(text, false)?;
    }
    Ok(value)
}

fn validate_template(raw: &str, allow_unsubscribe_url: bool) -> Result<()> {
    ensure!(!raw.contains('\0'), "Template must not contain NUL bytes");
    let mut rest = raw;
    while let Some(open) = rest.find("{{") {
        let before = &rest[..open];
        ensure!(
            !before.contains("}}"),
            "Unexpected closing template brace '}}}}'"
        );
        let after_open = &rest[open + 2..];
        let close = after_open
            .find("}}")
            .ok_or_else(|| anyhow!("Unclosed template placeholder"))?;
        let token = &after_open[..close];
        ensure!(
            !token.contains("{{") && !token.contains('}'),
            "Malformed template placeholder"
        );
        let allowed = matches!(token, "name" | "first_name" | "company" | "email" | "topic")
            || (allow_unsubscribe_url && token == "unsubscribe_url");
        ensure!(
            allowed,
            "Unsupported template placeholder '{{{{{token}}}}}'. Allowed: name, first_name, company, email, topic{}",
            if allow_unsubscribe_url {
                ", unsubscribe_url"
            } else {
                ""
            }
        );
        rest = &after_open[close + 2..];
    }
    ensure!(
        !rest.contains("}}"),
        "Unexpected closing template brace '}}}}'"
    );
    Ok(())
}

struct TemplateContext<'a> {
    name: &'a str,
    first_name: &'a str,
    company: &'a str,
    email: &'a str,
    topic: &'a str,
    unsubscribe_url: &'a str,
}

impl<'a> TemplateContext<'a> {
    fn new(
        name: &'a str,
        company: &'a str,
        email: &'a str,
        topic: &'a str,
        unsubscribe_url: &'a str,
    ) -> Self {
        let first_name = name.split_whitespace().next().unwrap_or(name);
        Self {
            name,
            first_name,
            company,
            email,
            topic,
            unsubscribe_url,
        }
    }

    fn resolve(&self, token: &str) -> Result<&'a str> {
        match token {
            "name" => Ok(self.name),
            "first_name" => Ok(self.first_name),
            "company" => Ok(self.company),
            "email" => Ok(self.email),
            "topic" => Ok(self.topic),
            "unsubscribe_url" => Ok(self.unsubscribe_url),
            _ => bail!("Unsupported template placeholder"),
        }
    }
}

fn sanitize_single_line(input: &str) -> String {
    input
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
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

fn render_template_plain(
    template: &str,
    ctx: &TemplateContext<'_>,
    single_line: bool,
) -> Result<String> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find("{{") {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 2..];
        let close = after_open
            .find("}}")
            .ok_or_else(|| anyhow!("Unclosed template placeholder"))?;
        let token = &after_open[..close];
        let val = ctx.resolve(token)?;
        if single_line {
            out.push_str(&sanitize_single_line(val));
        } else {
            out.push_str(val);
        }
        rest = &after_open[close + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

fn render_template_escaped_html(
    template: &str,
    ctx: &TemplateContext<'_>,
    single_line: bool,
) -> Result<String> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find("{{") {
        out.push_str(&escape_html(&rest[..open]));
        let after_open = &rest[open + 2..];
        let close = after_open
            .find("}}")
            .ok_or_else(|| anyhow!("Unclosed template placeholder"))?;
        let token = &after_open[..close];
        let val = ctx.resolve(token)?;
        if single_line {
            out.push_str(&escape_html(&sanitize_single_line(val)));
        } else {
            out.push_str(&escape_html(val));
        }
        rest = &after_open[close + 2..];
    }
    out.push_str(&escape_html(rest));
    Ok(out)
}

fn render_subject(template: &str, ctx: &TemplateContext<'_>) -> Result<String> {
    let rendered = render_template_plain(template, ctx, true)?
        .trim()
        .to_owned();
    ensure!(
        !rendered.is_empty()
            && rendered.len() <= MAX_RENDERED_SUBJECT_BYTES
            && !rendered.chars().any(char::is_control),
        "Rendered subject is empty, too long, or contains control characters"
    );
    Ok(rendered)
}

struct RenderedEmail {
    subject: String,
    text: String,
    html: String,
}

fn render_email(
    subject_tpl: &str,
    heading_tpl: &str,
    preheader_tpl: &str,
    body_tpl: &str,
    ctx: &TemplateContext<'_>,
) -> Result<RenderedEmail> {
    let subject = render_subject(subject_tpl, ctx)?;
    let heading_plain = if heading_tpl.is_empty() {
        String::new()
    } else {
        render_template_plain(heading_tpl, ctx, true)?
            .trim()
            .to_owned()
    };
    let normalized_body = body_tpl.replace("\r\n", "\n").replace('\r', "\n");
    let body_plain = render_template_plain(&normalized_body, ctx, false)?;

    let mut text = String::new();
    if !heading_plain.is_empty() {
        text.push_str(&heading_plain);
        text.push_str("\n\n");
    }
    text.push_str(body_plain.trim_end());
    text.push_str("\n\n---\nYou are receiving this email because you subscribed to ");
    text.push_str(ctx.topic);
    text.push_str(".\nUnsubscribe: ");
    text.push_str(ctx.unsubscribe_url);
    text.push('\n');

    let subject_html = escape_html(&subject);
    let preheader_html = if preheader_tpl.is_empty() {
        String::new()
    } else {
        render_template_escaped_html(preheader_tpl, ctx, true)?
            .trim()
            .to_owned()
    };
    let heading_html = if heading_tpl.is_empty() {
        String::new()
    } else {
        render_template_escaped_html(heading_tpl, ctx, true)?
            .trim()
            .to_owned()
    };

    let mut html = String::with_capacity(text.len() + 512);
    html.push_str("<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>");
    html.push_str(&subject_html);
    html.push_str(
        "</title></head><body style=\"font-family:sans-serif;line-height:1.5;color:#111111;\">",
    );
    if !preheader_html.is_empty() {
        html.push_str("<div style=\"display:none;max-height:0;overflow:hidden;\">");
        html.push_str(&preheader_html);
        html.push_str("</div>");
    }
    if !heading_html.is_empty() {
        html.push_str("<h1>");
        html.push_str(&heading_html);
        html.push_str("</h1>");
    }
    for paragraph in normalized_body.split("\n\n") {
        let trimmed = paragraph.trim();
        if trimmed.is_empty() {
            continue;
        }
        html.push_str("<p>");
        let mut lines = trimmed.split('\n').peekable();
        while let Some(line) = lines.next() {
            html.push_str(&render_template_escaped_html(line, ctx, false)?);
            if lines.peek().is_some() {
                html.push_str("<br>\n");
            }
        }
        html.push_str("</p>");
    }
    let escaped_topic = escape_html(ctx.topic);
    let escaped_unsub = escape_html(ctx.unsubscribe_url);
    html.push_str(
        "<hr style=\"border:none;border-top:1px solid #dddddd;margin:24px 0;\"><p style=\"font-size:13px;color:#555555;\">You are receiving this email because you subscribed to ",
    );
    html.push_str(&escaped_topic);
    html.push_str(". <a href=\"");
    html.push_str(&escaped_unsub);
    html.push_str("\">Unsubscribe</a> (");
    html.push_str(&escaped_unsub);
    html.push_str(")</p></body></html>");

    Ok(RenderedEmail {
        subject,
        text,
        html,
    })
}

#[derive(sqlx::FromRow)]
struct SnapshotContact {
    id: Uuid,
    version: i64,
    email: String,
    name: String,
    company: String,
    subscription_updated_at: DateTime<Utc>,
}

#[allow(clippy::too_many_arguments)]
fn compute_edition_sha256(
    w: Uuid,
    topic: &str,
    subject: &str,
    heading: &str,
    preheader: &str,
    body_text: &str,
    scheduled_at: DateTime<Utc>,
    members: &[SnapshotContact],
) -> Result<String> {
    let recipients: Vec<Value> = members
        .iter()
        .map(|m| {
            json!([
                m.id,
                m.version,
                m.email,
                m.name,
                m.company,
                m.subscription_updated_at
                    .to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
            ])
        })
        .collect();
    let canonical = serde_json::to_vec(&json!({
        "workspace_id": w,
        "topic": topic,
        "subject": subject,
        "heading": heading,
        "preheader": preheader,
        "body_text": body_text,
        "scheduled_at": scheduled_at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        "recipients": recipients,
    }))?;
    Ok(hex::encode(Sha256::digest(&canonical)))
}

async fn schedule(t: &mut PgConnection, a: &Actor, v: &Value) -> Result<Value> {
    ensure!(
        a.human || (a.can_publish && a.send_mode != "deny"),
        "Newsletter permission required"
    );
    check_allowed_keys(
        v,
        &[
            "request_id",
            "topic",
            "subject",
            "body",
            "heading",
            "preheader",
            "scheduled_at",
            "max_recipients",
        ],
    )?;

    let w = a.workspace_id;
    let topic = newsletters::topic(v)?;
    let subject = single_line_template(v, "subject", MAX_SUBJECT_BYTES, true)?
        .ok_or_else(|| anyhow!("Missing string: subject"))?;
    let heading = single_line_template(v, "heading", MAX_HEADING_BYTES, false)?.unwrap_or("");
    let preheader = single_line_template(v, "preheader", MAX_PREHEADER_BYTES, false)?.unwrap_or("");
    let body = string(v, "body", MAX_BODY_BYTES)?;
    validate_template(body, true)?;

    let scheduled_at = string(v, "scheduled_at", 64)?
        .parse::<DateTime<Utc>>()
        .map_err(|_| anyhow!("scheduled_at must be an RFC 3339 timestamp"))?;
    let max_recipients = v["max_recipients"]
        .as_i64()
        .filter(|n| (1..=MAX_RECIPIENTS_CAP).contains(n))
        .ok_or_else(|| anyhow!("Set max_recipients between 1 and {MAX_RECIPIENTS_CAP}"))?;

    let snapshot_event_id: i64 =
        sqlx::query_scalar("SELECT coalesce(max(id), 0) FROM events WHERE workspace_id = $1")
            .bind(w)
            .fetch_one(&mut *t)
            .await?;

    let excluded_by_suppression: i64 = sqlx::query_scalar(
            r#"SELECT count(*)
               FROM subscriptions s
               JOIN contacts c ON c.workspace_id = s.workspace_id AND c.id = s.contact_id
               WHERE s.workspace_id = $1 AND s.topic = $2 AND s.subscribed
                 AND (
                     c.suppressed
                     OR EXISTS (
                         SELECT 1 FROM dispatch_guards dg
                         WHERE dg.workspace_id = c.workspace_id AND dg.contact_id = c.id
                           AND dg.active AND dg.channel IN ('all', 'email') AND dg.reason = 'opt_out'
                     )
                     OR EXISTS (
                         SELECT 1 FROM ses_suppressions ss
                         WHERE ss.workspace_id = c.workspace_id
                           AND ss.email = lower(btrim(c.email))
                     )
                 )"#,
        )
        .bind(w)
        .bind(&topic)
        .fetch_one(&mut *t)
        .await?;

    let members: Vec<SnapshotContact> = sqlx::query_as(
        r#"SELECT c.id, c.version, c.email, c.name, c.company,
                      s.updated_at AS subscription_updated_at
               FROM subscriptions s
               JOIN contacts c ON c.workspace_id = s.workspace_id AND c.id = s.contact_id
               WHERE s.workspace_id = $1
                 AND s.topic = $2
                 AND s.subscribed
                 AND NOT c.suppressed AND NOT comet_missing_email(c.email)
                 AND NOT EXISTS (
                     SELECT 1 FROM dispatch_guards dg
                     WHERE dg.workspace_id = c.workspace_id AND dg.contact_id = c.id
                       AND dg.active AND dg.channel IN ('all', 'email') AND dg.reason = 'opt_out'
                 )
                 AND NOT EXISTS (
                     SELECT 1 FROM ses_suppressions ss
                     WHERE ss.workspace_id = c.workspace_id
                       AND ss.email = lower(btrim(c.email))
                 )
               ORDER BY c.id ASC
               LIMIT $3"#,
    )
    .bind(w)
    .bind(&topic)
    .bind(max_recipients + 1)
    .fetch_all(&mut *t)
    .await?;

    ensure!(!members.is_empty(), "No eligible subscribers");
    ensure!(
        members.len() <= max_recipients as usize,
        "Audience exceeds requested limit. No edition scheduled."
    );

    for member in &members {
        ensure!(
            parse_strict_email(&member.email).is_some(),
            "Subscriber contact {} has an invalid email address",
            member.id
        );
        let preview_ctx = TemplateContext::new(
            &member.name,
            &member.company,
            &member.email,
            &topic,
            "https://unsubscribe.invalid/preview",
        );
        let _ = render_subject(subject, &preview_ctx)?;
    }

    let content_sha256 = compute_edition_sha256(
        w,
        &topic,
        subject,
        heading,
        preheader,
        body,
        scheduled_at,
        &members,
    )?;

    let recipient_count = i32::try_from(members.len())
        .map_err(|_| anyhow!("Recipient count exceeds supported limit"))?;
    let max_recipients_i32 = i32::try_from(max_recipients)
        .map_err(|_| anyhow!("max_recipients exceeds supported limit"))?;

    let edition_id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO broadcast_editions(
               workspace_id, actor_id, topic, subject, heading, preheader, body_text,
               scheduled_at, max_recipients, recipient_count, snapshot_event_id,
               content_sha256, status
           )
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, 'pending_authorization')
           RETURNING id"#,
    )
    .bind(w)
    .bind(a.id)
    .bind(&topic)
    .bind(subject)
    .bind(heading)
    .bind(preheader)
    .bind(body)
    .bind(scheduled_at)
    .bind(max_recipients_i32)
    .bind(recipient_count)
    .bind(snapshot_event_id)
    .bind(&content_sha256)
    .fetch_one(&mut *t)
    .await?;

    let contact_ids: Vec<Uuid> = members.iter().map(|m| m.id).collect();
    let contact_versions: Vec<i64> = members.iter().map(|m| m.version).collect();
    let sub_updated_ats: Vec<DateTime<Utc>> =
        members.iter().map(|m| m.subscription_updated_at).collect();
    let recipients: Vec<String> = members
        .iter()
        .map(|m| m.email.to_ascii_lowercase())
        .collect();
    let contact_names: Vec<String> = members.iter().map(|m| m.name.clone()).collect();
    let contact_companies: Vec<String> = members.iter().map(|m| m.company.clone()).collect();

    sqlx::query(
        r#"INSERT INTO broadcast_deliveries(
               workspace_id, contact_id, edition_id, contact_version, subscription_updated_at,
               recipient, topic, contact_name, contact_company, status
           )
           SELECT $1, u.contact_id, $2, u.contact_version, u.subscription_updated_at,
                  u.recipient, $3, u.contact_name, u.contact_company, 'pending'
           FROM unnest($4::uuid[], $5::bigint[], $6::timestamptz[], $7::text[], $8::text[], $9::text[])
                AS u(contact_id, contact_version, subscription_updated_at, recipient, contact_name, contact_company)"#,
    )
    .bind(w)
    .bind(edition_id)
    .bind(&topic)
    .bind(&contact_ids)
    .bind(&contact_versions)
    .bind(&sub_updated_ats)
    .bind(&recipients)
    .bind(&contact_names)
    .bind(&contact_companies)
    .execute(&mut *t)
    .await?;

    let out = json!({
        "id": edition_id,
        "topic": topic,
        "subject": subject,
        "heading": heading,
        "preheader": preheader,
        "scheduled_at": scheduled_at,
        "status": "pending_authorization",
        "recipients": members.len(),
        "excluded_by_suppression": excluded_by_suppression,
        "content_sha256": content_sha256,
        "requires_owner_authorization": true,
    });
    event(t, a, "broadcast.scheduled", None, out.clone()).await?;
    Ok(out)
}

#[derive(sqlx::FromRow)]
struct EditionForAuth {
    actor_id: Uuid,
    topic: String,
    scheduled_at: DateTime<Utc>,
    snapshot_event_id: i64,
    content_sha256: String,
    status: String,
}

#[derive(sqlx::FromRow)]
struct PendingDeliveryRow {
    id: Uuid,
    contact_id: Uuid,
    contact_version: i64,
    subscription_updated_at: DateTime<Utc>,
    recipient: String,
    created_at: DateTime<Utc>,
}

struct EligibilitySnapshot<'a> {
    contact_id: Uuid,
    expected_version: i64,
    expected_sub_updated_at: DateTime<Utc>,
    expected_email: &'a str,
    topic: &'a str,
    snapshot_event_id: i64,
    delivery_id: Uuid,
    delivery_created_at: DateTime<Utc>,
}

async fn check_recipient_eligibility(
    t: &mut PgConnection,
    w: Uuid,
    snap: &EligibilitySnapshot<'_>,
) -> Result<Option<&'static str>> {
    let contact: Option<(bool, i64, String)> = sqlx::query_as(
        "SELECT suppressed, version, email FROM contacts WHERE workspace_id = $1 AND id = $2",
    )
    .bind(w)
    .bind(snap.contact_id)
    .fetch_optional(&mut *t)
    .await?;
    let Some((suppressed, version, current_email)) = contact else {
        return Ok(Some("contact unavailable"));
    };
    if crate::reachability::missing_email(&current_email) {
        return Ok(Some("email unavailable"));
    }
    if suppressed {
        return Ok(Some("contact suppressed"));
    }
    let opt_out_guard: bool = sqlx::query_scalar(
        r#"SELECT EXISTS(
               SELECT 1 FROM dispatch_guards
               WHERE workspace_id = $1 AND contact_id = $2
                 AND active AND channel IN ('all', 'email') AND reason = 'opt_out'
           )"#,
    )
    .bind(w)
    .bind(snap.contact_id)
    .fetch_one(&mut *t)
    .await?;
    if opt_out_guard {
        return Ok(Some("contact opted out"));
    }
    let sub: Option<(bool, DateTime<Utc>)> = sqlx::query_as(
        r#"SELECT subscribed, updated_at
           FROM subscriptions
           WHERE workspace_id = $1 AND contact_id = $2 AND topic = $3"#,
    )
    .bind(w)
    .bind(snap.contact_id)
    .bind(snap.topic)
    .fetch_optional(&mut *t)
    .await?;
    let Some((subscribed, current_sub_updated_at)) = sub else {
        return Ok(Some("unsubscribed from topic"));
    };
    if !subscribed {
        return Ok(Some("unsubscribed from topic"));
    }
    // Prevent unsubscribe + resubscribe from auto-resurrecting a stale scheduled edition.
    if current_sub_updated_at != snap.expected_sub_updated_at {
        return Ok(Some(
            "subscription changed since snapshot; stale edition not resurrected",
        ));
    }
    let post_snapshot_unsub_event: bool = sqlx::query_scalar(
        r#"SELECT EXISTS(
               SELECT 1 FROM events
               WHERE workspace_id = $1
                 AND contact_id = $2
                 AND id > $3
                 AND (
                     (kind = 'subscription.changed'
                      AND detail->>'topic' = $4
                      AND detail->'subscribed' = 'false')
                     OR (kind LIKE '%unsubscrib%'
                         AND (detail->>'topic' IS NULL OR detail->>'topic' = $4))
                 )
           )"#,
    )
    .bind(w)
    .bind(snap.contact_id)
    .bind(snap.snapshot_event_id)
    .bind(snap.topic)
    .fetch_one(&mut *t)
    .await?;
    if post_snapshot_unsub_event {
        return Ok(Some(
            "unsubscribed after snapshot; stale edition not resurrected",
        ));
    }
    let post_snapshot_unsub_delivery: bool = sqlx::query_scalar(
        r#"SELECT EXISTS(
               SELECT 1 FROM broadcast_deliveries
               WHERE workspace_id = $1
                 AND contact_id = $2
                 AND topic = $3
                 AND id <> $4
                 AND status = 'unsubscribed'
                 AND updated_at >= $5
           )"#,
    )
    .bind(w)
    .bind(snap.contact_id)
    .bind(snap.topic)
    .bind(snap.delivery_id)
    .bind(snap.delivery_created_at)
    .fetch_one(&mut *t)
    .await?;
    if post_snapshot_unsub_delivery {
        return Ok(Some(
            "unsubscribed after snapshot; stale edition not resurrected",
        ));
    }
    if !current_email.eq_ignore_ascii_case(snap.expected_email) {
        return Ok(Some("contact email changed"));
    }
    if version != snap.expected_version {
        return Ok(Some("contact version changed"));
    }
    {
        let resend_reason: Option<String> = sqlx::query_scalar(
            r#"SELECT reason
               FROM ses_suppressions
               WHERE workspace_id = $1 AND email = lower(btrim($2))
               LIMIT 1"#,
        )
        .bind(w)
        .bind(snap.expected_email)
        .fetch_optional(&mut *t)
        .await?;
        if let Some(why) = resend_reason {
            return Ok(Some(match why.as_str() {
                "hard_bounce" => "recipient suppressed in Resend (hard_bounce)",
                "complaint" => "recipient suppressed in Resend (complaint)",
                _ => "recipient suppressed in Resend",
            }));
        }
    }
    Ok(None)
}

async fn authorize(t: &mut PgConnection, a: &Actor, v: &Value) -> Result<Value> {
    ensure!(a.human, "Human authority required");
    check_allowed_keys(v, &["id", "approve", "content_sha256", "reason"])?;

    let w = a.workspace_id;
    let edition_id = id(v, "id")?;
    let approve = if v.get("approve").is_some() {
        flag(v, "approve")?
    } else {
        true
    };
    let expected_hash = optional(v, "content_sha256", 128)?;
    let reason = optional(v, "reason", MAX_REASON_BYTES)?;

    let edition: EditionForAuth = sqlx::query_as(
        r#"SELECT actor_id, topic, scheduled_at, snapshot_event_id, content_sha256, status
           FROM broadcast_editions
           WHERE workspace_id = $1 AND id = $2
           FOR UPDATE"#,
    )
    .bind(w)
    .bind(edition_id)
    .fetch_one(&mut *t)
    .await?;

    if let Some(given_hash) = expected_hash {
        ensure!(
            given_hash == edition.content_sha256,
            "Edition content hash mismatch. Refresh and review the exact edition."
        );
    }
    ensure!(
        edition.status == "pending_authorization",
        "Only an edition pending authorization can be decided. Current status: {}",
        edition.status
    );

    if !approve {
        let reject_reason = reason.unwrap_or("owner rejected edition");
        let rejected = sqlx::query(
            r#"UPDATE broadcast_deliveries
               SET status = 'rejected', reason = $3, updated_at = now()
               WHERE workspace_id = $1 AND edition_id = $2 AND status = 'pending'"#,
        )
        .bind(w)
        .bind(edition_id)
        .bind(reject_reason)
        .execute(&mut *t)
        .await?
        .rows_affected();

        sqlx::query(
            r#"UPDATE broadcast_editions
               SET status = 'rejected', cancel_reason = $3, updated_at = now()
               WHERE workspace_id = $1 AND id = $2"#,
        )
        .bind(w)
        .bind(edition_id)
        .bind(reject_reason)
        .execute(&mut *t)
        .await?;

        let out = json!({
            "id": edition_id,
            "topic": edition.topic,
            "status": "rejected",
            "approve": false,
            "content_sha256": edition.content_sha256,
            "rejected": rejected,
            "reason": reject_reason,
        });
        event(t, a, "broadcast.rejected", None, out.clone()).await?;
        return Ok(out);
    }

    let policy = current_policy();
    ensure!(
        policy.resend_delivery_enabled,
        "Resend newsletter delivery is disabled (COMET_RESEND_DELIVERY must be 'enabled')"
    );
    ensure!(
        !policy.tenants.invalid,
        "Multi-tenant Resend routing configuration (COMET_RESEND_TENANTS) is invalid"
    );
    ensure!(
        policy.workspace_authorized(w),
        "This workspace is not authorized for Resend newsletter delivery (COMET_NEWSLETTER_WORKSPACE or COMET_RESEND_TENANTS mismatch)"
    );
    if let Some(route) = policy.tenants.route(w) {
        ensure!(
            route.credentials_ready(),
            "Workspace Resend API key and webhook secret references must be configured on the server"
        );
        ensure!(
            policy.public_url.is_some(),
            "COMET_PUBLIC_URL must be configured for newsletter unsubscribe links"
        );
        let _ = resolve_authorized_from(&mut *t, w, &policy).await?;
    }
    ensure!(
        policy.can_authorize_any_recipient(w),
        "Newsletter broadcasts are disabled (set COMET_NEWSLETTER_BROADCASTS=enabled with workspace broadcasts enabled, or configure a test recipient)"
    );

    let (sched_human, sched_enabled, sched_publish, sched_mode): (bool, bool, bool, String) =
        sqlx::query_as(
            "SELECT human, enabled, can_publish, send_mode FROM actors WHERE workspace_id = $1 AND id = $2",
        )
        .bind(w)
        .bind(edition.actor_id)
        .fetch_one(&mut *t)
        .await?;
    if !sched_human {
        ensure!(
            sched_enabled && sched_publish && sched_mode != "deny",
            "Scheduling agent no longer holds newsletter publish permission"
        );
    }

    let pending: Vec<PendingDeliveryRow> = sqlx::query_as(
        r#"SELECT id, contact_id, contact_version, subscription_updated_at, recipient, created_at
           FROM broadcast_deliveries
           WHERE workspace_id = $1 AND edition_id = $2 AND status = 'pending'
           ORDER BY id ASC
           FOR UPDATE"#,
    )
    .bind(w)
    .bind(edition_id)
    .fetch_all(&mut *t)
    .await?;

    let broadcasts_authorized = policy.broadcasts_enabled_for(w);
    let mut queued: u64 = 0;
    let mut skipped: u64 = 0;
    let mut allowed_by_current_policy: u64 = 0;
    let mut blocked_by_broadcast_gate: u64 = 0;

    for row in pending {
        let snap = EligibilitySnapshot {
            contact_id: row.contact_id,
            expected_version: row.contact_version,
            expected_sub_updated_at: row.subscription_updated_at,
            expected_email: &row.recipient,
            topic: &edition.topic,
            snapshot_event_id: edition.snapshot_event_id,
            delivery_id: row.id,
            delivery_created_at: row.created_at,
        };
        if let Some(skip_reason) = check_recipient_eligibility(t, w, &snap).await? {
            sqlx::query(
                r#"UPDATE broadcast_deliveries
                   SET status = 'skipped', reason = $3, updated_at = now()
                   WHERE workspace_id = $1 AND id = $2"#,
            )
            .bind(w)
            .bind(row.id)
            .bind(skip_reason)
            .execute(&mut *t)
            .await?;
            event(
                t,
                a,
                "broadcast.delivery_skipped",
                Some(row.contact_id),
                json!({
                    "edition_id": edition_id,
                    "delivery_id": row.id,
                    "recipient": row.recipient,
                    "reason": skip_reason,
                }),
            )
            .await?;
            skipped += 1;
        } else {
            sqlx::query(
                r#"UPDATE broadcast_deliveries
                   SET status = 'queued', next_attempt_at = $3, updated_at = now()
                   WHERE workspace_id = $1 AND id = $2"#,
            )
            .bind(w)
            .bind(row.id)
            .bind(edition.scheduled_at)
            .execute(&mut *t)
            .await?;
            queued += 1;
            if policy.can_send_recipient(w, &row.recipient, broadcasts_authorized) {
                allowed_by_current_policy += 1;
            } else {
                blocked_by_broadcast_gate += 1;
            }
        }
    }

    ensure!(
        queued > 0,
        "No eligible recipients remain for this edition after consent and suppression checks"
    );

    // Historical column `prospect_outreach_authorized` is preserved for upgrade/rollback
    // compatibility and now records authorization-time `COMET_NEWSLETTER_BROADCASTS=enabled`.
    sqlx::query(
        r#"UPDATE broadcast_editions
           SET status = 'authorized',
               authorized_by = $3,
               authorized_at = now(),
               authorized_content_sha256 = content_sha256,
               prospect_outreach_authorized = $4,
               updated_at = now()
           WHERE workspace_id = $1 AND id = $2"#,
    )
    .bind(w)
    .bind(edition_id)
    .bind(a.id)
    .bind(broadcasts_authorized)
    .execute(&mut *t)
    .await?;

    let out = json!({
        "id": edition_id,
        "topic": edition.topic,
        "status": "authorized",
        "approve": true,
        "content_sha256": edition.content_sha256,
        "scheduled_at": edition.scheduled_at,
        "queued": queued,
        "skipped": skipped,
        "newsletter_broadcasts_authorized": broadcasts_authorized,
        "test_recipient_only": !broadcasts_authorized,
        "allowed_by_current_policy": allowed_by_current_policy,
        "blocked_by_broadcast_gate": blocked_by_broadcast_gate,
    });
    event(t, a, "broadcast.authorized", None, out.clone()).await?;
    Ok(out)
}

async fn cancel(t: &mut PgConnection, a: &Actor, v: &Value) -> Result<Value> {
    ensure!(
        a.human || (a.can_publish && a.send_mode != "deny"),
        "Newsletter permission required"
    );
    check_allowed_keys(v, &["request_id", "id", "reason"])?;

    let w = a.workspace_id;
    let edition_id = id(v, "id")?;
    let cancel_reason = optional(v, "reason", MAX_REASON_BYTES)?.unwrap_or("cancelled");

    let (topic, status): (String, String) = sqlx::query_as(
        "SELECT topic, status FROM broadcast_editions WHERE workspace_id = $1 AND id = $2 FOR UPDATE",
    )
    .bind(w)
    .bind(edition_id)
    .fetch_one(&mut *t)
    .await?;

    ensure!(
        matches!(
            status.as_str(),
            "pending_authorization" | "authorized" | "sending"
        ),
        "Edition cannot be cancelled in status {status}"
    );

    let cancelled = sqlx::query(
        r#"UPDATE broadcast_deliveries
           SET status = 'cancelled',
               reason = $3,
               next_attempt_at = NULL,
               updated_at = now()
           WHERE workspace_id = $1 AND edition_id = $2 AND status IN ('pending', 'queued')"#,
    )
    .bind(w)
    .bind(edition_id)
    .bind(cancel_reason)
    .execute(&mut *t)
    .await?
    .rows_affected();

    let in_flight: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM broadcast_deliveries WHERE workspace_id = $1 AND edition_id = $2 AND status = 'dispatching'",
    )
    .bind(w)
    .bind(edition_id)
    .fetch_one(&mut *t)
    .await?;

    sqlx::query(
        r#"UPDATE broadcast_editions
           SET status = 'cancelled',
               cancelled_by = $3,
               cancelled_at = now(),
               cancel_reason = $4,
               updated_at = now()
           WHERE workspace_id = $1 AND id = $2"#,
    )
    .bind(w)
    .bind(edition_id)
    .bind(a.id)
    .bind(cancel_reason)
    .execute(&mut *t)
    .await?;

    let out = json!({
        "id": edition_id,
        "topic": topic,
        "status": "cancelled",
        "cancelled": cancelled,
        "in_flight": in_flight,
        "reason": cancel_reason,
    });
    event(t, a, "broadcast.cancelled", None, out.clone()).await?;
    Ok(out)
}

#[derive(sqlx::FromRow)]
struct EditionRow {
    id: Uuid,
    actor_id: Uuid,
    topic: String,
    subject: String,
    heading: String,
    preheader: String,
    scheduled_at: DateTime<Utc>,
    max_recipients: i32,
    recipient_count: i32,
    content_sha256: String,
    status: String,
    authorized_by: Option<Uuid>,
    authorized_at: Option<DateTime<Utc>>,
    newsletter_broadcasts_authorized: bool,
    cancelled_by: Option<Uuid>,
    cancelled_at: Option<DateTime<Utc>>,
    cancel_reason: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct DeliveryCountsRow {
    total: i64,
    pending: i64,
    queued: i64,
    dispatching: i64,
    accepted: i64,
    delivered: i64,
    bounced: i64,
    complained: i64,
    unsubscribed: i64,
    failed: i64,
    unknown: i64,
    rejected: i64,
    cancelled: i64,
    skipped: i64,
    blocked: i64,
    opened: i64,
    clicked: i64,
}

impl DeliveryCountsRow {
    fn to_json(&self) -> Value {
        let sent =
            self.accepted + self.delivered + self.bounced + self.complained + self.unsubscribed;
        json!({
            "total": self.total,
            "sent": sent,
            "pending": self.pending,
            "queued": self.queued,
            "dispatching": self.dispatching,
            "accepted": self.accepted,
            "delivered": self.delivered,
            "bounced": self.bounced,
            "complained": self.complained,
            "unsubscribed": self.unsubscribed,
            "failed": self.failed,
            "unknown": self.unknown,
            "rejected": self.rejected,
            "cancelled": self.cancelled,
            "skipped": self.skipped,
            "blocked": self.blocked,
            "opened": self.opened,
            "clicked": self.clicked,
        })
    }
}

#[derive(sqlx::FromRow)]
struct DeliveryReportRow {
    id: Uuid,
    contact_id: Uuid,
    contact_version: i64,
    recipient: String,
    topic: String,
    status: String,
    provider_message_id: Option<String>,
    attempts: i32,
    sent_at: Option<DateTime<Utc>>,
    opened_at: Option<DateTime<Utc>>,
    clicked_at: Option<DateTime<Utc>>,
    reason: Option<String>,
    updated_at: DateTime<Utc>,
}

async fn fetch_counts(
    t: &mut PgConnection,
    w: Uuid,
    edition_id: Uuid,
) -> Result<DeliveryCountsRow> {
    Ok(sqlx::query_as(
        r#"SELECT
               count(*) AS total,
               count(*) FILTER (WHERE status = 'pending') AS pending,
               count(*) FILTER (WHERE status = 'queued') AS queued,
               count(*) FILTER (WHERE status = 'dispatching') AS dispatching,
               count(*) FILTER (WHERE status = 'accepted') AS accepted,
               count(*) FILTER (WHERE status = 'delivered') AS delivered,
               count(*) FILTER (WHERE status = 'bounced') AS bounced,
               count(*) FILTER (WHERE status = 'complained') AS complained,
               count(*) FILTER (WHERE status = 'unsubscribed') AS unsubscribed,
               count(*) FILTER (WHERE status = 'failed') AS failed,
               count(*) FILTER (WHERE status = 'unknown') AS unknown,
               count(*) FILTER (WHERE status = 'rejected') AS rejected,
               count(*) FILTER (WHERE status = 'cancelled') AS cancelled,
               count(*) FILTER (WHERE status = 'skipped') AS skipped,
               count(*) FILTER (WHERE status = 'blocked') AS blocked,
               count(*) FILTER (WHERE opened_at IS NOT NULL) AS opened,
               count(*) FILTER (WHERE clicked_at IS NOT NULL) AS clicked
           FROM broadcast_deliveries
           WHERE workspace_id = $1 AND edition_id = $2"#,
    )
    .bind(w)
    .bind(edition_id)
    .fetch_one(t)
    .await?)
}

async fn report(t: &mut PgConnection, a: &Actor, v: &Value) -> Result<Value> {
    ensure!(a.human || a.can_publish, "Newsletter permission required");
    check_allowed_keys(v, &["id", "topic", "status", "after_id", "limit"])?;

    let w = a.workspace_id;
    let edition_id = optional_uuid(v, "id")?;
    let topic_filter = if v.get("topic").is_some() && !v["topic"].is_null() {
        Some(newsletters::topic(v)?)
    } else {
        None
    };
    let status_filter = optional(v, "status", 40)?;
    if let Some(st) = status_filter {
        ensure!(EDITION_STATUSES.contains(&st), "Unknown edition status");
    }
    let after_id = optional_uuid(v, "after_id")?;
    let limit = v["limit"].as_i64().unwrap_or(25).clamp(1, 100);
    let policy = current_policy();
    let sender_ready = resolve_authorized_from(&mut *t, w, &policy).await.is_ok();
    let runtime = policy.runtime_summary(w, sender_ready);

    if let Some(eid) = edition_id {
        ensure!(
            topic_filter.is_none() && status_filter.is_none(),
            "Omit topic and status filters when requesting a single edition"
        );
        let ed: EditionRow = sqlx::query_as(
            r#"SELECT id, actor_id, topic, subject, heading, preheader, scheduled_at,
                      max_recipients, recipient_count, content_sha256, status,
                      authorized_by, authorized_at,
                      prospect_outreach_authorized AS newsletter_broadcasts_authorized,
                      cancelled_by, cancelled_at, cancel_reason, created_at, updated_at
               FROM broadcast_editions
               WHERE workspace_id = $1 AND id = $2"#,
        )
        .bind(w)
        .bind(eid)
        .fetch_one(&mut *t)
        .await?;
        let counts = fetch_counts(t, w, eid).await?;
        let rows: Vec<DeliveryReportRow> = sqlx::query_as(
            r#"SELECT id, contact_id, contact_version, recipient, topic, status,
                      provider_message_id, attempts, sent_at, opened_at, clicked_at,
                      reason, updated_at
               FROM broadcast_deliveries
               WHERE workspace_id = $1 AND edition_id = $2
                 AND ($3::uuid IS NULL OR id > $3)
               ORDER BY id ASC
               LIMIT $4"#,
        )
        .bind(w)
        .bind(eid)
        .bind(after_id)
        .bind(limit)
        .fetch_all(&mut *t)
        .await?;
        let next_after = rows.last().map(|r| r.id);
        let deliveries: Vec<Value> = rows
            .into_iter()
            .map(|r| {
                json!({
                    "id": r.id,
                    "contact_id": r.contact_id,
                    "contact_version": r.contact_version,
                    "recipient": r.recipient,
                    "topic": r.topic,
                    "status": r.status,
                    "provider_message_id": r.provider_message_id,
                    "attempts": r.attempts,
                    "sent_at": r.sent_at,
                    "opened_at": r.opened_at,
                    "clicked_at": r.clicked_at,
                    "reason": r.reason,
                    "updated_at": r.updated_at,
                })
            })
            .collect();
        return Ok(json!({
            "edition": {
                "id": ed.id,
                "actor_id": ed.actor_id,
                "topic": ed.topic,
                "subject": ed.subject,
                "heading": ed.heading,
                "preheader": ed.preheader,
                "scheduled_at": ed.scheduled_at,
                "max_recipients": ed.max_recipients,
                "recipient_count": ed.recipient_count,
                "content_sha256": ed.content_sha256,
                "status": ed.status,
                "authorized_by": ed.authorized_by,
                "authorized_at": ed.authorized_at,
                "newsletter_broadcasts_authorized": ed.newsletter_broadcasts_authorized,
                "cancelled_by": ed.cancelled_by,
                "cancelled_at": ed.cancelled_at,
                "cancel_reason": ed.cancel_reason,
                "created_at": ed.created_at,
                "updated_at": ed.updated_at,
            },
            "counts": counts.to_json(),
            "deliveries": deliveries,
            "after_id": next_after,
            "runtime": runtime,
        }));
    }

    let editions: Vec<EditionRow> = sqlx::query_as(
        r#"SELECT id, actor_id, topic, subject, heading, preheader, scheduled_at,
                  max_recipients, recipient_count, content_sha256, status,
                  authorized_by, authorized_at,
                  prospect_outreach_authorized AS newsletter_broadcasts_authorized,
                  cancelled_by, cancelled_at, cancel_reason, created_at, updated_at
           FROM broadcast_editions
           WHERE workspace_id = $1
             AND ($2::text IS NULL OR topic = $2)
             AND ($3::text IS NULL OR status = $3)
             AND ($4::uuid IS NULL OR id > $4)
           ORDER BY id ASC
           LIMIT $5"#,
    )
    .bind(w)
    .bind(topic_filter.as_deref())
    .bind(status_filter)
    .bind(after_id)
    .bind(limit)
    .fetch_all(&mut *t)
    .await?;

    let next_after = editions.last().map(|e| e.id);
    let mut items = Vec::with_capacity(editions.len());
    for ed in editions {
        let counts = fetch_counts(t, w, ed.id).await?;
        items.push(json!({
            "id": ed.id,
            "actor_id": ed.actor_id,
            "topic": ed.topic,
            "subject": ed.subject,
            "scheduled_at": ed.scheduled_at,
            "recipient_count": ed.recipient_count,
            "content_sha256": ed.content_sha256,
            "status": ed.status,
            "authorized_by": ed.authorized_by,
            "authorized_at": ed.authorized_at,
            "newsletter_broadcasts_authorized": ed.newsletter_broadcasts_authorized,
            "created_at": ed.created_at,
            "updated_at": ed.updated_at,
            "counts": counts.to_json(),
        }));
    }

    Ok(json!({
        "editions": items,
        "after_id": next_after,
        "runtime": runtime,
    }))
}

/// Internal owned representation decoupled from `crate::resend::Message` derives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DispatchMessage {
    pub from: String,
    pub to: String,
    pub subject: String,
    pub text: String,
    pub html: String,
    pub unsubscribe_url: String,
    pub delivery_id: Uuid,
}

/// Internal owned representation decoupled from `crate::resend::Outcome` derives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DispatchOutcome {
    Accepted(String),
    Rejected(String),
    Paused(String),
    Throttled,
    Unknown,
}

trait BroadcastSender: Send + Sync {
    fn configured_for(&self, workspace_id: Uuid) -> bool;
    fn send_for(
        &self,
        workspace_id: Uuid,
        msg: &DispatchMessage,
    ) -> impl Future<Output = DispatchOutcome> + Send;
}

struct LiveResendSender;

impl BroadcastSender for LiveResendSender {
    fn configured_for(&self, workspace_id: Uuid) -> bool {
        crate::resend::configured_for_workspace(workspace_id)
    }

    async fn send_for(&self, workspace_id: Uuid, msg: &DispatchMessage) -> DispatchOutcome {
        let resend_msg = crate::resend::Message {
            from: msg.from.clone(),
            to: msg.to.clone(),
            subject: msg.subject.clone(),
            text: msg.text.clone(),
            html: msg.html.clone(),
            unsubscribe_url: msg.unsubscribe_url.clone(),
            delivery_id: msg.delivery_id,
        };
        match crate::resend::send_for_workspace(workspace_id, &resend_msg).await {
            crate::resend::Outcome::Accepted(message_id) => DispatchOutcome::Accepted(message_id),
            crate::resend::Outcome::Rejected(reason) => DispatchOutcome::Rejected(reason),
            crate::resend::Outcome::Paused(reason) => DispatchOutcome::Paused(reason),
            crate::resend::Outcome::Throttled => DispatchOutcome::Throttled,
            crate::resend::Outcome::Unknown => DispatchOutcome::Unknown,
        }
    }
}

/// One background worker tick for authorized Resend newsletter broadcasts.
pub(crate) async fn tick(db: &PgPool) -> Result<()> {
    BroadcastWorker::new(db.clone(), LiveResendSender)
        .tick()
        .await
}

struct BroadcastWorker<S> {
    db: PgPool,
    sender: S,
    now: Option<DateTime<Utc>>,
    send_timeout: Duration,
}

struct ClaimedDelivery {
    workspace_id: Uuid,
    edition_id: Uuid,
    delivery_id: Uuid,
    lease_id: Uuid,
    since: Instant,
    message: DispatchMessage,
}

#[derive(sqlx::FromRow)]
struct ClaimEditionRow {
    topic: String,
    subject: String,
    heading: String,
    preheader: String,
    body_text: String,
    scheduled_at: DateTime<Utc>,
    snapshot_event_id: i64,
    content_sha256: String,
    authorized_by: Option<Uuid>,
    authorized_at: Option<DateTime<Utc>>,
    authorized_content_sha256: Option<String>,
    newsletter_broadcasts_authorized: bool,
    status: String,
}

#[derive(sqlx::FromRow)]
struct ClaimDeliveryRow {
    contact_id: Uuid,
    contact_version: i64,
    subscription_updated_at: DateTime<Utc>,
    recipient: String,
    topic: String,
    contact_name: String,
    contact_company: String,
    unsub_token: Uuid,
    status: String,
    next_attempt_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct ExpiredLeaseRow {
    id: Uuid,
    edition_id: Uuid,
    contact_id: Uuid,
    recipient: String,
}

async fn system_actor(t: &mut PgConnection, w: Uuid) -> Result<Actor> {
    let find = "SELECT a.id,a.workspace_id,a.name,a.human,a.can_write,a.can_publish,a.send_mode FROM system_actors s JOIN actors a ON a.workspace_id=s.workspace_id AND a.id=s.actor_id WHERE s.workspace_id=$1";
    if let Some(found) = sqlx::query_as(find).bind(w).fetch_optional(&mut *t).await? {
        return Ok(found);
    }
    let unused = [*Uuid::new_v4().as_bytes(), *Uuid::new_v4().as_bytes()].concat();
    sqlx::query(
        r#"WITH made AS (
               INSERT INTO actors(workspace_id,name,key_hash,enabled)
               SELECT $1,
                      'Harksome delivery'||CASE WHEN EXISTS(SELECT 1 FROM actors WHERE workspace_id=$1 AND name='Harksome delivery') THEN ' '||gen_random_uuid() ELSE '' END,
                      $2,
                      false
               RETURNING id
           )
           INSERT INTO system_actors(workspace_id,actor_id)
           SELECT $1,id FROM made"#,
    )
    .bind(w)
    .bind(unused)
    .execute(&mut *t)
    .await?;
    Ok(sqlx::query_as(find).bind(w).fetch_one(t).await?)
}

async fn settle_edition(
    t: &mut PgConnection,
    w: Uuid,
    edition_id: Uuid,
    now: DateTime<Utc>,
) -> Result<()> {
    let remaining: i64 = sqlx::query_scalar(
        r#"SELECT count(*)
           FROM broadcast_deliveries
           WHERE workspace_id = $1 AND edition_id = $2
             AND status IN ('pending', 'queued', 'dispatching')"#,
    )
    .bind(w)
    .bind(edition_id)
    .fetch_one(&mut *t)
    .await?;
    if remaining > 0 {
        return Ok(());
    }
    let completed: Option<String> = sqlx::query_scalar(
        r#"UPDATE broadcast_editions
           SET status = 'completed', updated_at = $3
           WHERE workspace_id = $1 AND id = $2 AND status IN ('authorized', 'sending')
           RETURNING topic"#,
    )
    .bind(w)
    .bind(edition_id)
    .bind(now)
    .fetch_optional(&mut *t)
    .await?;
    if let Some(topic) = completed {
        let worker = system_actor(t, w).await?;
        let counts = fetch_counts(t, w, edition_id).await?;
        event(
            t,
            &worker,
            "broadcast.completed",
            None,
            json!({
                "edition_id": edition_id,
                "topic": topic,
                "counts": counts.to_json(),
            }),
        )
        .await?;
    }
    Ok(())
}

fn sanitize_reason(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|&c| c != '\0')
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_REASON_BYTES)
        .collect();
    if cleaned.is_empty() {
        "provider rejected delivery".to_owned()
    } else {
        cleaned
    }
}

impl<S: BroadcastSender> BroadcastWorker<S> {
    fn new(db: PgPool, sender: S) -> Self {
        Self {
            db,
            sender,
            now: None,
            send_timeout: DEFAULT_SEND_TIMEOUT,
        }
    }

    #[cfg(test)]
    fn with_clock(mut self, now: DateTime<Utc>) -> Self {
        self.now = Some(now);
        self
    }

    #[cfg(test)]
    fn with_send_timeout(mut self, timeout: Duration) -> Self {
        self.send_timeout = timeout;
        self
    }

    async fn clock(&self, t: &mut PgConnection) -> Result<DateTime<Utc>> {
        Ok(match self.now {
            Some(now) => now,
            None => {
                sqlx::query_scalar("SELECT clock_timestamp()")
                    .fetch_one(t)
                    .await?
            }
        })
    }

    async fn tick(&self) -> Result<()> {
        let now = self.clock(&mut *self.db.acquire().await?).await?;
        let any_work: bool = sqlx::query_scalar(
            r#"SELECT EXISTS(
                   SELECT 1 FROM broadcast_deliveries
                   WHERE status = 'dispatching' AND lease_until <= $1
               ) OR EXISTS(
                   SELECT 1 FROM broadcast_editions
                   WHERE status IN ('authorized', 'sending') AND scheduled_at <= $1
               )"#,
        )
        .bind(now)
        .fetch_one(&self.db)
        .await?;
        if !any_work {
            return Ok(());
        }

        // 1. Expired in-flight leases transition directly to `unknown` and NEVER retry automatically.
        let expired_workspaces: Vec<Uuid> = sqlx::query_scalar(
            r#"SELECT DISTINCT workspace_id
               FROM broadcast_deliveries
               WHERE status = 'dispatching' AND lease_until <= $1
               ORDER BY workspace_id
               LIMIT 50"#,
        )
        .bind(now)
        .fetch_all(&self.db)
        .await?;
        for w in expired_workspaces {
            self.expire_stale_leases(w).await?;
        }

        // 2. Claim and dispatch due queued deliveries one recipient at a time.
        let policy = current_policy();
        let candidates: Vec<(Uuid, Uuid, Uuid)> = sqlx::query_as(
            r#"SELECT d.workspace_id, d.edition_id, d.id
               FROM broadcast_deliveries d
               JOIN broadcast_editions e
                 ON e.workspace_id = d.workspace_id AND e.id = d.edition_id
               WHERE comet_subscription_active(d.workspace_id) AND e.status IN ('authorized', 'sending')
                 AND e.scheduled_at <= $1
                 AND d.status = 'queued'
                 AND coalesce(d.next_attempt_at, e.scheduled_at) <= $1
               ORDER BY coalesce(d.next_attempt_at, e.scheduled_at) ASC, d.id ASC
               LIMIT $2"#,
        )
        .bind(now)
        .bind(TICK_BATCH_LIMIT)
        .fetch_all(&self.db)
        .await?;

        let mut paused_or_throttled_workspaces = BTreeSet::new();
        for (w, edition_id, delivery_id) in candidates {
            if paused_or_throttled_workspaces.contains(&w) {
                continue;
            }
            let Some(claim) = self.claim(w, edition_id, delivery_id, &policy).await? else {
                continue;
            };
            let throttled = self.dispatch_claimed(claim).await?;
            if throttled {
                // Stop issuing further Resend requests for this workspace in the current tick
                // without stalling independent tenants.
                paused_or_throttled_workspaces.insert(w);
            }
        }

        // 3. Settle any authorized/sending editions whose deliveries have all finished.
        let open_editions: Vec<(Uuid, Uuid)> = sqlx::query_as(
            r#"SELECT e.workspace_id, e.id
               FROM broadcast_editions e
               WHERE e.status IN ('authorized', 'sending')
                 AND e.scheduled_at <= $1
                 AND NOT EXISTS (
                     SELECT 1 FROM broadcast_deliveries d
                     WHERE d.workspace_id = e.workspace_id
                       AND d.edition_id = e.id
                       AND d.status IN ('pending', 'queued', 'dispatching')
                 )
               ORDER BY e.id ASC
               LIMIT 50"#,
        )
        .bind(now)
        .fetch_all(&self.db)
        .await?;
        for (w, edition_id) in open_editions {
            let mut tx = self.db.begin().await?;
            fence(&mut tx, w).await?;
            let tx_now = self.clock(&mut tx).await?;
            settle_edition(&mut tx, w, edition_id, tx_now).await?;
            tx.commit().await?;
        }

        Ok(())
    }

    async fn expire_stale_leases(&self, w: Uuid) -> Result<()> {
        let mut tx = self.db.begin().await?;
        fence(&mut tx, w).await?;
        let now = self.clock(&mut tx).await?;
        let reason =
            "worker lease expired before provider outcome was recorded; not retried automatically";
        let expired: Vec<ExpiredLeaseRow> = sqlx::query_as(
            r#"UPDATE broadcast_deliveries
               SET status = 'unknown',
                   lease_id = NULL,
                   lease_until = NULL,
                   next_attempt_at = NULL,
                   reason = $3,
                   updated_at = $2
               WHERE workspace_id = $1
                 AND status = 'dispatching'
                 AND lease_until <= $2
               RETURNING id, edition_id, contact_id, recipient"#,
        )
        .bind(w)
        .bind(now)
        .bind(reason)
        .fetch_all(&mut *tx)
        .await?;

        if !expired.is_empty() {
            let worker = system_actor(&mut tx, w).await?;
            let mut touched_editions = Vec::new();
            for row in expired {
                event(
                    &mut tx,
                    &worker,
                    "broadcast.delivery_unknown",
                    Some(row.contact_id),
                    json!({
                        "edition_id": row.edition_id,
                        "delivery_id": row.id,
                        "recipient": row.recipient,
                        "reason": reason,
                    }),
                )
                .await?;
                if !touched_editions.contains(&row.edition_id) {
                    touched_editions.push(row.edition_id);
                }
            }
            for eid in touched_editions {
                settle_edition(&mut tx, w, eid, now).await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    async fn claim(
        &self,
        w: Uuid,
        edition_id: Uuid,
        delivery_id: Uuid,
        policy: &BroadcastPolicy,
    ) -> Result<Option<ClaimedDelivery>> {
        let mut tx = self.db.begin().await?;
        fence(&mut tx, w).await?;
        let since = Instant::now();
        let now = self.clock(&mut tx).await?;
        if !sqlx::query_scalar::<_, bool>("SELECT comet_subscription_active($1)")
            .bind(w)
            .fetch_one(&mut *tx)
            .await?
        {
            return Ok(None);
        }

        let Some(ed): Option<ClaimEditionRow> = sqlx::query_as(
            r#"SELECT topic, subject, heading, preheader, body_text, scheduled_at,
                      snapshot_event_id, content_sha256, authorized_by, authorized_at,
                      authorized_content_sha256,
                      prospect_outreach_authorized AS newsletter_broadcasts_authorized,
                      status
               FROM broadcast_editions
               WHERE workspace_id = $1 AND id = $2
               FOR UPDATE"#,
        )
        .bind(w)
        .bind(edition_id)
        .fetch_optional(&mut *tx)
        .await?
        else {
            tx.commit().await?;
            return Ok(None);
        };

        if !matches!(ed.status.as_str(), "authorized" | "sending")
            || ed.scheduled_at > now
            || ed.authorized_by.is_none()
            || ed.authorized_at.is_none()
            || ed.authorized_content_sha256.as_deref() != Some(ed.content_sha256.as_str())
        {
            tx.commit().await?;
            return Ok(None);
        }

        let Some(d): Option<ClaimDeliveryRow> = sqlx::query_as(
            r#"SELECT contact_id, contact_version, subscription_updated_at, recipient, topic,
                      contact_name, contact_company, unsub_token, status, next_attempt_at,
                      created_at
               FROM broadcast_deliveries
               WHERE workspace_id = $1 AND edition_id = $2 AND id = $3
               FOR UPDATE"#,
        )
        .bind(w)
        .bind(edition_id)
        .bind(delivery_id)
        .fetch_optional(&mut *tx)
        .await?
        else {
            tx.commit().await?;
            return Ok(None);
        };

        if d.status != "queued" || d.next_attempt_at.unwrap_or(ed.scheduled_at) > now {
            tx.commit().await?;
            return Ok(None);
        }

        // Recheck live contact suppression, consent, anti-resurrection, version, email,
        // and ses_suppressions (permanent hard_bounce/complaint).
        let snap = EligibilitySnapshot {
            contact_id: d.contact_id,
            expected_version: d.contact_version,
            expected_sub_updated_at: d.subscription_updated_at,
            expected_email: &d.recipient,
            topic: &d.topic,
            snapshot_event_id: ed.snapshot_event_id,
            delivery_id,
            delivery_created_at: d.created_at,
        };
        if let Some(skip_reason) = check_recipient_eligibility(&mut tx, w, &snap).await? {
            sqlx::query(
                r#"UPDATE broadcast_deliveries
                   SET status = 'skipped',
                       reason = $3,
                       next_attempt_at = NULL,
                       updated_at = $4
                   WHERE workspace_id = $1 AND id = $2"#,
            )
            .bind(w)
            .bind(delivery_id)
            .bind(skip_reason)
            .bind(now)
            .execute(&mut *tx)
            .await?;
            let worker = system_actor(&mut tx, w).await?;
            event(
                &mut tx,
                &worker,
                "broadcast.delivery_skipped",
                Some(d.contact_id),
                json!({
                    "edition_id": edition_id,
                    "delivery_id": delivery_id,
                    "recipient": d.recipient,
                    "reason": skip_reason,
                }),
            )
            .await?;
            settle_edition(&mut tx, w, edition_id, now).await?;
            tx.commit().await?;
            return Ok(None);
        }

        // Fail closed if Resend delivery or workspace authorization was turned off since approval.
        if !policy.workspace_authorized(w) {
            tx.commit().await?;
            return Ok(None);
        }

        // Non-test subscriber sending is blocked unless COMET_NEWSLETTER_BROADCASTS=enabled
        // (and per-tenant broadcasts_enabled=true on multi-tenant routes) at both authorization
        // and dispatch, independent of COMET_PROSPECT_OUTREACH; otherwise only the workspace's
        // exact configured test recipient is allowed.
        if !policy.can_send_recipient(w, &d.recipient, ed.newsletter_broadcasts_authorized) {
            let block_reason =
                "newsletter broadcasts disabled; only the workspace test recipient is allowed";
            sqlx::query(
                r#"UPDATE broadcast_deliveries
                   SET status = 'blocked',
                       reason = $3,
                       next_attempt_at = NULL,
                       updated_at = $4
                   WHERE workspace_id = $1 AND id = $2"#,
            )
            .bind(w)
            .bind(delivery_id)
            .bind(block_reason)
            .bind(now)
            .execute(&mut *tx)
            .await?;
            let worker = system_actor(&mut tx, w).await?;
            event(
                &mut tx,
                &worker,
                "broadcast.delivery_blocked",
                Some(d.contact_id),
                json!({
                    "edition_id": edition_id,
                    "delivery_id": delivery_id,
                    "recipient": d.recipient,
                    "reason": block_reason,
                }),
            )
            .await?;
            settle_edition(&mut tx, w, edition_id, now).await?;
            tx.commit().await?;
            return Ok(None);
        }

        // Require live workspace Resend configuration, verified/authorized sender, and COMET_PUBLIC_URL.
        let Ok(from_addr) = resolve_authorized_from(&mut tx, w, policy).await else {
            tx.commit().await?;
            return Ok(None);
        };
        let Some(public_url) = policy.public_url.as_deref() else {
            tx.commit().await?;
            return Ok(None);
        };
        if !self.sender.configured_for(w) {
            tx.commit().await?;
            return Ok(None);
        }

        let unsubscribe_url = format!("{public_url}/unsubscribe/{}", d.unsub_token);
        let ctx = TemplateContext::new(
            &d.contact_name,
            &d.contact_company,
            &d.recipient,
            &ed.topic,
            &unsubscribe_url,
        );
        let rendered = render_email(&ed.subject, &ed.heading, &ed.preheader, &ed.body_text, &ctx)?;

        let lease_id = Uuid::new_v4();
        sqlx::query(
            r#"UPDATE broadcast_deliveries
               SET status = 'dispatching',
                   lease_id = $3,
                   lease_until = $4 + make_interval(secs => $5),
                   attempts = attempts + 1,
                   last_attempt_at = $4,
                   next_attempt_at = NULL,
                   reason = NULL,
                   updated_at = $4
               WHERE workspace_id = $1 AND id = $2 AND status = 'queued'"#,
        )
        .bind(w)
        .bind(delivery_id)
        .bind(lease_id)
        .bind(now)
        .bind(LEASE_SECS)
        .execute(&mut *tx)
        .await?;

        if ed.status == "authorized" {
            sqlx::query(
                r#"UPDATE broadcast_editions
                   SET status = 'sending', updated_at = $3
                   WHERE workspace_id = $1 AND id = $2 AND status = 'authorized'"#,
            )
            .bind(w)
            .bind(edition_id)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(Some(ClaimedDelivery {
            workspace_id: w,
            edition_id,
            delivery_id,
            lease_id,
            since,
            message: DispatchMessage {
                from: from_addr,
                to: d.recipient,
                subject: rendered.subject,
                text: rendered.text,
                html: rendered.html,
                unsubscribe_url,
                delivery_id,
            },
        }))
    }

    async fn dispatch_claimed(&self, claim: ClaimedDelivery) -> Result<bool> {
        if claim.since.elapsed() > CLAIM_FRESH {
            // Provider was never invoked; safely release claim back to queued.
            let mut tx = self.db.begin().await?;
            fence(&mut tx, claim.workspace_id).await?;
            let now = self.clock(&mut tx).await?;
            sqlx::query(
                r#"UPDATE broadcast_deliveries
                   SET status = 'queued',
                       lease_id = NULL,
                       lease_until = NULL,
                       attempts = GREATEST(attempts - 1, 0),
                       next_attempt_at = $4,
                       updated_at = $4
                   WHERE workspace_id = $1 AND id = $2 AND status = 'dispatching' AND lease_id = $3"#,
            )
            .bind(claim.workspace_id)
            .bind(claim.delivery_id)
            .bind(claim.lease_id)
            .bind(now)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(false);
        }

        let outcome = tokio::time::timeout(
            self.send_timeout,
            self.sender.send_for(claim.workspace_id, &claim.message),
        )
        .await
        .unwrap_or(DispatchOutcome::Unknown);
        let throttled = matches!(
            outcome,
            DispatchOutcome::Throttled | DispatchOutcome::Paused(_)
        );
        self.record_outcome(&claim, outcome).await?;
        Ok(throttled)
    }

    async fn record_outcome(
        &self,
        claim: &ClaimedDelivery,
        outcome: DispatchOutcome,
    ) -> Result<()> {
        let mut tx = self.db.begin().await?;
        fence(&mut tx, claim.workspace_id).await?;
        let now = self.clock(&mut tx).await?;

        let Some((contact_id, attempts)): Option<(Uuid, i32)> = sqlx::query_as(
            r#"SELECT contact_id, attempts
               FROM broadcast_deliveries
               WHERE workspace_id = $1 AND id = $2
                 AND status = 'dispatching' AND lease_id = $3
               FOR UPDATE"#,
        )
        .bind(claim.workspace_id)
        .bind(claim.delivery_id)
        .bind(claim.lease_id)
        .fetch_optional(&mut *tx)
        .await?
        else {
            tx.commit().await?;
            return Ok(());
        };

        let worker = system_actor(&mut tx, claim.workspace_id).await?;

        match outcome {
            DispatchOutcome::Accepted(raw_msg_id) => {
                let provider_id = raw_msg_id.trim();
                let provider_id_opt = (!provider_id.is_empty()).then_some(provider_id);
                sqlx::query(
                    r#"UPDATE broadcast_deliveries
                       SET status = 'accepted',
                           provider_message_id = $3,
                           sent_at = $4,
                           lease_id = NULL,
                           lease_until = NULL,
                           next_attempt_at = NULL,
                           reason = NULL,
                           updated_at = $4
                       WHERE workspace_id = $1 AND id = $2"#,
                )
                .bind(claim.workspace_id)
                .bind(claim.delivery_id)
                .bind(provider_id_opt)
                .bind(now)
                .execute(&mut *tx)
                .await?;
                event(
                    &mut tx,
                    &worker,
                    "broadcast.delivery_accepted",
                    Some(contact_id),
                    json!({
                        "edition_id": claim.edition_id,
                        "delivery_id": claim.delivery_id,
                        "recipient": claim.message.to,
                        "provider_message_id": provider_id_opt,
                    }),
                )
                .await?;
            }
            DispatchOutcome::Paused(reason) => {
                // Only a definitive account/configuration refusal takes this path.
                // Return unsent recipients to the owner. Never requeue unknown or
                // accepted rows and never reopen an edition cancelled in flight.
                let paused = sqlx::query(
                    "UPDATE broadcast_editions SET status='pending_authorization',
                    authorized_by=NULL, authorized_at=NULL, authorized_content_sha256=NULL,
                    prospect_outreach_authorized=false, updated_at=$3
                    WHERE workspace_id=$1 AND id=$2 AND status IN ('authorized','sending')",
                )
                .bind(claim.workspace_id)
                .bind(claim.edition_id)
                .bind(now)
                .execute(&mut *tx)
                .await?
                .rows_affected()
                    == 1;
                sqlx::query("UPDATE broadcast_deliveries SET status=$4,lease_id=NULL,
                    lease_until=NULL,next_attempt_at=NULL,reason='Resend account needs attention',updated_at=$5
                    WHERE workspace_id=$1 AND edition_id=$2 AND (id=$3 OR status='queued')")
                    .bind(claim.workspace_id).bind(claim.edition_id).bind(claim.delivery_id)
                    .bind(if paused {"pending"} else {"cancelled"}).bind(now).execute(&mut *tx).await?;
                event(&mut tx,&worker,"broadcast.account_paused",None,
                    json!({"edition_id":claim.edition_id,"reason":sanitize_reason(&reason),"requires_authorization":paused})).await?;
            }
            DispatchOutcome::Rejected(raw_reason) => {
                let why = sanitize_reason(&raw_reason);
                sqlx::query(
                    r#"UPDATE broadcast_deliveries
                       SET status = 'failed',
                           lease_id = NULL,
                           lease_until = NULL,
                           next_attempt_at = NULL,
                           reason = $3,
                           updated_at = $4
                       WHERE workspace_id = $1 AND id = $2"#,
                )
                .bind(claim.workspace_id)
                .bind(claim.delivery_id)
                .bind(&why)
                .bind(now)
                .execute(&mut *tx)
                .await?;
                event(
                    &mut tx,
                    &worker,
                    "broadcast.delivery_failed",
                    Some(contact_id),
                    json!({
                        "edition_id": claim.edition_id,
                        "delivery_id": claim.delivery_id,
                        "recipient": claim.message.to,
                        "reason": why,
                    }),
                )
                .await?;
            }
            DispatchOutcome::Throttled => {
                if attempts < MAX_THROTTLE_ATTEMPTS {
                    let shift = (attempts - 1).clamp(0, 5) as u32;
                    let backoff = chrono::Duration::seconds(THROTTLE_BASE_BACKOFF_SECS << shift);
                    let retry_at = now + backoff;
                    let why = "throttled by Resend; retry scheduled";
                    sqlx::query(
                        r#"UPDATE broadcast_deliveries
                           SET status = 'queued',
                               lease_id = NULL,
                               lease_until = NULL,
                               next_attempt_at = $3,
                               reason = $4,
                               updated_at = $5
                           WHERE workspace_id = $1 AND id = $2"#,
                    )
                    .bind(claim.workspace_id)
                    .bind(claim.delivery_id)
                    .bind(retry_at)
                    .bind(why)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?;
                    event(
                        &mut tx,
                        &worker,
                        "broadcast.delivery_throttled",
                        Some(contact_id),
                        json!({
                            "edition_id": claim.edition_id,
                            "delivery_id": claim.delivery_id,
                            "recipient": claim.message.to,
                            "attempts": attempts,
                            "next_attempt_at": retry_at,
                        }),
                    )
                    .await?;
                } else {
                    let why = "throttled by Resend; max retry attempts exhausted";
                    sqlx::query(
                        r#"UPDATE broadcast_deliveries
                           SET status = 'failed',
                               lease_id = NULL,
                               lease_until = NULL,
                               next_attempt_at = NULL,
                               reason = $3,
                               updated_at = $4
                           WHERE workspace_id = $1 AND id = $2"#,
                    )
                    .bind(claim.workspace_id)
                    .bind(claim.delivery_id)
                    .bind(why)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?;
                    event(
                        &mut tx,
                        &worker,
                        "broadcast.delivery_failed",
                        Some(contact_id),
                        json!({
                            "edition_id": claim.edition_id,
                            "delivery_id": claim.delivery_id,
                            "recipient": claim.message.to,
                            "reason": why,
                        }),
                    )
                    .await?;
                }
            }
            DispatchOutcome::Unknown => {
                let why = "provider outcome unknown; not retried automatically";
                sqlx::query(
                    r#"UPDATE broadcast_deliveries
                       SET status = 'unknown',
                           lease_id = NULL,
                           lease_until = NULL,
                           next_attempt_at = NULL,
                           reason = $3,
                           updated_at = $4
                       WHERE workspace_id = $1 AND id = $2"#,
                )
                .bind(claim.workspace_id)
                .bind(claim.delivery_id)
                .bind(why)
                .bind(now)
                .execute(&mut *tx)
                .await?;
                event(
                    &mut tx,
                    &worker,
                    "broadcast.delivery_unknown",
                    Some(contact_id),
                    json!({
                        "edition_id": claim.edition_id,
                        "delivery_id": claim.delivery_id,
                        "recipient": claim.message.to,
                        "reason": why,
                    }),
                )
                .await?;
            }
        }

        settle_edition(&mut tx, claim.workspace_id, claim.edition_id, now).await?;
        tx.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "broadcast_test.rs"]
mod tests;
